//! 3D プリンタ(Anycubic Kobra 3 + ACE Pro)の状態の取得(Issue #105、設計は docs/printer/design.md)。
//!
//! - 取得の土台(T1): 探索と認証情報の取得(`handshake`)、MQTT 3.1.1 と TLS(`mqtt`)、レポートの解析と
//!   状態への合成(`report`)
//! - 取得の流れ(T2): `worker`(つなぐ・待つ・やり直す)、このファイルの `PrinterSnapshot`・`Shared`・
//!   `PrinterProvider`、確認用のサブコマンド `check`(`miharashi printer-check`)
//!
//! 秘密(token・MQTT の認証情報・deviceId・IP)は、エラー・`Debug`・ログに出さない。エラーは種類だけの
//! `LinkError` で、宛先や受けた値・serde や ureq のエラー文を入れない。
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod camera;
pub mod check;
pub mod handshake;
pub mod model3mf;
pub mod mqtt;
pub mod report;
pub mod sample;
pub mod view;
pub mod worker;

use crate::screen::{Provider, World};
use report::{PrinterError, PrinterState, ReportType};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

/// つながらない・状態が取れない理由。種類だけで、宛先や受けた値は含めない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkError {
    /// 探索の口(:18910)につながらない・応答が無い
    Unreachable,
    /// プリンタが LAN モードではない
    LanModeOff,
    /// 知らない形・別の宛先・範囲外(使わない)
    Unsupported,
    /// 認証・購読を断られた(制御の応答の code、CONNACK・SUBACK の拒否)
    Rejected,
    /// 応答の形が不正(JSON・暗号文・パディング・型)
    BadResponse,
    /// TLS の失敗
    Tls,
    /// MQTT のパケットが不正・上限超え
    Mqtt,
    /// 期限内に応答が無い
    Timeout,
    /// 内部の失敗(panic・乱数が取れない)
    Internal,
}

impl LinkError {
    /// ログと stats に出す短い種類名(値を含まない)。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unreachable => "unreachable",
            Self::LanModeOff => "lan_mode_off",
            Self::Unsupported => "unsupported",
            Self::Rejected => "rejected",
            Self::BadResponse => "bad_response",
            Self::Tls => "tls",
            Self::Mqtt => "mqtt",
            Self::Timeout => "timeout",
            Self::Internal => "internal",
        }
    }
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

// ---- 共有する状態 ----

/// つながりの状態。購読できただけでは `Online` にしない(有効な `info` を受けたときだけ)。
/// 切れたあと再試行している間も `Offline` のまま(`since` は切れた最初の時刻)。
#[derive(Debug, Clone, PartialEq)]
pub enum Link {
    /// まだ一度も有効な `info` を受けていない・まだ一度も失敗していない
    Connecting,
    Online,
    Offline {
        since: Instant,
        reason: LinkError,
    },
}

/// 温度の履歴の 1 点。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TempSample {
    pub at: Instant,
    pub nozzle: Option<i32>,
    pub bed: Option<i32>,
}

/// 温度の履歴: 10 秒ごとに 180 点(30 分)。`Online` で STALE でない間だけ worker が足す。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TempHistory {
    points: VecDeque<TempSample>,
}

/// 履歴に残す点の数(10 秒 × 180 = 30 分)。
pub const TEMP_HISTORY_POINTS: usize = 180;

impl TempHistory {
    pub fn push(&mut self, s: TempSample) {
        if self.points.len() >= TEMP_HISTORY_POINTS {
            self.points.pop_front();
        }
        self.points.push_back(s);
    }

    #[allow(dead_code)] // 描画(T3 以降)が読む
    pub fn iter(&self) -> impl Iterator<Item = &TempSample> {
        self.points.iter()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.points.len()
    }

    #[allow(dead_code)] // 描画(T3 以降)が読む
    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }
}

