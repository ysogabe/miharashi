//! プリンタの取得の worker(設計書「取得の流れ(worker)」)。
//!
//! 1 周期 = 名前解決(IPv4 だけ、1 回)→ ハンドシェイク(`handshake` + プリンタ専用の ureq の Agent)→
//! TCP(5 秒)→ TLS(ハンドシェイク全体で 10 秒。読み書き 1 回ごとに残り時間を入れる)→ CONNECT → CONNACK(15 秒)→ SUBSCRIBE → SUBACK の検証 → 問い合わせと受信。
//! 購読できただけでは `Online` にせず、有効な `info` を受けて `Online` にする。切れたら認証情報と接続の
//! バッファを捨て、待ってからハンドシェイクからやり直す(待ちは 5 秒から倍、最大 60 秒。5 秒に戻すのは
//! 有効な `info` を受けたときだけ)。
//!
//! 外界への口は `Wiring` に集める(試験で差し替える): 接続(`Connector`)、口の番号(`Ports`)、時間(`Timings`)、
//! ログ、待ち。HTTP は本番と同じ ureq の Agent がそのまま動く(試験はローカルの HTTP サーバーに向ける)。
//!
//! 秘密(token・認証情報・deviceId・IP)は、ここで作るエラー・ログ・`Debug` に出さない。エラーは `LinkError`
//! (種類だけ)。ログは「つながった / 切れた(種類)/ 内部のエラーでやり直す」だけで、理由が変わったときだけ出す。
//! worker の本体は `catch_unwind` で包み、panic したら `Offline { Internal }` にして同じ待ちを通してやり直す。
//! 発生番号のカウンタ・待ちの状態・状態の持ち主(`Collector`)は `catch_unwind` の外に置く。

use super::camera::CameraController;
use super::handshake::{self, Discovery, MAX_BODY_BYTES, Ports};
use super::mqtt::{
    self, CommandMeta, Framer, Incoming, Outgoing, Packet, QueryKind, TopicIds, decode_incoming,
    encode_outgoing,
};
use super::report::{
    Applied, ApplyCtx, ErrorSource, Outcome, PrinterState, Redactor, ReportKind, ReportType,
    apply_report,
};
use super::{Link, LinkError, PrinterSnapshot, Shared, TempHistory, TempSample};
use crate::config::ConfigPrinter;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::convert::Infallible;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream, ToSocketAddrs};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once};
use std::time::{Duration, Instant, SystemTime};

// ---- 時間 ----

/// worker が使う時間をすべてここに集める。本番は `production`(設計書の数)、試験は短い値を渡す。
#[derive(Debug, Clone)]
pub struct Timings {
    /// TCP の接続の期限
    pub tcp_connect: Duration,
    /// TLS のハンドシェイクの期限
    pub tls_handshake: Duration,
    /// CONNACK を待つ期限
    pub connack_wait: Duration,
    /// SUBACK を待つ期限
    pub suback_wait: Duration,
    /// ソケットの読み取りのタイムアウト(これごとに期限と停止の印を見る)
    pub read_tick: Duration,
    /// ソケットの書き込みのタイムアウト
    pub write_timeout: Duration,
    /// PINGREQ の間隔
    pub ping_every: Duration,
    /// 問い合わせの間隔(`poll_secs`)
    pub poll_every: Duration,
    /// 有効な `info` がこれだけ届かなければ切る
    pub info_dead: Duration,
    /// 温度の履歴に点を足す間隔
    pub temp_every: Duration,
    /// 再試行の待ちの最初と上限
    pub backoff_start: Duration,
    pub backoff_max: Duration,
    /// CONNECT に入れる keepalive(秒)
    pub keepalive_secs: u16,
}

impl Timings {
    /// 設計書の数: TCP 5 秒・TLS 10 秒・CONNACK 15 秒・読み取り 1 秒・書き込み 5 秒・PINGREQ 30 秒・温度 10 秒・
    /// 切断は `max(poll × 6, 30, stale + 30)` 秒(STALE の表示が先に出て、30 秒以上見えてから OFFLINE になる)・
    /// 待ちは 5 秒から最大 60 秒・keepalive 60 秒。
    pub fn production(poll_secs: u64, stale_secs: u64) -> Self {
        let poll = Duration::from_secs(poll_secs);
        let stale = Duration::from_secs(stale_secs);
        Self {
            tcp_connect: Duration::from_secs(5),
            tls_handshake: Duration::from_secs(10),
            connack_wait: Duration::from_secs(15),
            suback_wait: Duration::from_secs(15),
            read_tick: Duration::from_secs(1),
            write_timeout: Duration::from_secs(5),
            ping_every: Duration::from_secs(30),
            poll_every: poll,
            info_dead: poll
                .saturating_mul(6)
                .max(Duration::from_secs(30))
                .max(stale.saturating_add(Duration::from_secs(30))),
            temp_every: Duration::from_secs(10),
            backoff_start: Duration::from_secs(5),
            backoff_max: Duration::from_secs(60),
            keepalive_secs: 60,
        }
    }
}

/// 再試行の待ち。5 秒から倍にして最大 60 秒。`reset` は有効な `info` を受けたときだけ呼ぶ。
#[derive(Debug, Clone)]
pub struct Backoff {
    start: Duration,
    max: Duration,
    next: Duration,
}

impl Backoff {
    pub fn new(start: Duration, max: Duration) -> Self {
        Self {
            start,
            max,
            next: start,
        }
    }

    /// 今回の待ちを返し、次回の待ちを倍にする(上限まで)。
    pub fn take(&mut self) -> Duration {
        let wait = self.next;
        self.next = wait.saturating_mul(2).min(self.max);
        wait
    }

    pub fn reset(&mut self) {
        self.next = self.start;
    }
}

// ---- 接続 ----

/// 読み書きできる接続(本番は TLS、試験は平文の TCP)。タイムアウトは `Connector` が設定して返す。
pub trait Conn: Read + Write + Send {}
impl<T: Read + Write + Send> Conn for T {}

/// ブローカーへの接続の作り方。本番は TCP → TLS、試験は平文の TCP をそのまま返す。
pub trait Connector: Send {
    /// `ip:port` へつなぐ。返す接続は、読み取りのタイムアウトが `t.read_tick`、書き込みが `t.write_timeout`。
    fn connect(&mut self, ip: Ipv4Addr, port: u16, t: &Timings)
    -> Result<Box<dyn Conn>, LinkError>;
}

