//! `miharashi printer-check [--config FILE] [--seconds N]`: 設定の host につなぎ、N 秒(既定 40)の間に受けた
//! レポートの要約を出す確認用のサブコマンド(R12)。
//!
//! 成功は**有効な `info` を受けたこと**(購読できただけでは成功にしない)。期限内に `info` が来なければ `Timeout`、
//! つながらなければ `LinkError` の種類を出して終了コード 1。引数・設定の誤りは 2。
//! 取得は worker と同じ部品(`worker::run_once`)で、再試行も待ちもなく 1 回だけつなぐ。カメラのコマンドは送らない。
//!
//! 出力は公開の Issue に貼られる前提: 出すのは `report.rs` で掃除した値と数・種類だけで、秘密・識別子・IP・
//! ファイル名(長さだけ)・エラーの原文は出さない。

use super::report::{AceBox, ErrorSource, ReportKind, ReportType};
use super::worker::{self, Wiring};
use super::{Link, LinkError, PrinterSnapshot, Shared};
use crate::config::ConfigPrinter;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// 既定の待ち(`info` の無応答の判定 30 秒より長い)。
pub const DEFAULT_SECONDS: u64 = 40;
/// 最初の有効な `info` のあと、`tempature`・`multiColorBox` の返事を待つ長さ。
const GRACE: Duration = Duration::from_secs(3);

/// 確認の結果(標準出力に出す文と、終了コード)。
#[derive(Debug, PartialEq, Eq)]
pub struct CheckOutput {
    pub text: String,
    pub code: i32,
}

/// 本番の入口。設定の host を検査してからつなぐ。戻りは終了コード(0 = 成功、1 = つながらない・`info` が来ない、
/// 2 = 設定の誤り)。
pub fn run(cfg: &ConfigPrinter, seconds: u64) -> i32 {
    // `enabled = false` のままでも使えるよう、有効のときだけの検証をここで行う(値はエラー文に入れない)
    if let Err(e) = cfg.check() {
        eprintln!("printer-check: {e}");
        return 2;
    }
    worker::install_panic_hook();
    let stop = Arc::new(AtomicBool::new(false));
    let wiring = match Wiring::production(cfg, stop.clone()) {
        Ok(w) => w,
        Err(e) => {
            println!("printer-check: failed reason={e}");
            return 1;
        }
    };
    let out = run_with(
        cfg.host.clone(),
        cfg.stale_secs,
        wiring,
        stop,
        Duration::from_secs(seconds),
    );
    println!("{}", out.text);
    out.code
}

