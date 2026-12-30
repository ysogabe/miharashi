//! 1 回の収集。設計の「書き込みの順番」の 1〜8。

use crate::discover::{self, Discovery, Drive};
use crate::journal::{self, BootMap, Journal};
use crate::judge::{self, Observation};
use crate::smart::{self, SmartResult};
use crate::state::State;
use crate::{report, store};
use chrono::{DateTime, FixedOffset};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const DEFAULT_STATE_DIR: &str = "/var/lib/miharashi-storage";
pub const DEFAULT_RUN_DIR: &str = "/run/miharashi-storage";
pub const DEFAULT_INTERVAL_SECS: u64 = 300;
/// 対応表を残す起動の回数。
const KEPT_BOOTS: usize = 2;

#[derive(Debug, Clone)]
pub struct Config {
    pub state_dir: PathBuf,
    pub run_dir: PathBuf,
    pub sys_block: PathBuf,
    pub smartctl: PathBuf,
    pub journalctl: PathBuf,
    pub boot_id: PathBuf,
    pub interval_secs: u64,
    pub dry_run: bool,
    pub drive_timeout: Duration,
    pub total_timeout: Duration,
    pub journal_limits: journal::Limits,
    /// 試験が、この書き込みの直後に落ちたことにする
    #[cfg(test)]
    pub crash_after: Option<Step>,
}

impl Config {
    pub fn new(state_dir: PathBuf, run_dir: PathBuf) -> Self {
        Self {
            state_dir,
            run_dir,
            sys_block: discover::DEFAULT_SYS_BLOCK.into(),
            smartctl: smart::DEFAULT_SMARTCTL.into(),
            journalctl: journal::DEFAULT_JOURNALCTL.into(),
            boot_id: journal::DEFAULT_BOOT_ID.into(),
            interval_secs: DEFAULT_INTERVAL_SECS,
            dry_run: false,
            drive_timeout: smart::DRIVE_TIMEOUT,
            total_timeout: smart::TOTAL_TIMEOUT,
            journal_limits: journal::Limits::default(),
            #[cfg(test)]
            crash_after: None,
        }
    }

    fn crashes(&self, step: Step) -> bool {
        #[cfg(test)]
        return self.crash_after == Some(step);
        #[cfg(not(test))]
        {
            let _ = step;
            false
        }
    }
}

/// 書き込みの区切り。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// `/run` の state(手順 4 の前半)
    RunState,
    /// `storage-health.json`(手順 4 の後半)
    Health,
    /// `/var/lib` の state(手順 5)
    VarState,
    /// 履歴の追記(手順 6)
    Append,
    /// `pending` を空にした `/run` の state(手順 7 の途中)
    ClearedRunState,
}

#[derive(Debug)]
pub struct Outcome {
    /// 終了コード
    pub code: i32,
    /// 出した(`--dry-run` なら出すはずの)`storage-health.json`
    pub health: Option<Value>,
}

/// ドライブを見つけて SMART を読む。列挙に失敗したら `None`。
fn read_drives(
    config: &Config,
    errors: &mut Vec<&'static str>,
) -> (Discovery, Option<Vec<(Drive, SmartResult)>>) {
    let found = match discover::discover(&config.sys_block) {
        Ok(found) => found,
        Err(e) => {
            eprintln!("storage-health: {e}");
            errors.push("discover_failed");
            return (Discovery::default(), None);
        }
    };
    if found.drives.is_empty() {
        errors.push("no_devices");
    }
    let results = smart::read_all(
        &config.smartctl,
        &found.drives,
        config.drive_timeout,
        config.total_timeout,
    );
    for (drive, result) in found.drives.iter().zip(&results) {
        if let SmartResult::ReadFailed(why) = result {
            eprintln!(
                "storage-health: {} の SMART を読めない: {why:?}",
                drive.name
            );
            if !errors.contains(&"smart_read_failed") {
                errors.push("smart_read_failed");
            }
        }
    }
    let observed = found.drives.iter().cloned().zip(results).collect();
    (found, Some(observed))
}