fn is_timeout(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// 本番の接続: TCP(`tcp_connect`)→ TLS(`tls_handshake`)。証明書は検証しない(`mqtt` の中の verifier)。
pub struct TlsConnector {
    config: Arc<rustls::ClientConfig>,
}

impl TlsConnector {
    pub fn new() -> Result<Self, LinkError> {
        Ok(Self {
            config: mqtt::tls_client_config()?,
        })
    }
}

impl Connector for TlsConnector {
    fn connect(
        &mut self,
        ip: Ipv4Addr,
        port: u16,
        t: &Timings,
    ) -> Result<Box<dyn Conn>, LinkError> {
        let addr = SocketAddr::V4(SocketAddrV4::new(ip, port));
        let mut sock = TcpStream::connect_timeout(&addr, t.tcp_connect).map_err(|e| {
            if is_timeout(&e) {
                LinkError::Timeout
            } else {
                LinkError::Unreachable
            }
        })?;
        // 失敗しても動く(遅くなるだけ)ものは無視する
        let _ = sock.set_nodelay(true);
        let name = rustls::pki_types::ServerName::IpAddress(IpAddr::V4(ip).into());
        let mut conn =
            rustls::ClientConnection::new(self.config.clone(), name).map_err(|_| LinkError::Tls)?;
        // TLS の 10 秒は、ハンドシェイク全体の期限。1 回の読み書きごとに残り時間をタイムアウトに入れ、
        // 1 回ごとに期限を見る(`complete_io` は内部で何度も読み書きするので、少しずつ返す相手に期限が効かない)
        let deadline = Instant::now() + t.tls_handshake;
        handshake_tls(&mut conn, &mut sock, deadline, t.write_timeout)?;
        sock.set_read_timeout(Some(t.read_tick))
            .and_then(|()| sock.set_write_timeout(Some(t.write_timeout)))
            .map_err(|_| LinkError::Internal)?;
        Ok(Box::new(TlsStream { conn, sock }))
    }
}

/// ハンドシェイクのあとの TLS の接続。`rustls::StreamOwned` は、平文が得られるまで内部で読み取りを繰り返す
/// (TLS のレコードが少しずつ届くと、1 回の `read` から戻らず、停止の確認や MQTT の期限の判定に戻れない)ので、
/// 使わない。`read` は 1 回につきソケットの読み取り(`read_tick` のタイムアウト)を高々 1 回だけして、平文が
/// 得られなければ `WouldBlock` で戻る(`Wire::fill` はこれを時間切れの 1 周として扱う)。
/// TLS 1.3 のハンドシェイクのあとに届くセッションチケットなどは、この読み取りの中で処理して読み捨てる。
struct TlsStream {
    conn: rustls::ClientConnection,
    sock: TcpStream,
}

impl TlsStream {
    /// 溜まっている TLS の出力(平文を暗号化したもの・アラート・鍵の更新の返事)をソケットへ書く。
    fn write_pending(&mut self) -> io::Result<()> {
        while self.conn.wants_write() {
            match self.conn.write_tls(&mut self.sock) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

impl Read for TlsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        // 先に、すでに復号できている平文を返す
        match self.conn.reader().read(buf) {
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
        self.write_pending()?;
        // ソケットの読み取りは 1 回だけ(タイムアウトは `read_tick`)
        let n = self.conn.read_tls(&mut self.sock)?;
        if n == 0 {
            // 相手が TCP を閉じた。TLS の閉じ方(close_notify の有無)は rustls が決める: 正しく閉じたなら `Ok(0)`、
            // 閉じの通知なしの切断なら `UnexpectedEof`(どちらも worker では `Unreachable`)
            self.conn
                .process_new_packets()
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            return match self.conn.reader().read(buf) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    Err(io::ErrorKind::UnexpectedEof.into())
                }
                other => other,
            };
        }
        self.conn
            .process_new_packets()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        // 処理で返事(アラート・鍵の更新)が溜まったら書く
        self.write_pending()?;
        match self.conn.reader().read(buf) {
            Ok(n) => Ok(n),
            // 平文が出る前(セッションチケットだけ・レコードの途中)。呼び出し側は、時間切れの 1 周として扱って戻る
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                Err(io::ErrorKind::WouldBlock.into())
            }
            Err(e) => Err(e),
        }
    }
}

impl Write for TlsStream {
    /// 平文を TLS の送信の列に受け入れて、受けたバイト数を返す(ソケットへは書かない)。暗号文の送信の失敗は
    /// `flush` から返す(受け入れたバイトの `Err` を返して、書けたか不明にしない)。
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.conn.writer().write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.conn.writer().flush()?;
        self.write_pending()?;
        self.sock.flush()
    }
}

/// TLS のハンドシェイクを `deadline` までに終える。読み書きの 1 回ごとに、残り時間をソケットのタイムアウトにする。
/// 終わったときにも期限を過ぎていれば失敗(`Timeout`)にする。
fn handshake_tls(
    conn: &mut rustls::ClientConnection,
    sock: &mut TcpStream,
    deadline: Instant,
    write_timeout: Duration,
) -> Result<(), LinkError> {
    let left = || deadline.saturating_duration_since(Instant::now());
    while conn.is_handshaking() || conn.wants_write() {
        if left().is_zero() {
            return Err(LinkError::Timeout);
        }
        if conn.wants_write() {
            sock.set_write_timeout(Some(
                left().min(write_timeout).max(Duration::from_millis(1)),
            ))
            .map_err(|_| LinkError::Internal)?;
            match conn.write_tls(sock) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(tls_io_error(&e)),
            }
        } else if conn.wants_read() {
            sock.set_read_timeout(Some(left().max(Duration::from_millis(1))))
                .map_err(|_| LinkError::Internal)?;
            match conn.read_tls(sock) {
                // 相手が閉じた
                Ok(0) => return Err(LinkError::Tls),
                Ok(_) => {
                    conn.process_new_packets().map_err(|_| LinkError::Tls)?;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(tls_io_error(&e)),
            }
        } else {
            // 読みも書きもいらないのにハンドシェイク中(起きないはずの状態)
            return Err(LinkError::Tls);
        }
    }
    if Instant::now() >= deadline {
        return Err(LinkError::Timeout);
    }
    Ok(())
}

fn tls_io_error(e: &io::Error) -> LinkError {
    if is_timeout(e) {
        LinkError::Timeout
    } else {
        LinkError::Tls
    }
}

// ---- 外界への口 ----

/// ログの出し先(本番は stderr、試験は集める)。
pub type LogFn = Arc<dyn Fn(&str) + Send + Sync>;
/// 待ち(本番は停止の印を見ながら眠る。試験は記録して即座に返す)。
pub type SleepFn = Box<dyn FnMut(Duration) + Send>;

/// worker が外界に触れる口。試験はここを差し替える。
pub struct Wiring {
    pub connector: Box<dyn Connector>,
    pub ports: Ports,
    pub timings: Timings,
    pub log: LogFn,
    pub sleep: SleepFn,
    /// 受信済みの処理と `printer-check` の期限の確定を同期させる口
    pub gate: Arc<Gate>,
    /// カメラの状態機械(`camera = "auto"` で `video` 付きのビルドのときだけ。`None` ならカメラのコマンドもスレッドも
    /// 作らない。`printer-check` は `None` のまま)。`catch_unwind` の外(`Worker`)で持つ
    pub camera: Option<CameraController>,
}