/// 差し替えられる本体(試験は短い時間・ローカルのサーバーへ向けた `Wiring` を渡す)。
pub fn run_with(
    host: String,
    stale_secs: u64,
    wiring: Wiring,
    stop: Arc<AtomicBool>,
    limit: Duration,
) -> CheckOutput {
    let shared = Shared::new();
    let started = Instant::now();
    let deadline = started + limit;
    let spawned = {
        let shared = shared.clone();
        let stop = stop.clone();
        std::thread::Builder::new()
            .name("printer-check".into())
            .spawn(move || worker::run_once(host, stale_secs, wiring, shared, stop))
    };
    let Ok(handle) = spawned else {
        return CheckOutput {
            text: format!("printer-check: failed reason={}", LinkError::Internal),
            code: 1,
        };
    };
    let mut first_info: Option<Instant> = None;
    let mut elapsed_to_info = Duration::ZERO;
    loop {
        let snap = shared.load();
        let now = Instant::now();
        let attempt_over = handle.is_finished();
        if snap.last_info_at.is_some() {
            if first_info.is_none() {
                first_info = Some(now);
                elapsed_to_info = now.saturating_duration_since(started);
            }
            let have_all = [
                ReportType::Tempature,
                ReportType::MultiColorBox,
                ReportType::Peripherie,
            ]
            .iter()
            .all(|t| snap.report_counts.contains_key(t));
            let waited = first_info.is_some_and(|f| now.saturating_duration_since(f) >= GRACE);
            if have_all || waited || attempt_over || now >= deadline {
                break;
            }
        } else if attempt_over || now >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // 取得のスレッドは待たない(つなぐ途中で止まっていても、期限で終える)
    stop.store(true, Ordering::Relaxed);
    let snap = shared.load();
    render(&snap, first_info.map(|_| elapsed_to_info))
}

/// 要約の文。`info_after` は最初の有効な `info` までにかかった時間。
fn render(snap: &PrinterSnapshot, info_after: Option<Duration>) -> CheckOutput {
    let Some(after) = info_after.filter(|_| snap.last_info_at.is_some()) else {
        // 失敗: 切れた理由か、期限までに info が来なかった(Timeout)
        let reason = match snap.link {
            Link::Offline { reason, .. } => reason,
            _ => LinkError::Timeout,
        };
        let mut text = format!("printer-check: failed reason={reason}");
        text.push_str(&format!(
            "\nprinter-check: subscribed={}",
            yes_no(snap.reached_subscribe)
        ));
        return CheckOutput { text, code: 1 };
    };
    let st = &snap.state;
    let mut lines = vec![
        "printer-check: ok".to_string(),
        format!(
            "printer-check: connected=yes subscribed={} elapsed_ms={}",
            yes_no(snap.subscribed || snap.last_info_at.is_some()),
            after.as_millis()
        ),
        format!(
            "printer-check: model={} firmware={} state={}",
            word(st.model_name.as_deref()),
            word(st.firmware.as_deref()),
            word(st.printer_state.as_deref())
        ),
    ];
    match &st.job {
        Some(j) => lines.push(format!(
            "printer-check: job={} progress={} layer={}/{} remain_min={} filename_len={}",
            word(j.state.as_deref()),
            num(j.progress),
            num(j.curr_layer),
            num(j.total_layers),
            num(j.remain_time_min),
            j.filename.as_deref().map_or(0, |f| f.chars().count()),
        )),
        None => lines.push("printer-check: job=none".to_string()),
    }
    lines.push(format!(
        "printer-check: nozzle={}/{} bed={}/{}",
        num(st.nozzle.current),
        num(st.nozzle.target),
        num(st.bed.current),
        num(st.bed.target)
    ));
    for b in &st.ace {
        lines.push(ace_line(b));
    }
    let counts: Vec<String> = snap
        .report_counts
        .iter()
        .map(|(t, n)| format!("{}={n}", t.name()))
        .collect();
    lines.push(format!("printer-check: reports {}", counts.join(" ")));
    lines.push(format!("printer-check: errors={}", st.errors.len()));
    for e in &st.errors {
        lines.push(format!(
            "printer-check: error source={} code={} confirmed={}",
            source_name(e.source),
            e.code,
            yes_no(!snap.unconfirmed.contains(&e.occurrence))
        ));
    }
    CheckOutput {
        text: lines.join("\n"),
        code: 0,
    }
}

fn ace_line(b: &AceBox) -> String {
    let mut s = format!(
        "printer-check: ace box={} temp={} loaded_slot={}",
        b.id,
        num(b.temp),
        num(b.loaded_slot)
    );
    for slot in &b.slots {
        let color = slot.color.map_or("-".to_string(), |[r, g, b]| {
            format!("#{r:02X}{g:02X}{b:02X}")
        });
        s.push_str(&format!(
            " [slot={} material={} color={color}]",
            slot.index,
            word(slot.material.as_deref())
        ));
    }
    s
}

fn yes_no(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

fn num<T: std::fmt::Display>(v: Option<T>) -> String {
    v.map_or("-".to_string(), |v| v.to_string())
}

/// 掃除済みの文字列(空白を含みうる)を 1 語として出す。無ければ `-`。
fn word(v: Option<&str>) -> String {
    match v {
        Some(s) if !s.is_empty() => format!("\"{s}\""),
        _ => "-".to_string(),
    }
}

/// エラーの元の名前(固定の語だけ。プリンタの文字列は入らない)。
fn source_name(s: ErrorSource) -> &'static str {
    match s {
        ErrorSource::Report(ReportKind::Info) => "info",
        ErrorSource::Report(ReportKind::Tempature) => "tempature",
        ErrorSource::Report(ReportKind::MultiColorBox) => "multiColorBox",
        ErrorSource::Report(ReportKind::Print) => "print",
        ErrorSource::AceFeed => "ace_feed",
        ErrorSource::JobFailed => "job_failed",
    }
}
