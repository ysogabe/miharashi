//! プリンタのカメラ(Issue #105 T7。設計は docs/printer/design.md「カメラ(`camera.rs` と `LiveDecoder`)」)。
//!
//! 既定は `camera = "off"` で、コマンドもスレッドも作らない。`auto` で `video` 付きの Linux のビルドのときだけ、この
//! モジュールの状態機械(`CameraController`)を worker が持つ。
//!
//! ```text
//! 画面 ──CameraShared::set_want(on)──▶ 希望(最新の 1 つ。3 秒更新が無ければ off)
//!                                            │
//!   worker(printer スレッド)が毎周期 `poll` ◀┘
//!     ├ 映像: Idle → Running → Stopping → Idle(生きているスレッドは最大 1 本。止めるときは印を立てるだけ)
//!     └ コマンド: 最後に送ったもの(Start / Stop / 不明)と時刻。2 秒のため・10 秒の間隔・最後のものだけ
//! 映像のスレッド(printer-camera)──最新の 1 枚(5 fps)──▶ CameraShared ──▶ 画面
//! ```
//!
//! 時計(`poll` の `now`)・映像の元(`VideoSource`)・コマンドの送り先(`poll` の戻り値を worker が送る)は
//! 差し替えられる。実機のカメラは無いので、本番の映像の元(`LiveSource`)は実機で確かめていない。
//!
//! 秘密(プリンタの IP)は、ここのログ・エラー・`Debug` に出さない。エラーは種類(`CameraFail`)だけ。
// `video` の無いビルドでは、本番の映像の元だけが無い。試験は状態機械をそのまま走らせる
#![cfg_attr(not(all(feature = "video", target_os = "linux")), allow(dead_code))]

use super::mqtt::Outgoing;
use miharashi_render::Pixmap;
use std::net::Ipv4Addr;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// 希望が `on` のまま、これだけ続いたら始める(通りすがりの表示では動かさない)。
pub const SETTLE: Duration = Duration::from_secs(2);
/// コマンドの間は、これ以上あける。
pub const COMMAND_GAP: Duration = Duration::from_secs(10);
/// 希望がこれだけ更新されなければ `off` とみなす(画面が描かれなくなった場合)。
pub const WANT_STALE: Duration = Duration::from_secs(3);
/// 映像が失敗したら、候補から外して開き直さない時間。
pub const FAIL_BACKOFF: Duration = Duration::from_secs(30);
/// 画面に渡すフレームの間隔(5 fps)。
pub const FRAME_EVERY: Duration = Duration::from_millis(200);
/// 画面に渡すフレームの最大の大きさ(中央の枠の大きさ)。
pub const MAX_FRAME: (u32, u32) = (1280, 720);
/// カメラの映像の口(`http://<IP>:18088/flv`)。
pub const CAMERA_PORT: u16 = 18088;

/// 映像の失敗の種類(値や宛先を含まない)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CameraFail {
    /// 開けない・つながらない
    Open,
    /// 期限内にフレームが来ない
    Timeout,
    /// 形式・寸法が合わない(h264 ではない・上限超え)
    Format,
    /// デコード・読み取りの失敗
    Decode,
    /// 配信が最後まで来て終わった
    Ended,
    /// panic
    Panic,
}

impl CameraFail {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Timeout => "timeout",
            Self::Format => "format",
            Self::Decode => "decode",
            Self::Ended => "ended",
            Self::Panic => "panic",
        }
    }
}

impl std::fmt::Display for CameraFail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

// ---- 画面と worker の共有値 ----

#[derive(Default)]
struct SharedState {
    /// 画面の希望(`on`)と、置いた時刻
    want: Option<(bool, Instant)>,
    /// いまフレームを受け取る映像のセッション(0 はどれも受け取らない)
    session: u64,
    /// 最新の 1 枚と、その番号(新しい 1 枚ごとに増える)
    frame: Option<Arc<Pixmap>>,
    frame_gen: u64,
    /// ここまで候補から外す(映像の失敗)
    failed_until: Option<Instant>,
}

/// 画面と worker が共有する値(希望・最新のフレーム・失敗の待ち)。ロックを持つのは値を読み書きする一瞬だけ。
#[derive(Clone, Default)]
pub struct CameraShared {
    inner: Arc<Mutex<SharedState>>,
}

impl std::fmt::Debug for CameraShared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CameraShared").finish_non_exhaustive()
    }
}