/// 受信済みのパケットの処理(合成して公開するまで)と、`printer-check` の期限の確定を同期させる口。
///
/// worker は、読み取りが返ってパケットを受けたら `enter` で処理に入り(受信時刻はそのあとに記録する)、受けたものを
/// 全部合成して公開したら `leave` する。書き込みや接続の待ちは、この間に入れない。`printer-check` は期限を確定する
/// とき `seal` で、処理中ならその公開が終わるまで待ち(上限つき)、以後の `enter` を断る。断られたパケットは、
/// 期限の確定より後に受けたものとして捨てる。確定のときのスナップショットは `seal` の中で読むので、期限内に
/// 受けて処理に入った `info` は必ず入り、そのあとの停止(`Internal`)は入らない。
#[derive(Default)]
pub struct Gate {
    state: Mutex<GateState>,
    cv: Condvar,
    /// 試験用: 受けたレポートを合成する前に待つ長さ(ミリ秒。解析・公開が遅い状況を作る)
    #[cfg(test)]
    pub(crate) apply_delay_ms: AtomicU64,
    /// 試験用: `seal` が待っているあいだ、ロックを放して眠る長さ(ミリ秒。処理を終えた worker が、`seal` のロックの
    /// 取り直しより先に次のパケットを読む状況を作る)。0 なら通常どおり Condvar で待つ
    #[cfg(test)]
    pub(crate) seal_relock_delay_ms: AtomicU64,
}

#[derive(Default)]
struct GateState {
    busy: bool,
    sealed: bool,
    /// 封印のあとに `enter` を断った(受けたパケットを捨てて接続を終えた)。接続の失敗ではない
    refused: bool,
}

impl Gate {
    fn lock(&self) -> std::sync::MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 受信済みの処理に入る。封印されたあとなら `false`(処理に入らない)。
    fn enter(&self) -> bool {
        let mut st = self.lock();
        if st.sealed {
            st.refused = true;
            return false;
        }
        st.busy = true;
        true
    }

    /// 封印のあとの受信を断って終えたか(`attempt_guarded` が、接続の失敗と区別するために見る)。
    fn refused(&self) -> bool {
        self.lock().refused
    }

    /// 受信済みの処理を終えた(公開まで済んだ)。
    fn leave(&self) {
        self.lock().busy = false;
        self.cv.notify_all();
    }