/// worker が作る、ある時点の状態(中身は変えず、変わるたびに世代を進めて丸ごと差し替える)。
#[derive(Debug, Clone, PartialEq)]
pub struct PrinterSnapshot {
    pub generation: u64,
    pub link: Link,
    /// 切断を公開した回数(`Online` などから `Offline` に変わるたびに worker が 1 つ進める。再試行の間は進めない)。
    /// Provider は最新のスナップショットだけを読むので、周期が止まっている間に切断・つなぎ直し・確かめ直しまで進んでも、
    /// 切断をまたいだことをこの値で知る(アラートの枠は、変わったら一度空ける)
    pub disconnects: u64,
    /// この接続で購読できたか(つながったが最初の `info` を待っている表示に使う)
    pub subscribed: bool,
    /// 直近の接続の試行が、購読まで届いたか(切れたあとも、次の試行が始まるまで残す。`printer-check` が出す)
    pub reached_subscribe: bool,
    /// 最後に有効な `info` を受けた時刻(STALE の判定に使う)
    pub last_info_at: Option<Instant>,
    /// 最初の有効な `info` を受けた時刻(一度入れたら変わらない。`printer-check` の成否と経過時間の元)
    pub first_info_at: Option<Instant>,
    /// 現在のジョブの `remain_time`(残り時間)を、最後に有効な値で更新した時刻。終了予定は
    /// この時刻に残り時間を足して決める(描画の時刻では動かさない。STALE・切断中も最後の報告のまま)
    pub remain_at: Option<Instant>,
    pub state: PrinterState,
    /// つなぎ直したあと、まだ確かめられていないエラーの発生番号(`state.errors` の一部)
    pub unconfirmed: BTreeSet<u64>,
    pub temps: TempHistory,
    /// `peripherie.camera == 1`
    pub camera_present: bool,
    /// 届いたレポートの種類ごとの数(`printer-check` が出す)
    pub report_counts: BTreeMap<ReportType, u32>,
}

impl PrinterSnapshot {
    /// 起動直後(まだ何もつないでいない)。
    pub fn initial() -> Self {
        Self {
            generation: 0,
            link: Link::Connecting,
            disconnects: 0,
            subscribed: false,
            reached_subscribe: false,
            last_info_at: None,
            first_info_at: None,
            remain_at: None,
            state: PrinterState::default(),
            unconfirmed: BTreeSet::new(),
            temps: TempHistory::default(),
            camera_present: false,
            report_counts: BTreeMap::new(),
        }
    }

    /// 最後の `info` からの経過(受けていなければ `None`)。
    #[allow(dead_code)] // 描画(T3 以降)が読む
    pub fn info_age(&self, now: Instant) -> Option<Duration> {
        self.last_info_at.map(|t| now.saturating_duration_since(t))
    }

    /// STALE: `Online` のまま、最後の `info` から `stale_secs` 以上たった。
    pub fn is_stale(&self, now: Instant, stale_secs: u64) -> bool {
        matches!(self.link, Link::Online)
            && self.last_info_at.is_some_and(|t| {
                now.saturating_duration_since(t) >= Duration::from_secs(stale_secs)
            })
    }

    /// 確かめられているエラー: `Online` で STALE でない間に開いているもの(未確認のものは除く)。
    pub fn confirmed_errors(&self, now: Instant, stale_secs: u64) -> Vec<&PrinterError> {
        if !matches!(self.link, Link::Online) || self.is_stale(now, stale_secs) {
            return Vec::new();
        }
        self.state
            .errors
            .iter()
            .filter(|e| !self.unconfirmed.contains(&e.occurrence))
            .collect()
    }

    /// 印刷中: `Online` で STALE でなく、ジョブがあって終わっていない。
    pub fn is_printing(&self, now: Instant, stale_secs: u64) -> bool {
        matches!(self.link, Link::Online)
            && !self.is_stale(now, stale_secs)
            && self.state.job.as_ref().is_some_and(|j| j.end.is_none())
    }
}

/// worker が書き、Provider が読む共有の置き場。ロックを持つのは `Arc` を差し替える・複製する一瞬だけ。
#[derive(Clone)]
pub struct Shared {
    inner: Arc<Mutex<Arc<PrinterSnapshot>>>,
}

impl Shared {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Arc::new(PrinterSnapshot::initial()))),
        }
    }

    /// 差し替える。ロックが毒されていても(`PoisonError`)中身を取り出して使い続ける。
    pub fn publish(&self, snap: Arc<PrinterSnapshot>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        *g = snap;
    }

    /// 最新を複製して返す(待つ)。`printer-check` と試験が読む。
    pub fn load(&self) -> Arc<PrinterSnapshot> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// 待たずに読む。書き込み中(`WouldBlock`)なら `None`。毒されていても取り出す。
    pub fn try_load(&self) -> Option<Arc<PrinterSnapshot>> {
        match self.inner.try_lock() {
            Ok(g) => Some(g.clone()),
            Err(TryLockError::Poisoned(p)) => Some(p.into_inner().clone()),
            Err(TryLockError::WouldBlock) => None,
        }
    }
}