/// カーネルログの続きを読む。今の起動の対応表で `state.boots` を更新する。
fn read_journal(config: &Config, state: &mut State, found: &Discovery) -> Option<Journal> {
    let boot_id = match journal::read_boot_id(&config.boot_id) {
        Ok(id) => id,
        Err(e) => {
            eprintln!("storage-health: boot id を読めない: {}", e.kind());
            return None;
        }
    };
    let saved = state.boots.iter().position(|b| b.boot_id == boot_id);
    let saved = saved.map(|i| state.boots.remove(i));
    let devices = journal::merge_device_map(saved.as_ref().map(|b| &b.devices), found);
    // 空の表で、前の起動の表を追い出さない
    if !devices.is_empty() {
        state.boots.push(BootMap { boot_id, devices });
    }
    let old = state.boots.len().saturating_sub(KEPT_BOOTS);
    state.boots.drain(..old);
    let context = journal::Context {
        boots: &state.boots,
        backfill_before_us: state.first_collect_us.unwrap_or(0),
    };
    Some(journal::read(
        &config.journalctl,
        state.journal.as_ref(),
        context,
        config.journal_limits,
    ))
}

fn write_state(dir: &Path, state: &State) -> bool {
    let path = dir.join(store::STATE_FILE);
    let text = state.to_json().to_string();
    match store::write_atomically(&path, text.as_bytes(), store::PRIVATE_MODE) {
        Ok(()) => true,
        Err(e) => {
            eprintln!(
                "storage-health: {} に書けない: {}",
                path.display(),
                e.kind()
            );
            false
        }
    }
}

fn write_health(config: &Config, health: &Value) -> bool {
    let path = config.run_dir.join(store::HEALTH_FILE);
    let text = format!("{health:#}\n");
    match store::write_atomically(&path, text.as_bytes(), store::PUBLIC_MODE) {
        Ok(()) => true,
        Err(e) => {
            eprintln!(
                "storage-health: {} に書けない: {}",
                path.display(),
                e.kind()
            );
            false
        }
    }
}