    /// 封印する(以後の `enter` は断る)。処理中なら、終わるまで `wait` を上限に待つ。そのあと、封印したまま
    /// ロックの下で `f` を実行して返す(`f` の間は `enter` も待たされる)。
    pub fn seal<R>(&self, wait: Duration, f: impl FnOnce() -> R) -> R {
        let end = Instant::now() + wait;
        let mut st = self.lock();
        st.sealed = true;
        while st.busy {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            #[cfg(test)]
            {
                let ms = self.seal_relock_delay_ms.load(Ordering::Relaxed);
                if ms > 0 {
                    drop(st);
                    std::thread::sleep(left.min(Duration::from_millis(ms)));
                    st = self.lock();
                    continue;
                }
            }
            st = self
                .cv
                .wait_timeout(st, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        f()
    }

    #[cfg(test)]
    fn test_delay(&self) {
        let ms = self.apply_delay_ms.load(Ordering::Relaxed);
        if ms > 0 {
            std::thread::sleep(Duration::from_millis(ms));
        }
    }
}

impl Wiring {
    /// 本番: TLS・固定の口・設計書の時間・stderr・停止の印を見ながらの眠り。
    pub fn production(cfg: &ConfigPrinter, stop: Arc<AtomicBool>) -> Result<Self, LinkError> {
        Ok(Self {
            connector: Box::new(TlsConnector::new()?),
            ports: Ports::STANDARD,
            timings: Timings::production(cfg.poll_secs, cfg.stale_secs),
            log: Arc::new(|line| eprintln!("{line}")),
            sleep: Box::new(move |d| sleep_unless_stopped(d, &stop)),
            gate: Arc::new(Gate::default()),
            camera: None,
        })
    }
}

fn sleep_unless_stopped(total: Duration, stop: &AtomicBool) {
    let step = Duration::from_millis(250);
    let end = Instant::now() + total;
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        std::thread::sleep(left.min(step));
    }
}

// ---- 取得した値の持ち主 ----

/// 受けたレポートを合成した状態と、その周辺(つなぎ直したあとの「未確認」・届いた数)。worker と `printer-check` で
/// 同じものを使う。`catch_unwind` の外に置く。
pub struct Collector {
    pub state: PrinterState,
    pub last_info_at: Option<Instant>,
    /// 最初の有効な `info` を受けた時刻(一度入れたら変えない。`printer-check` の成否と経過時間の元)
    pub first_info_at: Option<Instant>,
    /// 現在のジョブの残り時間を、最後に有効な値で更新した時刻(終了予定の基準)
    pub remain_at: Option<Instant>,
    pub camera_present: bool,
    /// つなぎ直したあと、まだ確かめられていないエラーの発生番号
    pub unconfirmed: BTreeSet<u64>,
    pub counts: BTreeMap<ReportType, u32>,
    /// 発生番号のカウンタ(やり直しでも戻さない)
    occurrences: Arc<AtomicU64>,
    redactor: Redactor,
    /// この接続のレポートで `feed_status.code` が届いた箱(古い接続の値で、箱のエラーを確かめない)
    fresh_feed: BTreeSet<u8>,
}

/// 1 つのレポートを合成した結果。
#[derive(Debug, Default, Clone, Copy)]
pub struct ApplyResult {
    pub valid_info: bool,
    /// 公開する値が変わった(合成できたレポートは、届いた数が変わるので常に変わったとする。
    /// 読めなかったレポートだけ `false`)
    pub changed: bool,
}

#[cfg(test)]
thread_local! {
    /// 試験用: このスレッドで、`n` 回目に合成するレポートの途中(状態を書き換えたあと)で panic する(1 から数える)。
    /// 本番のビルドには無い。スレッドごとなので、並列に動く別の試験に影響しない。
    pub(crate) static PANIC_AT_APPLY: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

impl Collector {
    pub fn new(occurrences: Arc<AtomicU64>) -> Self {
        Self {
            state: PrinterState::default(),
            last_info_at: None,
            first_info_at: None,
            remain_at: None,
            camera_present: false,
            unconfirmed: BTreeSet::new(),
            counts: BTreeMap::new(),
            occurrences,
            redactor: Redactor::without_secrets(),
            fresh_feed: BTreeSet::new(),
        }
    }

    /// 開いているエラーを全部「未確認」にする(切れたとき・つなぎ直すとき)。
    pub fn mark_unconfirmed(&mut self) {
        self.unconfirmed = self.state.errors.iter().map(|e| e.occurrence).collect();
    }

    /// 新しい接続の始まり(認証情報ができたあと)。伏せる値を差し替え、エラーを未確認にする。箱ごとの
    /// `feed_status.code` は残す(別の箱の部分更新で、まだ確かめていない箱のエラーが閉じないように)が、
    /// この接続で届いた箱の印は空に戻す(古い値では確かめない)。
    pub fn begin_session(&mut self, redactor: Redactor) {
        self.redactor = redactor;
        self.mark_unconfirmed();
        self.fresh_feed.clear();
        // カメラの有無は接続ごとに未確認に戻す(`peripherie` の新しい返答を受けるまで、コマンドを許さない)
        self.camera_present = false;
    }

    /// 新しい接続が終わった(認証情報を捨てる)。
    pub fn end_session(&mut self) {
        self.redactor = Redactor::without_secrets();
    }

    /// panic のあと、最後に公開した値に戻す(途中まで書き換わった状態を使い続けない)。
    pub fn restore_from(&mut self, snap: &PrinterSnapshot) {
        self.state = snap.state.clone();
        self.last_info_at = snap.last_info_at;
        self.first_info_at = snap.first_info_at;
        self.remain_at = snap.remain_at;
        self.camera_present = snap.camera_present;
        self.unconfirmed = snap.unconfirmed.clone();
        self.counts = snap.report_counts.clone();
        self.end_session();
        self.fresh_feed.clear();
    }

    /// 受けた PUBLISH の本文を合成する。
    pub fn apply(&mut self, payload: &[u8], now: Instant, wall: SystemTime) -> ApplyResult {
        let ctx = ApplyCtx {
            redactor: &self.redactor,
            occurrences: &self.occurrences,
            now: wall,
            unconfirmed: &self.unconfirmed,
            fresh_feed: &self.fresh_feed,
        };
        let Outcome::Applied(a) = apply_report(&mut self.state, payload, &ctx) else {
            return ApplyResult::default();
        };
        #[cfg(test)]
        PANIC_AT_APPLY.with(|c| match c.get() {
            Some(n) if n <= 1 => {
                c.set(None);
                panic!("test: panic while composing a report");
            }
            Some(n) => c.set(Some(n - 1)),
            None => {}
        });
        let n = self.counts.entry(a.report).or_insert(0);
        *n = n.saturating_add(1);
        if a.valid_info {
            self.last_info_at = Some(now);
            if self.first_info_at.is_none() {
                self.first_info_at = Some(now);
            }
        }
        // 終了予定の基準は、残り時間の値と揃える: `project` を読めた `info` は、有効な残り時間があれば
        // その時刻に、無ければ(ジョブが無い・`remain_time` が読めない)基準も捨てる。`project` を
        // 読めなかったレポート(温度など)は動かさない
        if a.project_read {
            self.remain_at = a.remain_read.then_some(now);
        }
        if let Some(c) = a.camera_present {
            self.camera_present = c;
        }
        self.fresh_feed.extend(a.feed_seen.iter().copied());
        self.settle(&a);
        // 合成できたレポートは、状態が変わらなくても公開する(`peripherie` は `camera_present` と届いた数だけ、
        // 値が同じ `tempature` は届いた数だけが変わる。公開が次の `info` や温度の点まで遅れないようにする)
        ApplyResult {
            valid_info: a.valid_info,
            changed: true,
        }
    }

    /// つなぎ直したあとの「確かめ直し」。発生元ごとに、確かめる・閉じる根拠を決める。
    ///
    /// - 確かめる: このレポートで「いま開いている」と読めたエラー(`confirmed`)。ただし給紙(`AceFeed`)の
    ///   元の箱がこの接続で値を届けていないときは確かめず、未確認のまま持つ(`unverified`)
    /// - 閉じる(確かめられなかった未確認のエラーだけ。レポートの `code` を読めたときは、`report.rs` の
    ///   `update_error` が 0 / 200 で閉じるので、ここで閉じるのは、番号を振れずに開き直せなかった残りだけ):
    ///   - `info` / `tempature` / `multiColorBox` / `print` 由来: その種類で `code` を読めたレポートが届いたとき
    ///     (`code` が無い・型違いのときは閉じない。有効な `info` でも同じ)
    ///   - ジョブの失敗: `project` を読めた `info` が届いたとき
    ///   - 給紙: `report.rs` の `settle_ace_feed` が、まとめの計算と同じ場所で閉じる(`getInfo` の返事だけ。
    ///     部分更新では閉じない)
    ///
    /// 根拠が届かないエラーは、未確認のまま元の発生番号を残す(そのレポートが届く前に閉じて、同じエラーを新しい
    /// 発生番号で開き直させない)。
    fn settle(&mut self, a: &Applied) {
        for o in &a.closed {
            self.unconfirmed.remove(o);
        }
        for &o in &a.confirmed {
            self.unconfirmed.remove(&o);
        }
        // 古い値に頼る給紙のエラーは、確かめられるまで未確認で持つ
        self.unconfirmed.extend(a.unverified.iter().copied());
        if self.unconfirmed.is_empty() {
            return;
        }
        let closing: Vec<(u64, ErrorSource)> = self
            .state
            .errors
            .iter()
            .filter(|e| self.unconfirmed.contains(&e.occurrence))
            .filter(|e| match e.source {
                ErrorSource::Report(ReportKind::Info) => {
                    a.report == ReportType::Info && a.code_read
                }
                ErrorSource::Report(ReportKind::Tempature) => {
                    a.report == ReportType::Tempature && a.code_read
                }
                ErrorSource::Report(ReportKind::MultiColorBox) => {
                    a.report == ReportType::MultiColorBox && a.code_read
                }
                ErrorSource::Report(ReportKind::Print) => {
                    a.report == ReportType::Print && a.code_read
                }
                ErrorSource::JobFailed => a.report == ReportType::Info && a.project_read,
                ErrorSource::AceFeed => false,
            })
            .map(|e| (e.occurrence, e.source))
            .collect();
        for (o, source) in closing {
            self.unconfirmed.remove(&o);
            self.state.errors.retain(|e| e.occurrence != o);
            if source == ErrorSource::JobFailed {
                self.state.failed_job = None;
            }
        }
    }
}

// ---- 公開 ----

/// worker の途中経過。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// SUBACK を確かめた
    Subscribed,
    /// 公開する値が変わった
    Changed { valid_info: bool },
    /// 読み取りの 1 周(時間で決まる処理に使う)
    Tick,
    /// 受けたバッチを全部公開して、受信済みの処理から出た(遅れてよいログはここで出す)
    Released,
}

/// 状態を `Shared` に出す。つながりの状態(`Link`)・温度の履歴・ログを持つ。理由が変わったときだけログを出す。
pub struct Publisher {
    shared: Shared,
    log: LogFn,
    /// 最後に公開したもの(panic のあとの復元と、変わっていないときに公開しない判断に使う)
    pub last: Arc<PrinterSnapshot>,
    link: Link,
    subscribed: bool,
    reached_subscribe: bool,
    temps: TempHistory,
    /// 切断を公開した回数(`PrinterSnapshot::disconnects`)
    disconnects: u64,
    last_temp_at: Option<Instant>,
    stale: Duration,
    temp_every: Duration,
    logged: Option<Logged>,
    /// 「つながった」のログを出す番(`Event::Released` で出す)
    online_log_due: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Logged {
    Online,
    Offline(LinkError),
}

impl Publisher {
    pub fn new(shared: Shared, log: LogFn, stale_secs: u64, temp_every: Duration) -> Self {
        let last = shared.load();
        Self {
            shared,
            log,
            last,
            link: Link::Connecting,
            subscribed: false,
            reached_subscribe: false,
            temps: TempHistory::default(),
            disconnects: 0,
            last_temp_at: None,
            stale: Duration::from_secs(stale_secs),
            temp_every,
            logged: None,
            online_log_due: false,
        }
    }