impl CameraShared {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, SharedState> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 画面が毎周期置く希望(最新の 1 つだけを持つ。描画のスレッドは待たない)。
    pub fn set_want(&self, on: bool, at: Instant) {
        self.lock().want = Some((on, at));
    }

    /// 希望が `on` か。`at` から `WANT_STALE` 更新が無ければ `off` とみなす。
    pub fn want(&self, now: Instant) -> bool {
        self.lock()
            .want
            .is_some_and(|(on, at)| on && now.saturating_duration_since(at) < WANT_STALE)
    }

    /// 映像の失敗の待ちの間か(画面は候補 `Camera` から外す)。
    pub fn failed(&self, now: Instant) -> bool {
        self.lock().failed_until.is_some_and(|t| now < t)
    }

    /// 最新の 1 枚と番号(まだ無ければ `None`)。
    pub fn frame(&self) -> Option<(u64, Arc<Pixmap>)> {
        let g = self.lock();
        g.frame.clone().map(|f| (g.frame_gen, f))
    }

    /// いまの映像の番号(0 のときはどのセッションも受け取らない)で、最新のフレームも捨てる。
    pub(crate) fn open_session(&self, session: u64) {
        let mut g = self.lock();
        g.session = session;
        g.frame = None;
        g.frame_gen = g.frame_gen.wrapping_add(1);
    }

    /// 映像のスレッドがフレームを渡す。セッションが古ければ(止めたあと)捨てる。
    pub(crate) fn push(&self, session: u64, frame: Arc<Pixmap>) -> bool {
        let mut g = self.lock();
        if g.session != session || session == 0 {
            return false;
        }
        g.frame = Some(frame);
        g.frame_gen = g.frame_gen.wrapping_add(1);
        true
    }

    pub(crate) fn set_failed_until(&self, until: Instant) {
        self.lock().failed_until = Some(until);
    }
}

// ---- 映像の元 ----

/// 映像のスレッドが受け取る口。止める印と、フレームを渡す口。
pub struct SessionCtl {
    stop: Arc<AtomicBool>,
    session: u64,
    shared: CameraShared,
}

impl SessionCtl {
    /// 止める印(`LiveDecoder` の中断のコールバックが見る)。
    pub fn stop_flag(&self) -> Arc<AtomicBool> {
        self.stop.clone()
    }

    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// 最新の 1 枚を渡す。セッションが古い(止めたあと)なら `false`(スレッドは終わってよい)。
    pub fn push(&self, frame: Arc<Pixmap>) -> bool {
        !self.stopped() && self.shared.push(self.session, frame)
    }
}

/// 映像の元(試験は差し替える)。専用スレッドの中で呼ばれ、止める印が立つか失敗するまで戻らない。
/// 止める印で終わるときは `Ok(())`。配信が終わった・開けない・フレームが来ないなどは `Err`。
pub trait VideoSource: Send + Sync + 'static {
    fn run(&self, ip: Ipv4Addr, ctl: &SessionCtl) -> Result<(), CameraFail>;
}

// ---- 映像のスレッドの管理 ----

struct Session {
    stop: Arc<AtomicBool>,
    /// スレッドが失敗で終わった(止める印のせいではない)
    failed: Arc<Mutex<Option<CameraFail>>>,
    handle: Option<JoinHandle<()>>,
}

impl Session {
    fn finished(&self) -> bool {
        self.handle.as_ref().is_none_or(|h| h.is_finished())
    }

    fn failure(&self) -> Option<CameraFail> {
        *self.failed.lock().unwrap_or_else(|e| e.into_inner())
    }
}

enum Video {
    Idle,
    Running(Session),
    /// 止める印を立てて、スレッドが終わるのを待っている(待つだけで、`join` はしない)
    Stopping(Session),
}

/// 最後にプリンタへ送ったカメラのコマンド。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sent {
    /// まだ何も送っていない
    Nothing,
    Start,
    Stop,
    /// 開始を送ったあとで MQTT が切れた、またはコマンドの書き込みに失敗した(止まったかどうか分からない)
    Unknown,
}

/// worker が持つカメラの状態機械。`poll` を worker の周期ごとに呼ぶと、送るべきコマンドが(あれば)返る。
/// 映像とコマンドは別々の状態で持つ。`catch_unwind` の外(`Worker`)に置く。
pub struct CameraController {
    shared: CameraShared,
    source: Arc<dyn VideoSource>,
    video: Video,
    next_session: u64,
    /// 希望が `on` になった(続いている)時刻
    on_since: Option<Instant>,
    sent: Sent,
    last_command_at: Option<Instant>,
    /// MQTT がつながって購読できている
    link_up: bool,
}