impl Default for Shared {
    fn default() -> Self {
        Self::new()
    }
}

/// 取得した最新値を毎周期 `World::printer` に写す。ブロックしない。世代が変わったときだけ `Arc` を差し替える
/// (中身は複製しない)。キオスクと同じ寿命で、捨てられるときに worker の停止の印を立てる(待たない)。
pub struct PrinterProvider {
    shared: Shared,
    stop: Arc<AtomicBool>,
}

impl PrinterProvider {
    /// 停止の印を持たない(worker を起動していない)Provider。
    #[cfg(test)]
    pub fn new(shared: Shared) -> Self {
        Self::with_stop(shared, Arc::new(AtomicBool::new(false)))
    }

    /// worker と共有する停止の印を持つ。捨てられたとき(キオスクの終わり)に印を立てる。
    pub fn with_stop(shared: Shared, stop: Arc<AtomicBool>) -> Self {
        Self { shared, stop }
    }
}

impl Drop for PrinterProvider {
    fn drop(&mut self) {
        // worker は探索・制御・接続・読み取りの間に印を見て終わる。join はしない(終了を遅らせない)
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Provider for PrinterProvider {
    fn update(&mut self, world: &mut World) {
        // 書き込み中なら前回の値のまま
        let Some(snap) = self.shared.try_load() else {
            return;
        };
        if world.printer.as_ref().map(|p| p.generation) != Some(snap.generation) {
            world.printer = Some(snap);
        }
    }
}

/// 取得の開始結果。
pub struct Started {
    pub shared: Shared,
    /// worker の停止の印(`PrinterProvider::with_stop` に渡す)
    pub stop: Arc<AtomicBool>,
    /// 画面とカメラの状態機械の共有値(`camera = "auto"` で `video` 付きのビルドのときだけ。無ければ画面はカメラを出さない)
    pub camera: Option<camera::CameraShared>,
}

/// 取得を始める。無効なら `None`(スレッドも作らない)。始められなければ `None`(画面も出さない)。
pub fn start(cfg: &crate::config::ConfigPrinter) -> Option<Started> {
    if !cfg.enabled {
        return None;
    }
    worker::install_panic_hook();
    let shared = Shared::new();
    let stop = Arc::new(AtomicBool::new(false));
    let mut wiring = match worker::Wiring::production(cfg, stop.clone()) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("printer: 起動できない({e})");
            return None;
        }
    };
    // カメラ: `camera = "auto"` で `video` 付きのビルドのときだけ、状態機械を worker に持たせる(`off` ではコマンドも
    // スレッドも作らない)
    let camera = camera::production(cfg.camera == "auto").map(|(controller, shared)| {
        wiring.camera = Some(controller);
        shared
    });
    match worker::spawn(cfg, wiring, shared.clone(), stop.clone()) {
        Ok(_) => Some(Started {
            shared,
            stop,
            camera,
        }),
        Err(_) => {
            eprintln!("printer: スレッドを起動できない");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn online(last: Instant) -> PrinterSnapshot {
        PrinterSnapshot {
            link: Link::Online,
            last_info_at: Some(last),
            ..PrinterSnapshot::initial()
        }
    }

    /// AC5(単体): 時刻を進めると、`stale_secs` ちょうどで STALE になる。切断・未取得は STALE ではない。
    #[test]
    fn stale_is_decided_by_the_age_of_the_last_info() {
        let t0 = Instant::now();
        let s = online(t0);
        assert!(!s.is_stale(t0, 60));
        assert!(!s.is_stale(t0 + Duration::from_secs(59), 60));
        assert!(s.is_stale(t0 + Duration::from_secs(60), 60));
        assert!(s.is_stale(t0 + Duration::from_secs(3600), 60));
        assert_eq!(
            s.info_age(t0 + Duration::from_secs(7)),
            Some(Duration::from_secs(7))
        );
        // 切断したあとは STALE とは言わない(OFFLINE の表示になる)
        let mut off = online(t0);
        off.link = Link::Offline {
            since: t0,
            reason: LinkError::Timeout,
        };
        assert!(!off.is_stale(t0 + Duration::from_secs(600), 60));
        // まだ一度も info を受けていない
        assert!(!PrinterSnapshot::initial().is_stale(t0 + Duration::from_secs(600), 60));
    }

    /// 印刷中・確かめられたエラーは、`Online` で STALE でない間だけ。未確認のエラーは数えない。
    #[test]
    fn printing_and_confirmed_errors_need_a_fresh_online_link() {
        use report::{ErrorSource, Job, JobEnd, ReportKind};
        let t0 = Instant::now();
        let mut s = online(t0);
        let job = |end: Option<JobEnd>| Job {
            filename: None,
            model_name: None,
            state: None,
            state_kind: None,
            task_id: None,
            print_status: None,
            progress: None,
            curr_layer: None,
            total_layers: None,
            print_time_min: None,
            remain_time_min: None,
            paused: false,
            resuming: false,
            end,
        };
        s.state.job = Some(job(None));
        let err = |occurrence| PrinterError {
            source: ErrorSource::Report(ReportKind::Info),
            code: 5,
            msg: String::new(),
            occurrence,
            opened_at: std::time::SystemTime::UNIX_EPOCH,
            at_open: report::ErrorContext::default(),
        };
        s.state.errors = vec![err(1), err(2)];
        s.unconfirmed.insert(2);
        assert!(s.is_printing(t0, 60));
        let confirmed: Vec<u64> = s
            .confirmed_errors(t0, 60)
            .iter()
            .map(|e| e.occurrence)
            .collect();
        assert_eq!(confirmed, [1], "未確認の 2 は数えない");
        // STALE になると、どちらも無い
        let later = t0 + Duration::from_secs(61);
        assert!(!s.is_printing(later, 60));
        assert!(s.confirmed_errors(later, 60).is_empty());
        // ジョブが終わっていれば印刷中ではない
        s.state.job = Some(job(Some(JobEnd::Finished)));
        assert!(!s.is_printing(t0, 60));
        // 切断中は確かめられたエラーは無い
        s.link = Link::Offline {
            since: t0,
            reason: LinkError::Unreachable,
        };
        assert!(s.confirmed_errors(t0, 60).is_empty());
    }

    #[test]
    fn temp_history_keeps_the_latest_180_points() {
        let t0 = Instant::now();
        let mut h = TempHistory::default();
        for i in 0..(TEMP_HISTORY_POINTS + 20) {
            h.push(TempSample {
                at: t0,
                nozzle: Some(i as i32),
                bed: None,
            });
        }
        assert_eq!(h.len(), TEMP_HISTORY_POINTS);
        assert_eq!(h.iter().next().and_then(|s| s.nozzle), Some(20));
    }

    /// Provider は世代が変わったときだけ差し替える。書き込み中(ロック中)は前の値のまま。毒されても使い続ける。
    #[test]
    fn provider_swaps_only_on_a_new_generation_and_survives_contention_and_poison() {
        let shared = Shared::new();
        let mut p = PrinterProvider::new(shared.clone());
        let mut w = World::default();
        p.update(&mut w);
        assert_eq!(w.printer.as_ref().map(|s| s.generation), Some(0));
        let first = w.printer.clone().unwrap();
        // 世代が同じなら Arc をそのまま(差し替えない)
        p.update(&mut w);
        assert!(Arc::ptr_eq(&first, w.printer.as_ref().unwrap()));
        // 新しい世代
        let mut next = PrinterSnapshot::initial();
        next.generation = 1;
        shared.publish(Arc::new(next));
        p.update(&mut w);
        assert_eq!(w.printer.as_ref().map(|s| s.generation), Some(1));
        // ロック中(書き込み中)は前の値のまま、待たない
        let mut newer = PrinterSnapshot::initial();
        newer.generation = 2;
        {
            let _held = shared.inner.lock().unwrap();
            p.update(&mut w);
            assert_eq!(w.printer.as_ref().map(|s| s.generation), Some(1));
        }
        shared.publish(Arc::new(newer));
        // 毒されたロックでも読めて、書ける
        let poisoner = shared.clone();
        let _ = std::thread::spawn(move || {
            let _g = poisoner.inner.lock().unwrap();
            panic!("test: poison the lock");
        })
        .join();
        assert!(shared.inner.is_poisoned());
        p.update(&mut w);
        assert_eq!(w.printer.as_ref().map(|s| s.generation), Some(2));
        let mut last = PrinterSnapshot::initial();
        last.generation = 3;
        shared.publish(Arc::new(last));
        p.update(&mut w);
        assert_eq!(w.printer.as_ref().map(|s| s.generation), Some(3));
    }

    #[test]
    fn a_disabled_printer_starts_nothing() {
        let cfg = crate::config::ConfigPrinter::default();
        assert!(!cfg.enabled);
        assert!(start(&cfg).is_none());
    }
}