    pub fn on_event(&mut self, ev: Event, col: &Collector) {
        match ev {
            Event::Subscribed => {
                self.subscribed = true;
                self.reached_subscribe = true;
                self.publish(col);
            }
            Event::Changed { valid_info } => {
                let came_online = valid_info && !matches!(self.link, Link::Online);
                if came_online {
                    self.link = Link::Online;
                }
                // 公開が先。「つながった」のログは、そのバッチの公開と `release()` のあと(`Event::Released`)に出す
                // (ログの出力が遅くても、受けた値の公開と `printer-check` の期限の確定を待たせない)
                self.publish(col);
                if came_online && self.logged != Some(Logged::Online) {
                    self.online_log_due = true;
                }
            }
            Event::Released => {
                if std::mem::take(&mut self.online_log_due) && self.logged != Some(Logged::Online) {
                    (self.log)("printer: つながった");
                    self.logged = Some(Logged::Online);
                }
            }
            Event::Tick => {
                let now = Instant::now();
                let fresh = matches!(self.link, Link::Online)
                    && col
                        .last_info_at
                        .is_some_and(|t| now.saturating_duration_since(t) < self.stale);
                let due = self
                    .last_temp_at
                    .is_none_or(|t| now.saturating_duration_since(t) >= self.temp_every);
                if fresh && due {
                    self.temps.push(TempSample {
                        at: now,
                        nozzle: col.state.nozzle.current,
                        bed: col.state.bed.current,
                    });
                    self.last_temp_at = Some(now);
                    self.publish(col);
                }
            }
        }
    }

    /// 切れた(接続の 1 回が終わった)。`since` は切れた最初の時刻のまま、再試行の間は変えない。
    pub fn set_offline(&mut self, reason: LinkError, col: &Collector) {
        let since = match self.link {
            Link::Offline { since, .. } => since,
            _ => Instant::now(),
        };
        // 切れたことを公開するたびではなく、`Offline` に変わるときだけ進める(再試行のたびに世代を進めない。
        // `Offline` の間にエラーが確かめられることは無いので、これで切断をまたいだことは必ず分かる)
        if !matches!(self.link, Link::Offline { .. }) {
            self.disconnects = self.disconnects.wrapping_add(1);
        }
        self.link = Link::Offline { since, reason };
        self.subscribed = false;
        // 切れたので、まだ出していない「つながった」は出さない
        self.online_log_due = false;
        // 公開が先、ログはあと(ログの出力が遅くても、切れた理由の公開を待たせない)
        self.publish(col);
        if self.logged != Some(Logged::Offline(reason)) {
            if reason == LinkError::Internal {
                (self.log)("printer: 内部のエラーでやり直す");
            } else {
                (self.log)(&format!("printer: 切れた({reason})"));
            }
            self.logged = Some(Logged::Offline(reason));
        }
    }

    /// 変わったときだけ、世代を 1 つ進めて公開する(再試行のたびに世代を進めない)。
    fn publish(&mut self, col: &Collector) {
        let candidate = PrinterSnapshot {
            generation: self.last.generation,
            link: self.link.clone(),
            disconnects: self.disconnects,
            subscribed: self.subscribed,
            reached_subscribe: self.reached_subscribe,
            last_info_at: col.last_info_at,
            first_info_at: col.first_info_at,
            remain_at: col.remain_at,
            state: col.state.clone(),
            unconfirmed: col.unconfirmed.clone(),
            temps: self.temps.clone(),
            camera_present: col.camera_present,
            report_counts: col.counts.clone(),
        };
        if candidate == *self.last {
            return;
        }
        let next = Arc::new(PrinterSnapshot {
            generation: candidate.generation.wrapping_add(1),
            ..candidate
        });
        self.shared.publish(next.clone());
        self.last = next;
    }
}

// ---- 取得 ----

/// 1 つの接続(MQTT)の読み書き。受けたバイトは `Framer` に溜めて 1 パケットずつ取り出す。
struct Wire {
    conn: Box<dyn Conn>,
    framer: Framer,
    buf: Vec<u8>,
    queue: VecDeque<Packet>,
    /// 読み取りの途中で見つけた失敗(同じ読み取りの前半の正常なパケットを先に処理してから返す)
    deferred: Option<LinkError>,
    /// `queue` のパケットを受けた時刻(読み取りが返った直後に記録する。あとの書き込みの待ちを含めない)
    received_at: Instant,
    gate: Arc<Gate>,
    /// 受信済みの処理の中(`gate` に入っている)。`queue` を処理し終えたら `release` で出る
    busy: bool,
}

impl Drop for Wire {
    fn drop(&mut self) {
        if self.busy {
            self.gate.leave();
        }
    }
}

impl Wire {
    fn new(conn: Box<dyn Conn>, gate: Arc<Gate>) -> Self {
        Self {
            conn,
            framer: Framer::new(),
            buf: vec![0u8; 16 * 1024],
            queue: VecDeque::new(),
            deferred: None,
            received_at: Instant::now(),
            gate,
            busy: false,
        }
    }

    /// 受けたパケットを全部処理して公開し終えたら、受信済みの処理から出る(`queue` が残っていれば出ない)。
    fn release(&mut self) {
        if self.busy && self.queue.is_empty() {
            self.busy = false;
            self.gate.leave();
        }
    }

    fn send(&mut self, bytes: &[u8]) -> Result<(), LinkError> {
        self.conn
            .write_all(bytes)
            .and_then(|()| self.conn.flush())
            .map_err(|e| io_error(&e))
    }