impl std::fmt::Debug for CameraController {
    /// 状態の名前だけ(宛先や映像の元の中身は出さない)。
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let video = match &self.video {
            Video::Idle => "idle",
            Video::Running(_) => "running",
            Video::Stopping(_) => "stopping",
        };
        f.debug_struct("CameraController")
            .field("video", &video)
            .field("sent", &self.sent)
            .field("link_up", &self.link_up)
            .finish_non_exhaustive()
    }
}

impl Drop for CameraController {
    /// キオスクの終わり: 映像のスレッドに止める印を立てる(待たない)。
    fn drop(&mut self) {
        self.stop_video();
    }
}

impl CameraController {
    pub fn new(shared: CameraShared, source: Arc<dyn VideoSource>) -> Self {
        Self {
            shared,
            source,
            video: Video::Idle,
            next_session: 1,
            on_since: None,
            sent: Sent::Nothing,
            last_command_at: None,
            link_up: false,
        }
    }

    /// MQTT の購読ができた。希望が `on` なら 2 秒のためから始める。
    pub fn on_link_up(&mut self) {
        self.link_up = true;
        self.on_since = None;
    }

    /// MQTT が切れた(どの出口でも呼ぶ。何度呼んでもよい)。映像を止め、開始を送っていたなら「わからない」にする
    /// (つなぎ直したあと、希望が `on` でなければ後始末の Stop を 1 回送る)。何も送っていない・Stop 済みなら、
    /// 切れても何も送らない(カメラの無いプリンタに、再接続のたびにコマンドを送らない)。
    pub fn on_link_down(&mut self) {
        self.link_up = false;
        self.on_since = None;
        self.stop_video();
        if self.sent == Sent::Start {
            self.sent = Sent::Unknown;
        }
    }

    /// `poll` が返したコマンドの書き込みに失敗した(worker が、接続を切る前に呼ぶ)。届いたかどうか分からないので、
    /// 開始も停止も「わからない」に戻す。つなぎ直したあと、希望が `on` でなければ後始末の Stop を、間隔を守って送り直す
    /// (希望が `on` なら Start を送り直す)。`now` は書き込みが失敗して戻った時刻で、送り直しの間隔の起点にする。
    pub fn on_command_failed(&mut self, now: Instant) {
        if matches!(self.sent, Sent::Start | Sent::Stop) {
            self.sent = Sent::Unknown;
        }
        self.last_command_at = Some(now);
    }

    /// 映像のスレッドを止める(印を立て、最新のフレームも捨てる)。待たない。
    fn stop_video(&mut self) {
        match std::mem::replace(&mut self.video, Video::Idle) {
            Video::Running(s) => {
                s.stop.store(true, Ordering::Relaxed);
                self.video = Video::Stopping(s);
            }
            // 止めている最中のスレッドは、終わるまで覚えておく(忘れると、重ねて次を起こしてしまう)
            other => self.video = other,
        }
        // どのセッションのフレームも受け取らない(古いスレッドが渡したものは捨てる)
        if self.shared.lock().session != 0 {
            self.shared.open_session(0);
        }
    }

    /// スレッドが終わっていれば後始末する。失敗で終わったなら、候補から外す時間を置く。
    fn reap(&mut self, now: Instant) {
        match std::mem::replace(&mut self.video, Video::Idle) {
            Video::Running(s) if s.finished() => {
                if s.failure().is_some() || !s.stop.load(Ordering::Relaxed) {
                    self.shared.set_failed_until(now + FAIL_BACKOFF);
                }
                self.shared.open_session(0);
            }
            Video::Stopping(s) if s.finished() => {}
            other => self.video = other,
        }
    }