pub fn collect(config: &Config, now: DateTime<FixedOffset>) -> Outcome {
    let done = |code, health| Outcome { code, health };

    // 1. 排他
    let _lock = if config.dry_run {
        None
    } else {
        match store::lock(&config.run_dir.join(store::LOCK_FILE)) {
            Ok(Some(lock)) => Some(lock),
            Ok(None) => {
                eprintln!("storage-health: 別の実行がロックを持っているので、何もしない");
                return done(0, None);
            }
            Err(e) => {
                eprintln!("storage-health: ロックを作れない: {}", e.kind());
                return done(1, None);
            }
        }
    };

    // 2. state
    let dirs = [config.state_dir.as_path(), config.run_dir.as_path()];
    let (mut previous, lost) = store::load_state(dirs, !config.dry_run);
    if lost {
        eprintln!("storage-health: 前回値を読めないので、初回からやり直す");
    }
    previous
        .first_collect_us
        .get_or_insert(u64::try_from(now.timestamp_micros()).unwrap_or(0));

    // 3. 収集と判定
    let mut errors = Vec::new();
    let (found, drives) = read_drives(config, &mut errors);
    let journal = read_journal(config, &mut previous, &found);
    match &journal {
        Some(j) => {
            if j.failed {
                errors.push("journal_failed");
            }
            if j.truncated {
                errors.push("journal_truncated");
            }
        }
        None => errors.push("journal_failed"),
    }
    let observation = Observation {
        drives: drives.as_deref(),
        kernel: journal.as_ref().map_or(&[], |j| &j.events),
        journal_gap: journal.as_ref().is_some_and(|j| j.gap),
        state_lost: lost,
    };
    let judged = judge::judge(&previous, observation, now);
    let mut state = judged.state;
    state.seq = previous.seq.saturating_add(1);
    if let Some(position) = journal.and_then(|j| j.position) {
        state.journal = Some(position);
    }
    if judged.dropped > 0 {
        eprintln!(
            "storage-health: 履歴に書けていない行が多すぎるので、古い {} 件を捨てた",
            judged.dropped
        );
        errors.push("pending_dropped");
    }
    if config.dry_run {
        let health = report::health(&state, &errors, config.interval_secs, now);
        return done(0, Some(health));
    }

    // 4. /run(/var/lib より先。OS の SSD が固まると fsync が返らないため)
    let mut code = 0;
    let run_saved = write_state(&config.run_dir, &state);
    if !run_saved {
        code = 1;
        errors.push("state_write_failed");
    }
    if config.crashes(Step::RunState) {
        return done(code, None);
    }
    // /run に書けないときは、公開した id を落ちても引き継げるように、/var/lib を先に書く
    let early = (!run_saved).then(|| write_state(&config.state_dir, &state));
    // 固定の文だけを出す(journald に残る)
    for alert in &judged.new_alerts {
        let device = &alert.device;
        let (title, detail) = report::title_detail(alert, device);
        eprintln!(
            "storage-health: [{}] {title}: {detail} ({})",
            alert.severity.name(),
            alert.id
        );
    }
    let mut health = report::health(&state, &errors, config.interval_secs, now);
    if !write_health(config, &health) {
        code = 1;
    }
    if config.crashes(Step::Health) {
        return done(code, Some(health));
    }

    // 5. /var/lib(pending 入り。手順 4 で先に書いていれば、その結果)
    let mut failed = Vec::new();
    let var_saved = early.unwrap_or_else(|| write_state(&config.state_dir, &state));
    if !var_saved {
        failed.push("state_write_failed");
    }
    if config.crashes(Step::VarState) {
        return done(code, Some(health));
    }

    // 6. 履歴。7. 書けたら pending を空にする(書けなければ、次の周期に同じ id で再送する)
    // どちらの state も書けないときは追記しない(次の周期に、別の id で同じ異常が入る)
    if !state.pending.is_empty() && (run_saved || var_saved) {
        let path = config.state_dir.join(store::EVENTS_FILE);
        match store::append_lines(&path, &state.pending) {
            Ok(()) => {
                if config.crashes(Step::Append) {
                    return done(code, Some(health));
                }
                state.pending.clear();
                state.seq = state.seq.saturating_add(1);
                if !write_state(&config.run_dir, &state) {
                    failed.push("state_write_failed");
                }
                if config.crashes(Step::ClearedRunState) {
                    return done(code, Some(health));
                }
                if !write_state(&config.state_dir, &state) {
                    failed.push("state_write_failed");
                }
            }
            Err(e) => {
                eprintln!("storage-health: 履歴を書けない: {}", e.kind());
                failed.push("history_write_failed");
            }
        }
    }

    // 8. 失敗を出し直す
    if !failed.is_empty() {
        for error in failed {
            if !errors.contains(&error) {
                errors.push(error);
            }
        }
        health = report::health(&state, &errors, config.interval_secs, now);
        if !write_health(config, &health) {
            code = 1;
        }
    }
    done(code, Some(health))
}

/// 外したドライブの前回値と有効なアラートを消す。履歴は残す。終了コードを返す。
pub fn forget(config: &Config, serial: &str) -> i32 {
    let _lock = match store::lock(&config.run_dir.join(store::LOCK_FILE)) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            eprintln!("storage-health: 収集が動いている。あとでもう一度実行する");
            return 1;
        }
        Err(e) => {
            eprintln!("storage-health: ロックを作れない: {}", e.kind());
            return 1;
        }
    };
    let dirs = [config.state_dir.as_path(), config.run_dir.as_path()];
    let (mut state, lost) = store::load_state(dirs, false);
    if lost {
        eprintln!("storage-health: 前回値を読めない");
        return 1;
    }
    // 前回、片方にしか書けていなければ、古いほうにだけ残っている
    let known = dirs
        .iter()
        .any(|dir| store::state_in(dir).is_some_and(|mut s| s.forget(serial)));
    if !known {
        eprintln!("storage-health: そのシリアルのドライブは知らない");
        return 1;
    }
    state.forget(serial);
    state.seq = state.seq.saturating_add(1);
    let run = write_state(&config.run_dir, &state);
    let var = write_state(&config.state_dir, &state);
    match (run, var) {
        (true, true) => {
            eprintln!("storage-health: 忘れた。storage-health.json には次の収集で反映される");
            0
        }
        (false, false) => 1,
        _ => {
            eprintln!("storage-health: 片方の state にしか書けなかった。もう一度実行する");
            1
        }
    }
}

#[cfg(test)]
mod tests;