    /// 1 回読む。読み取りがタイムアウトしたら `true`。パケットがそろえば `queue` に積む。
    /// 受け取ったパケットが `queue` に残っているあいだは読まない(先に処理させる)。読み取りの失敗は、
    /// 同じ読み取りで取り出せた正常なパケットを `queue` に積んでから返す(`queue` が空のときだけすぐ返し、
    /// 空でなければ次の呼び出しで返す)。
    fn fill(&mut self) -> Result<bool, LinkError> {
        if !self.queue.is_empty() {
            return Ok(false);
        }
        if let Some(e) = self.deferred.take() {
            return Err(e);
        }
        match self.conn.read(&mut self.buf) {
            Ok(0) => Err(LinkError::Unreachable),
            Ok(n) => {
                // 受信済みの処理に入ってから、受信時刻を記録する(`printer-check` が期限を確定したあとなら断られる)
                if !self.busy {
                    if !self.gate.enter() {
                        return Err(LinkError::Internal);
                    }
                    self.busy = true;
                }
                self.received_at = Instant::now();
                let mut got = Vec::new();
                let bytes = self.buf.get(..n).unwrap_or(&[]);
                let fed = self.framer.feed(bytes, |p| got.push(p));
                self.queue.extend(got);
                if let Err(e) = fed {
                    if self.queue.is_empty() {
                        return Err(e);
                    }
                    self.deferred = Some(e);
                }
                Ok(false)
            }
            Err(e) if is_timeout(&e) || e.kind() == io::ErrorKind::Interrupted => Ok(true),
            Err(e) => Err(io_error(&e)),
        }
    }
}

/// カメラのコマンド(`startCapture` / `stopCapture`)を送る。本文は `encode_outgoing` だけが作る。
/// 本文に付く `msgid` は UUID の形(16 進と `-`)の乱数。
fn send_camera(wire: &mut Wire, ids: &TopicIds, out: &Outgoing) -> Result<(), LinkError> {
    let hex = handshake::random_string(b"0123456789abcdef", 32)?;
    let part = |a: usize, b: usize| hex.get(a..b).unwrap_or_default().to_string();
    let msgid = format!(
        "{}-{}-{}-{}-{}",
        part(0, 8),
        part(8, 12),
        part(12, 16),
        part(16, 20),
        part(20, 32)
    );
    let meta = CommandMeta {
        timestamp_ms: handshake::now_ms()?,
        msgid: &msgid,
    };
    wire.send(&encode_outgoing(out, ids, &meta)?)
}

/// 接続の読み書きの失敗。TLS の層の失敗(`InvalidData`)は `Tls`、時間切れは `Timeout`、それ以外(切断など)は
/// `Unreachable`。エラー文は使わない。
fn io_error(e: &io::Error) -> LinkError {
    if is_timeout(e) {
        LinkError::Timeout
    } else if e.kind() == io::ErrorKind::InvalidData {
        LinkError::Tls
    } else {
        LinkError::Unreachable
    }
}

/// ureq のエラーを種類に畳む(エラー文は捨てる。宛先を含みうる)。
fn http_error(e: &ureq::Error) -> LinkError {
    match e {
        ureq::Error::Timeout(_) | ureq::Error::BodyStalled => LinkError::Timeout,
        // 200 以外の応答・リダイレクト・大きすぎる本文・ヘッダの不正は、応答の形の不正として扱う
        ureq::Error::StatusCode(_)
        | ureq::Error::TooManyRedirects
        | ureq::Error::RedirectFailed
        | ureq::Error::BodyExceedsLimit(_)
        | ureq::Error::LargeResponseHeader(..)
        | ureq::Error::Protocol(_) => LinkError::BadResponse,
        ureq::Error::Io(io) if is_timeout(io) => LinkError::Timeout,
        // つながらない・名前が引けない・その他
        _ => LinkError::Unreachable,
    }
}

/// 設定の host を IPv4 に解決する(1 周期に 1 回)。IPv6 は使わない。
fn resolve_ipv4(host: &str) -> Result<Ipv4Addr, LinkError> {
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        return Ok(ip);
    }
    (host, 0u16)
        .to_socket_addrs()
        .map_err(|_| LinkError::Unreachable)?
        .find_map(|a| match a {
            SocketAddr::V4(v4) => Some(*v4.ip()),
            SocketAddr::V6(_) => None,
        })
        .ok_or(LinkError::Unreachable)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ack {
    ConnAck,
    SubAck,
}

/// worker の取得の本体。外界への口(`Wiring`)・ureq の Agent・待ちの状態を持つ。
pub struct Worker {
    host: String,
    wiring: Wiring,
    agent: ureq::Agent,
    backoff: Backoff,
    stop: Arc<AtomicBool>,
}

impl Worker {
    pub fn new(host: String, wiring: Wiring, stop: Arc<AtomicBool>) -> Self {
        let backoff = Backoff::new(wiring.timings.backoff_start, wiring.timings.backoff_max);
        Self {
            host,
            wiring,
            agent: handshake::http_agent(),
            backoff,
            stop,
        }
    }

    fn check_stop(&self) -> Result<(), LinkError> {
        if self.stop.load(Ordering::Relaxed) {
            Err(LinkError::Internal)
        } else {
            Ok(())
        }
    }

    /// 接続の 1 回分。必ず切れて(`Err` で)終わるので、切れた理由を返す。
    pub fn attempt(
        &mut self,
        col: &mut Collector,
        obs: &mut dyn FnMut(Event, &Collector),
    ) -> LinkError {
        let result = self.session(col, obs);
        // 認証情報(伏せる値の一覧)は、接続が終わったら捨てる
        col.end_session();
        self.camera_link_down();
        match result {
            Ok(never) => match never {},
            Err(e) => e,
        }
    }

    /// MQTT が切れた(どの出口でも通す。何度呼んでもよい)。カメラの映像を止め、コマンドの状態を「わからない」にする。
    fn camera_link_down(&mut self) {
        if let Some(cam) = self.wiring.camera.as_mut() {
            cam.on_link_down();
        }
    }

    fn http(&self, url: &str, post: bool) -> Result<Vec<u8>, LinkError> {
        let result = if post {
            self.agent.post(url).send_empty()
        } else {
            self.agent.get(url).call()
        };
        let mut resp = result.map_err(|e| http_error(&e))?;
        // 200 以外は失敗(リダイレクトは追わない設定なので、3xx もここか上のエラーになる)
        if resp.status().as_u16() != 200 {
            return Err(LinkError::BadResponse);
        }
        resp.body_mut()
            .with_config()
            .limit(MAX_BODY_BYTES)
            .read_to_vec()
            .map_err(|e| http_error(&e))
    }