    /// 映像のスレッドを起こす(生きているスレッドが無いときだけ)。
    fn start_video(&mut self, ip: Ipv4Addr, now: Instant) {
        if !matches!(self.video, Video::Idle) {
            return;
        }
        let id = self.next_session;
        self.next_session = self.next_session.wrapping_add(1).max(1);
        let stop = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(Mutex::new(None));
        let ctl = SessionCtl {
            stop: stop.clone(),
            session: id,
            shared: self.shared.clone(),
        };
        let (source, failed_w) = (self.source.clone(), failed.clone());
        self.shared.open_session(id);
        let spawned = std::thread::Builder::new()
            .name("printer-camera".into())
            .spawn(move || {
                // 読み取りの panic は失敗として扱う(スレッドは終わるだけで、キオスクは落ちない)
                let r = catch_unwind(AssertUnwindSafe(|| source.run(ip, &ctl)));
                let fail = match r {
                    Ok(Ok(())) if ctl.stopped() => None,
                    // 止める印が立っていないのに、配信が終わった
                    Ok(Ok(())) => Some(CameraFail::Ended),
                    Ok(Err(_)) if ctl.stopped() => None,
                    Ok(Err(e)) => Some(e),
                    Err(_) => Some(CameraFail::Panic),
                };
                *failed_w.lock().unwrap_or_else(|e| e.into_inner()) = fail;
            });
        match spawned {
            Ok(handle) => {
                self.video = Video::Running(Session {
                    stop,
                    failed,
                    handle: Some(handle),
                });
            }
            Err(_) => {
                self.shared.open_session(0);
                self.shared.set_failed_until(now + FAIL_BACKOFF);
            }
        }
    }

    /// 映像が動いている(スレッドが生きている)。
    #[cfg(test)]
    pub fn video_alive(&self) -> bool {
        !matches!(self.video, Video::Idle)
    }

    /// worker の周期ごとに呼ぶ。`ip` はその周期のプリンタの IP、`present` は `camera_present`。
    /// 送るべきコマンドがあれば返す(worker が送る。送れなければ `on_command_failed` のあと接続が切れて `on_link_down` が呼ばれる)。
    pub fn poll(&mut self, now: Instant, ip: Ipv4Addr, present: bool) -> Option<Outgoing> {
        self.reap(now);
        // カメラの無いプリンタ・購読できていない間は、希望が何であっても何もしない
        let want = self.link_up && present && self.shared.want(now);
        if want {
            self.on_since.get_or_insert(now);
        } else {
            self.on_since = None;
            // 希望が消えたら、コマンドを待たずに映像をすぐ止める
            self.stop_video();
        }
        let failed = self.shared.failed(now);
        let settled = want
            && !failed
            && self
                .on_since
                .is_some_and(|t| now.saturating_duration_since(t) >= SETTLE);
        let gap_ok = self
            .last_command_at
            .is_none_or(|t| now.saturating_duration_since(t) >= COMMAND_GAP);
        // 送るもの: 間にどう変わっても、いまの希望に合う最後のものだけ(コマンドの間は 10 秒以上あける)
        let command = if !(self.link_up && present) {
            None
        } else if want && !failed {
            // 要る: 2 秒のあと、開始を送っていなければ開始
            (settled && self.sent != Sent::Start && gap_ok).then_some(Outgoing::CameraStart)
        } else {
            // 要らない(映像の失敗の間も): 開始を送っていた(かもしれない)なら、後始末の Stop
            (matches!(self.sent, Sent::Start | Sent::Unknown) && gap_ok)
                .then_some(Outgoing::CameraStop)
        };
        match command {
            Some(Outgoing::CameraStart) => {
                self.sent = Sent::Start;
                self.last_command_at = Some(now);
            }
            Some(Outgoing::CameraStop) => {
                self.sent = Sent::Stop;
                self.last_command_at = Some(now);
            }
            _ => {}
        }
        // 映像は、開始を送ってある間だけ起こす(プリンタが配信している間)
        if settled && self.sent == Sent::Start {
            self.start_video(ip, now);
        }
        command
    }
}

// ---- 本番の映像の元(`video` 付きのビルドだけ) ----

#[cfg(all(feature = "video", target_os = "linux"))]
pub use live::LiveSource;

#[cfg(all(feature = "video", target_os = "linux"))]
mod live {
    use super::*;
    use miharashi_video::{LiveDecoder, LiveError, LiveOptions, fit_within};

    /// 開くのをやり直す間隔(開始のコマンドの直後は、プリンタが配信を始めるまで少しかかる)。
    const OPEN_RETRY: Duration = Duration::from_secs(1);
    /// `open` + `find_stream_info` の全体の予算(やり直しを含む)。
    const OPEN_BUDGET: Duration = Duration::from_secs(10);

    /// `LiveDecoder` で `http://<IP>:<port>/flv` を読み、5 fps に間引いて最大 1280×720 の RGBA を渡す。
    pub struct LiveSource {
        port: u16,
    }

    impl LiveSource {
        pub fn new() -> Self {
            Self { port: CAMERA_PORT }
        }