    /// 探索 → 署名つきの制御 → 復号。
    fn handshake(
        &self,
        ip: Ipv4Addr,
    ) -> Result<(Discovery, handshake::BrokerCredentials), LinkError> {
        let ports = self.wiring.ports;
        let body = self.http(&Discovery::info_url_at(ip, ports.discovery), false)?;
        let disc = Discovery::parse_with_ports(&body, ip, ports)?;
        // 終わるときに、制御(認証情報を作らせる POST)まで進まない
        self.check_stop()?;
        let nonce = handshake::random_string(handshake::NONCE_ALPHABET, handshake::NONCE_LEN)?;
        let did = handshake::random_string(handshake::DID_ALPHABET, handshake::DID_LEN)?;
        let url = disc.signed_ctrl_url(handshake::now_ms()?, &nonce, &did)?;
        let body = self.http(&url, true)?;
        let creds = disc.decode_credentials(&body)?;
        Ok((disc, creds))
    }

    fn query(&self, wire: &mut Wire, ids: &TopicIds, kind: QueryKind) -> Result<(), LinkError> {
        let meta = CommandMeta {
            timestamp_ms: 0,
            msgid: "",
        };
        wire.send(&encode_outgoing(&Outgoing::Query(kind), ids, &meta)?)
    }

    /// CONNACK か SUBACK を待つ。確認の前の PUBLISH などは捨てる。別の種類の確認が来たら不正。
    fn await_ack(
        &self,
        wire: &mut Wire,
        want: Ack,
        wait: Duration,
        col: &Collector,
        obs: &mut dyn FnMut(Event, &Collector),
    ) -> Result<(), LinkError> {
        let deadline = Instant::now() + wait;
        loop {
            while let Some(p) = wire.queue.pop_front() {
                match (decode_incoming(&p)?, want) {
                    (Incoming::ConnAck, Ack::ConnAck) | (Incoming::SubAck, Ack::SubAck) => {
                        wire.release();
                        return Ok(());
                    }
                    (Incoming::Publish { .. } | Incoming::Ignored | Incoming::PingResp, _) => {}
                    _ => return Err(LinkError::Mqtt),
                }
            }
            wire.release();
            self.check_stop()?;
            if Instant::now() >= deadline {
                return Err(LinkError::Timeout);
            }
            if wire.fill()? {
                obs(Event::Tick, col);
            }
        }
    }

    fn session(
        &mut self,
        col: &mut Collector,
        obs: &mut dyn FnMut(Event, &Collector),
    ) -> Result<Infallible, LinkError> {
        let t = self.wiring.timings.clone();
        // 1 周期に 1 回だけ解決し、この周期の口は全部この IP につなぐ
        let ip = resolve_ipv4(&self.host)?;
        self.check_stop()?;
        let (disc, creds) = self.handshake(ip)?;
        let ids = TopicIds::new(disc.model_id(), &creds.device_id)?;
        col.begin_session(Redactor::new(handshake::known_secrets(&disc, &creds, ip)));
        // MQTT の接続に進む前にも、停止の印を確かめる
        self.check_stop()?;
        let conn = self
            .wiring
            .connector
            .connect(ip, self.wiring.ports.broker, &t)?;
        // TLS が済んだ直後にも、停止の印を確かめる(CONNECT を送る前)
        self.check_stop()?;
        let mut wire = Wire::new(conn, self.wiring.gate.clone());
        let client_id = format!("miharashi-{}", handshake::random_string(b"0123456789", 12)?);
        wire.send(&mqtt::connect(
            &client_id,
            &creds.username,
            &creds.password,
            t.keepalive_secs,
        )?)?;
        self.await_ack(&mut wire, Ack::ConnAck, t.connack_wait, col, obs)?;
        wire.send(&mqtt::subscribe(&ids.subscribe_filter())?)?;
        self.await_ack(&mut wire, Ack::SubAck, t.suback_wait, col, obs)?;
        obs(Event::Subscribed, col);
        if let Some(cam) = self.wiring.camera.as_mut() {
            cam.on_link_up();
        }
        let started = Instant::now();
        let mut last_valid_info = started;
        // SUBACK と同じ読み取りで届いていたパケット(`info` など)を、問い合わせを書く前に処理する(書き込みの
        // 待ちが、受けた時刻に入らないようにする)。受けた時刻は読み取った直後のもの
        self.handle_queue(&mut wire, &ids, col, obs, &mut last_valid_info)?;
        // つながった直後だけ peripherie(カメラの有無)も問い合わせる
        self.send_queries(
            &mut wire,
            &ids,
            &[
                QueryKind::Info,
                QueryKind::Tempature,
                QueryKind::MultiColorBox,
                QueryKind::Peripherie,
            ],
        )?;
        let mut last_ping = started;
        let mut next_poll = started + t.poll_every;
        loop {
            if self.stop.load(Ordering::Relaxed) {
                // 終わるときは DISCONNECT を送る(失敗しても構わない)
                let _ = wire.send(&mqtt::disconnect());
                return Err(LinkError::Internal);
            }
            // 受け取ったパケットは、読み取りの失敗(切断・フレームの不正)より先に処理する
            let read = wire.fill();
            self.handle_queue(&mut wire, &ids, col, obs, &mut last_valid_info)?;
            read?;
            let now = Instant::now();
            if now.saturating_duration_since(last_valid_info) >= t.info_dead {
                return Err(LinkError::Timeout);
            }
            if now >= next_poll {
                self.send_queries(
                    &mut wire,
                    &ids,
                    &[
                        QueryKind::Info,
                        QueryKind::Tempature,
                        QueryKind::MultiColorBox,
                    ],
                )?;
                next_poll = now + t.poll_every;
            }
            if now.saturating_duration_since(last_ping) >= t.ping_every {
                wire.send(&mqtt::pingreq())?;
                last_ping = now;
            }
            // カメラ: 状態機械が決めたコマンド(開始・停止)だけを送る。`None` ならコマンドもスレッドも無い
            if let Some(cam) = self.wiring.camera.as_mut()
                && let Some(out) = cam.poll(now, ip, col.camera_present)
            {
                if let Err(e) = send_camera(&mut wire, &ids, &out) {
                    // 書き込みに失敗したコマンドは、届いたか分からない(Stop も「わからない」に戻して送り直す)
                    cam.on_command_failed();
                    return Err(e);
                }
            }
            obs(Event::Tick, col);
        }
    }

    fn send_queries(
        &self,
        wire: &mut Wire,
        ids: &TopicIds,
        kinds: &[QueryKind],
    ) -> Result<(), LinkError> {
        for &kind in kinds {
            self.query(wire, ids, kind)?;
        }
        Ok(())
    }

    /// 受け取って溜まっているパケットを全部処理する。
    fn handle_queue(
        &mut self,
        wire: &mut Wire,
        ids: &TopicIds,
        col: &mut Collector,
        obs: &mut dyn FnMut(Event, &Collector),
        last_valid_info: &mut Instant,
    ) -> Result<(), LinkError> {
        // 溜まっているパケットは、すべて同じ読み取りで受けたもの(`fill` は `queue` が空のときだけ読む)
        let now = wire.received_at;
        while let Some(p) = wire.queue.pop_front() {
            match decode_incoming(&p)? {
                Incoming::Publish { topic, payload } => {
                    // 購読の下ではないトピックは捨てる
                    if ids.is_under_subscription(&topic) {
                        #[cfg(test)]
                        wire.gate.test_delay();
                        let r = col.apply(&payload, now, SystemTime::now());
                        if r.valid_info {
                            *last_valid_info = now;
                            // 5 秒に戻すのは、有効な info を受けたときだけ
                            self.backoff.reset();
                        }
                        if r.changed {
                            obs(
                                Event::Changed {
                                    valid_info: r.valid_info,
                                },
                                col,
                            );
                        }
                    }
                }
                // ack と PINGRESP は、生きているとはみなさない(info の期限を延ばさない)
                Incoming::PingResp | Incoming::Ignored => {}
                Incoming::ConnAck | Incoming::SubAck => return Err(LinkError::Mqtt),
            }
        }
        // 受けたものは全部合成して公開した(書き込みはこのあと)。遅れてよいログは、受信済みの処理から出たあとに
        wire.release();
        obs(Event::Released, col);
        Ok(())
    }

    /// `attempt` を `catch_unwind` で包む。panic したら `Internal` を返し、状態を最後に公開した値へ戻す。
    /// `printer-check` が期限を確定したあとの受信を断って終えたときは、接続の失敗ではなく `Ended::Sealed`。
    pub fn attempt_guarded(&mut self, col: &mut Collector, publisher: &mut Publisher) -> Ended {
        publisher.reached_subscribe = false;
        let result = catch_unwind(AssertUnwindSafe(|| {
            self.attempt(col, &mut |ev, c| publisher.on_event(ev, c))
        }));
        // panic で `attempt` の後始末を通らなかった場合も、カメラは止める
        self.camera_link_down();
        match result {
            Ok(LinkError::Internal) if self.wiring.gate.refused() => Ended::Sealed,
            Ok(reason) => Ended::Failed(reason),
            Err(_) => {
                col.restore_from(&publisher.last);
                Ended::Failed(LinkError::Internal)
            }
        }
    }
}

/// 接続の 1 回の終わり方。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// 接続が失敗して(切れて)終わった。理由を公開する
    Failed(LinkError),
    /// `printer-check` が期限を確定したあとの受信を断って終わった。接続の失敗ではないので、理由を公開せず、
    /// 「切れた」のログも出さない(確定のあとに公開した値は、確定のときのスナップショットに入れない)
    Sealed,
}

/// worker の本体のループ。`stop` が立つまで、つなぐ → 切れる → 待つ、を繰り返す。
pub fn run(host: String, stale_secs: u64, wiring: Wiring, shared: Shared, stop: Arc<AtomicBool>) {
    let mut publisher = Publisher::new(
        shared,
        wiring.log.clone(),
        stale_secs,
        wiring.timings.temp_every,
    );
    let mut col = Collector::new(Arc::new(AtomicU64::new(0)));
    let mut worker = Worker::new(host, wiring, stop.clone());
    while !stop.load(Ordering::Relaxed) {
        let Ended::Failed(reason) = worker.attempt_guarded(&mut col, &mut publisher) else {
            // 封印は `printer-check` だけが使う。常駐の worker には来ないが、来たら止める
            break;
        };
        if stop.load(Ordering::Relaxed) {
            break;
        }
        col.mark_unconfirmed();
        publisher.set_offline(reason, &col);
        let wait = worker.backoff.take();
        (worker.wiring.sleep)(wait);
    }
}

/// 接続を 1 回だけ試す(`printer-check` 用。待ちも再試行もしない)。切れた理由を `publisher` に出して終わる。
pub fn run_once(
    host: String,
    stale_secs: u64,
    wiring: Wiring,
    shared: Shared,
    stop: Arc<AtomicBool>,
) {
    let mut publisher = Publisher::new(
        shared,
        wiring.log.clone(),
        stale_secs,
        wiring.timings.temp_every,
    );
    let mut col = Collector::new(Arc::new(AtomicU64::new(0)));
    let mut worker = Worker::new(host, wiring, stop);
    // 封印による終わりは、切れた理由を公開しない(期限の確定のあとに公開すると、確定のスナップショットの理由が変わる)
    if let Ended::Failed(reason) = worker.attempt_guarded(&mut col, &mut publisher) {
        col.mark_unconfirmed();
        publisher.set_offline(reason, &col);
    }
}

/// worker のスレッドを起動する(名前は `printer`。panic の hook がこの名前を見る)。
pub fn spawn(
    cfg: &ConfigPrinter,
    wiring: Wiring,
    shared: Shared,
    stop: Arc<AtomicBool>,
) -> io::Result<std::thread::JoinHandle<()>> {
    let host = cfg.host.clone();
    let stale_secs = cfg.stale_secs;
    std::thread::Builder::new()
        .name("printer".into())
        .spawn(move || run(host, stale_secs, wiring, shared, stop))
}

// ---- panic の hook ----

/// panic の 1 行(スレッド名と場所だけ。メッセージ(`payload`)は受け取らない)。
pub fn panic_line(thread: &str, location: Option<&std::panic::Location<'_>>) -> String {
    match location {
        Some(l) => format!("printer: panic({thread}) {}:{}", l.file(), l.line()),
        None => format!("printer: panic({thread})"),
    }
}

#[cfg(test)]
pub(crate) static HOOK_LINES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn emit_panic_line(line: &str) {
    eprintln!("{line}");
    #[cfg(test)]
    if let Ok(mut v) = HOOK_LINES.lock() {
        v.push(line.to_string());
    }
}

/// 名前が `printer` で始まるスレッドの panic は、場所だけを出してメッセージを捨てる hook を入れる(元の hook を
/// 包み、ほかのスレッドは今のまま)。入れるのは 1 回だけ。
pub fn install_panic_hook() {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let thread = std::thread::current();
            match thread.name() {
                // 実際のスレッド名は `printer`・`printer-check`・`printer-model`・`printer-camera`。
                // (試験のスレッドの名前は `printer::…` なので、`printer-` で区切って、試験の失敗の文を捨てない)
                Some(name) if name == "printer" || name.starts_with("printer-") => {
                    emit_panic_line(&panic_line(name, info.location()));
                }
                _ => previous(info),
            }
        }));
    });
}

#[cfg(test)]
#[path = "worker_tests.rs"]
mod tests;