        /// 試験用: ローカルのサーバーの口に向ける。
        #[cfg(test)]
        pub fn on_port(port: u16) -> Self {
            Self { port }
        }
    }

    fn fail_of(e: LiveError) -> CameraFail {
        match e {
            LiveError::Open | LiveError::NoVideo | LiveError::Options => CameraFail::Open,
            LiveError::Timeout => CameraFail::Timeout,
            LiveError::Codec | LiveError::TooLarge => CameraFail::Format,
            LiveError::Decode | LiveError::Read | LiveError::Stopped => CameraFail::Decode,
            LiveError::Ended => CameraFail::Ended,
        }
    }

    /// 止める印を見ながら眠る。止める印が立ったら `false`。
    fn sleep_unless_stopped(ctl: &SessionCtl, total: Duration) -> bool {
        let end = Instant::now() + total;
        while Instant::now() < end {
            if ctl.stopped() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        !ctl.stopped()
    }

    impl VideoSource for LiveSource {
        fn run(&self, ip: Ipv4Addr, ctl: &SessionCtl) -> Result<(), CameraFail> {
            miharashi_video::silence_logs();
            let started = Instant::now();
            let mut opts = LiveOptions::default();
            // 開く: 配信が始まるまで、予算の中でやり直す
            let mut dec = loop {
                let left = OPEN_BUDGET.saturating_sub(started.elapsed());
                opts.open_timeout = left.max(Duration::from_secs(1));
                match LiveDecoder::open(ip, self.port, ctl.stop_flag(), &opts) {
                    Ok(d) => break d,
                    Err(LiveError::Stopped) => return Ok(()),
                    Err(
                        e @ (LiveError::Open
                        | LiveError::Timeout
                        | LiveError::NoVideo
                        | LiveError::Read),
                    ) => {
                        if started.elapsed() + OPEN_RETRY >= OPEN_BUDGET {
                            return Err(fail_of(e));
                        }
                        if !sleep_unless_stopped(ctl, OPEN_RETRY) {
                            return Ok(());
                        }
                    }
                    Err(e) => return Err(fail_of(e)),
                }
            };
            // 読む: 全部デコードして、RGBA への変換と受け渡しだけ 5 fps に間引く
            let mut last_emit: Option<Instant> = None;
            loop {
                match dec.next_frame() {
                    Ok(()) => {}
                    Err(LiveError::Stopped) => return Ok(()),
                    Err(e) => return Err(fail_of(e)),
                }
                let now = Instant::now();
                if last_emit.is_some_and(|t| now.saturating_duration_since(t) < FRAME_EVERY) {
                    continue;
                }
                let size = fit_within((dec.width, dec.height), MAX_FRAME);
                let rgba = dec.rgba(size).map_err(fail_of)?;
                let Some(mut pm) = Pixmap::new(rgba.width, rgba.height) else {
                    return Err(CameraFail::Format);
                };
                if pm.data().len() != rgba.data.len() {
                    return Err(CameraFail::Decode);
                }
                // アルファは 255 なので、乗算済みでも同じ
                pm.data_mut().copy_from_slice(&rgba.data);
                if !ctl.push(Arc::new(pm)) {
                    return Ok(());
                }
                last_emit = Some(now);
            }
        }
    }
}

/// 本番の組み立て: `video` 付きのビルドで `camera = "auto"` のときだけ、状態機械と共有値を返す。
/// `video` の無いビルド(と Linux 以外)は、常に「使えない」(`None`)で、コマンドも送らず、候補にも出さない。
pub fn production(auto: bool) -> Option<(CameraController, CameraShared)> {
    #[cfg(all(feature = "video", target_os = "linux"))]
    {
        if !auto {
            return None;
        }
        // ffmpeg のログを早めに捨てる(カメラの URL の IP が journal に出ないように)
        miharashi_video::silence_logs();
        let shared = CameraShared::new();
        let controller = CameraController::new(shared.clone(), Arc::new(LiveSource::new()));
        Some((controller, shared))
    }
    #[cfg(not(all(feature = "video", target_os = "linux")))]
    {
        let _ = auto;
        None
    }
}

/// `video` 付きのビルドか(画面の候補 `Camera` を出せるか)。
#[cfg(test)]
pub const fn available() -> bool {
    cfg!(all(feature = "video", target_os = "linux"))
}

#[cfg(test)]
#[path = "camera_tests.rs"]
mod tests;
