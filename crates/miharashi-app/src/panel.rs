//! 手元の操作パネル(Echo Show 5 など)向けの HTTP API(docs/panel/DESIGN.md §5.2)。
//!
//! パネルはキーボードと同じ `KeyPress` を送るだけで、画面の論理はキオスク側にある。
//! サーバーは別スレッド 1 本(写真の `Feed` と同じ形)。キーは mpsc で実行ループへ渡し、
//! 実行ループは画面が変わったときに `publish` で状態を置く。SSE の接続はそれぞれ別スレッドで待つ。
//!
//! キーは `prev` / `next` / `select` / `up` / `down` / `menu`(テンキーの 4 / 6 / 5 / 8 / 2 / 0)。
//! `POST /api/v1/screen` で画面を直接選べる(P3、#5 の S2)。
//! `POST /api/v1/rotation` で自動巡回を止めたままにする・再開する(#57)。`/status` の
//! `rotation.control` はこれを受け付けるか(巡回が有効なら常に true)。
//!
//! `/status` と SSE には、だいだいの通知の `daidai` ブロックを足せる(`[daidai]` が有効なときだけ。Issue #101)。
//! 元は取得のスレッドが持つ通知の帳簿(`notices.rs`)で、変わったときは実行ループの `publish` を通さずに
//! SSE へ知らせる。`POST /api/v1/daidai/ack` で既読にする(レート制限は他の操作とは別)。
//!
//! モニターの消灯・点灯(`POST /api/v1/display`)は、HA の手動オーバーライド(input_select)を書き換える。
//! キオスクの中だけで切り替えると HA の画面と食い違うので、実際の切り替えは `DisplayControl` に任せる。
use crate::config;
use crate::llm::LlmBoard;
use crate::notices::NoticeBoard;
use crate::screen::{KeyPress, PanelRotation, PanelView};
pub use admin::AdminContext;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryIter, channel};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tiny_http::{Header, Method, Request, Response, Server};

mod admin;
mod feeds;
mod rotation;

/// `/api/v1/status` の形を変えたら上げる。パネルはこれを見て古い形を読み分ける。
const SCHEMA_VERSION: u32 = 1;
/// 同時に開いておける SSE の数。パネルは 1 台の想定なので少なくてよい。
const MAX_SSE: usize = 4;
const KEEPALIVE: Duration = Duration::from_secs(15);
const MAX_BODY: u64 = 1024;
/// 最後の要求からこの時間はパネルが「つながっている」とみなす(パネルは 5 秒ごとに /status を読む)。
const CONNECTED_FOR: Duration = Duration::from_secs(30);

/// `listen` が、待ち受けるインターフェースを 1 つに決めた IP:ポートか。
pub fn check_listen(listen: &str) -> Result<SocketAddr, String> {
    let addr: SocketAddr = listen
        .parse()
        .map_err(|_| format!("IP:ポートで書く(例: 192.168.0.132:8790): {listen:?}"))?;
    if addr.ip().is_unspecified() {
        return Err("0.0.0.0 / :: は不可。LAN のインターフェースの IP を指定する".into());
    }
    Ok(addr)
}

/// パネルが送るキーの名前を `KeyPress` にする。Err は 400 の本文。
fn parse_key(name: &str) -> Result<KeyPress, String> {
    match name {
        "prev" => Ok(KeyPress::Prev),
        "next" => Ok(KeyPress::Next),
        "select" => Ok(KeyPress::Select),
        "up" => Ok(KeyPress::Up),
        "down" => Ok(KeyPress::Down),
        "menu" => Ok(KeyPress::Menu),
        _ => Err(format!(
            "未知のキー {name:?}。使えるのは prev / next / select / up / down / menu"
        )),
    }
}

/// 経路ごとに決まった、要るトークン。完全一致の表で決め、「どちらかのトークンなら通す」はしない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Auth {
    Open,
    Panel,
    Admin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    Healthz,
    Status,
    Events,
    Input,
    Screen,
    Display,
    Rotation,
    DaidaiAck,
    AdminOverview,
    AdminRestart,
    AdminConfig,
    AdminHaSensors,
    /// `/admin`、`/admin/app.js`、`/admin/app.css`(静的ファイル。T5)
    AdminPage,
    /// 管理の名前空間にあるが、表に無い経路
    AdminOther,
    Unknown,
}

impl Route {
    /// 経路(パスの完全一致)から、要るトークンを決める。表に無い経路はパネルのトークンが要る(既存の動き)。
    fn of(path: &str) -> (Route, Auth) {
        match path {
            "/api/v1/healthz" => (Route::Healthz, Auth::Open),
            "/api/v1/status" => (Route::Status, Auth::Panel),
            "/api/v1/events" => (Route::Events, Auth::Panel),
            "/api/v1/input" => (Route::Input, Auth::Panel),
            "/api/v1/screen" => (Route::Screen, Auth::Panel),
            "/api/v1/display" => (Route::Display, Auth::Panel),
            "/api/v1/rotation" => (Route::Rotation, Auth::Panel),
            "/api/v1/daidai/ack" => (Route::DaidaiAck, Auth::Panel),
            "/api/v1/admin/overview" => (Route::AdminOverview, Auth::Admin),
            "/api/v1/admin/restart" => (Route::AdminRestart, Auth::Admin),
            "/api/v1/admin/config" => (Route::AdminConfig, Auth::Admin),
            "/api/v1/admin/ha/sensors" => (Route::AdminHaSensors, Auth::Admin),
            "/admin" | "/admin/app.js" | "/admin/app.css" => (Route::AdminPage, Auth::Open),
            p if p == "/api/v1/admin"
                || p.starts_with("/api/v1/admin/")
                || p.starts_with("/admin/") =>
            {
                (Route::AdminOther, Auth::Admin)
            }
            _ => (Route::Unknown, Auth::Panel),
        }
    }

    fn is_admin(self) -> bool {
        matches!(
            self,
            Route::AdminOverview
                | Route::AdminRestart
                | Route::AdminConfig
                | Route::AdminHaSensors
                | Route::AdminPage
                | Route::AdminOther
        )
    }

    /// この経路が受け付けるメソッド。`Unknown` は 404、`AdminOther` は 404 なのでどれでもよい。
    fn allows(self, method: &Method) -> bool {
        match self {
            Route::Healthz | Route::Unknown | Route::AdminOther => true,
            Route::Status
            | Route::Events
            | Route::AdminOverview
            | Route::AdminHaSensors
            | Route::AdminPage => *method == Method::Get,
            Route::Input
            | Route::Screen
            | Route::Display
            | Route::Rotation
            | Route::DaidaiAck
            | Route::AdminRestart => *method == Method::Post,
            Route::AdminConfig => *method == Method::Put,
        }
    }
}

/// パネルから実行ループへ渡す操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelInput {
    Key(KeyPress),
    /// 画面の id(登録されているものだけ)
    Screen(&'static str),
    /// 自動巡回を再開する(true)・止めたままにする(false)
    Rotation(bool),
    /// 管理ページからのキオスクの再起動
    Restart,
}

/// 管理ページに見せる取得 1 つの状態(docs/admin-web/design.md の `feeds`)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedState {
    NotRunning,
    Connecting,
    Ok,
    Failing,
    AuthRequired,
    Forbidden,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct FeedReport {
    pub id: String,
    pub label: String,
    pub state: FeedState,
    /// 最後に成功した時刻(RFC3339)
    pub last_ok: Option<String>,
    pub error: Option<String>,
    /// T3 の接続だけ: 最後に取得に成功したときに worker が使った token_file の世代(秘密を含まない)。
    /// 配送役が、新しく配置した世代で稼働中の worker が取得できたことを確かめるのに使う。他の取得元では出ない。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_revision: Option<String>,
}

/// トークンファイルの状態(管理ページの `tokens[].state`)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenState {
    Ok,
    Missing,
    Unreadable,
    WrongOwner,
    LoosePermissions,
    /// T3 の token ファイルがシンボリックリンク(リンクは追跡しない)
    Symlink,
    /// T3 の token ファイルが通常のファイルではない(FIFO・デバイスなど)
    NotRegular,
    /// T3 の token ファイルの形式が不正(空・複数行・空白や非 ASCII を含む・大きすぎる)
    BadFormat,
}

/// 取得スレッドの状態への参照。`Err` = その取得が動いていない(理由。`feeds[].error` に出る)。
pub type Source<T> = Result<T, String>;

/// 取得スレッドの状態を読むための参照の束(読むだけ)。`KioskApp` 相当(`ScreenManager`)が組み立てる。
#[derive(Clone)]
pub struct AdminSources {
    pub geoframe: Source<crate::photos::LinkShared>,
    pub home_assistant: Source<crate::env::Shared>,
    pub weather: Source<crate::weather::Shared>,
    /// 警報。room 画面とは無関係(`[alerts] disaster` と HA の url で決まる)
    pub disaster: Source<crate::disaster::HomeShared>,
    pub aircraft: Source<crate::aircraft::HealthShared>,
    /// 接続(`primary` と `extra_servers`)ごとの取得状態。
    pub agents: Source<Vec<crate::agents::Connection>>,
}

impl Default for AdminSources {
    fn default() -> Self {
        fn none<T>() -> Source<T> {
            Err("取得元が登録されていない".to_string())
        }
        Self {
            geoframe: none(),
            home_assistant: none(),
            weather: none(),
            disaster: none(),
            aircraft: none(),
            agents: none(),
        }
    }
}

/// モニターの手動オーバーライド(auto / force_on / force_off)を切り替える先。実体は `ScreenPower`。
pub trait DisplayControl: Send + Sync {
    fn set_mode(&self, mode: &str) -> Result<(), String>;
}

/// `/api/v1/status` の `display`。実行ループが知っている、モニターの今の状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DisplayStatus {
    /// 点いているか(DPMS)
    pub on: bool,
    /// 手動オーバーライドの実効値。HA の mode エンティティが未設定なら None
    pub mode: Option<&'static str>,
}

/// 長さに依らない比較(トークンを 1 文字ずつ当てられないように)。
fn same_secret(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// トークンのファイルを読む。誰でも読めるファイルは使わない(ha-token と同じ root:hermes 0640 か 0600)。
fn read_token(path: &str) -> Result<String, String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)
            .map_err(|e| format!("{path}: {e}"))?
            .permissions()
            .mode();
        if mode & 0o007 != 0 {
            return Err(format!(
                "{path}: 権限が {:o}。0640(root:hermes)か 0600 にする",
                mode & 0o777
            ));
        }
    }
    let token = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let token = token.trim().to_string();
    if token.len() < 16 {
        return Err(format!("{path}: トークンが短い(16 文字以上)"));
    }
    Ok(token)
}

/// 1 秒間の窓で数えるレート制限。
struct RateLimit {
    max: usize,
    hits: VecDeque<Instant>,
}

impl RateLimit {
    fn new(max_per_sec: u32) -> Self {
        Self {
            max: max_per_sec as usize,
            hits: VecDeque::new(),
        }
    }

    fn allow(&mut self, now: Instant) -> bool {
        while self
            .hits
            .front()
            .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(1))
        {
            self.hits.pop_front();
        }
        if self.hits.len() >= self.max {
            return false;
        }
        self.hits.push_back(now);
        true
    }
}

struct State {
    view: Option<PanelView>,
    display: DisplayStatus,
    /// `view` が変わるたびに 1 増える。SSE はこれで変化を知る
    generation: u64,
}

/// サーバーのスレッド群と実行ループで共有するもの。
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    host: String,
    started: Instant,
    sse: AtomicUsize,
    last_request: Mutex<Option<Instant>>,
    /// モニターを切り替えられるか(HA の mode エンティティが設定してあるか)
    display_control: bool,
    /// だいだいの通知の帳簿(`[daidai]` が無効なら None。`daidai` ブロックも ack も無い)
    notices: Option<Arc<NoticeBoard>>,
    /// ローカル LLM の置き場(`[llm]` が無効なら入らず、`llm` ブロックも無い)
    llm: OnceLock<Arc<LlmBoard>>,
    /// `POST /api/v1/daidai/ack` のレート制限。input / screen / display / rotation とは別の枠
    ack_rate: Mutex<RateLimit>,
}

impl Shared {
    /// 実行ループを通さずに、今すぐ SSE へ送らせる(通知の帳簿の変化)。
    fn wake(&self) {
        let mut st = self.state.lock().unwrap();
        st.generation += 1;
        self.changed.notify_all();
    }

    fn status_json(&self, view: &PanelView, display: DisplayStatus) -> Value {
        let screen = view.screens.get(view.current).map(|s| {
            json!({
                "id": s.id,
                "title": s.title,
                "index": view.current,
                "count": view.screens.len(),
                "page": view.page,
            })
        });
        let mut status = json!({
            "schema_version": SCHEMA_VERSION,
            "host": self.host,
            "screen": screen,
            "screens": view.screens.iter().map(|s| json!({"id": s.id, "title": s.title})).collect::<Vec<_>>(),
            "photo": view.photo.map(|(position, total)| json!({"position": position, "total": total})),
            "feed": if view.feed_online { "online" } else { "retrying" },
            "rotation": view.rotation.map(|r| rotation_json(r, Instant::now())),
            "menu": view.menu.and_then(|i| view.screens.get(i).map(|s| json!({"index": i, "id": s.id}))),
            "keys": {
                "prev": view.keys.prev,
                "next": view.keys.next,
                "select": view.keys.select,
                "up": view.keys.up,
                "down": view.keys.down,
                "menu": view.keys.menu,
            },
            "display": {
                "on": display.on,
                "mode": display.mode,
                "control": self.display_control && display.mode.is_some(),
            },
            "uptime_s": self.started.elapsed().as_secs(),
            "generated_at": chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
        });
        // 通知の帳簿のロックは state のロックの内側でだけ取る(帳簿を持ったまま state は取らない)
        if let Some(block) = self
            .notices
            .as_ref()
            .and_then(|b| b.block(chrono::Utc::now().timestamp()))
        {
            status["daidai"] = block;
        }
        if let Some(board) = self.llm.get() {
            status["llm"] = board.panel_block(Instant::now());
        }
        status
    }

    /// 今の状態の JSON と世代。まだ一度も置かれていなければ None。
    fn snapshot(&self) -> (Option<Value>, u64) {
        let st = self.state.lock().unwrap();
        (
            st.view.as_ref().map(|v| self.status_json(v, st.display)),
            st.generation,
        )
    }
}

/// `/status` の `rotation`。戻るまでの残り秒数は切り上げ(過ぎていて、まだ戻していなければ 0)。
/// `control` は `POST /api/v1/rotation` を受け付けるか。巡回が有効なら(= ここに来るなら)常に true。
/// これが無い古いキオスクでは、パネルは止める・再開するボタンを灰色にする。
fn rotation_json(r: PanelRotation, now: Instant) -> Value {
    match r {
        PanelRotation::On => json!({ "state": "on", "resume_in_s": null, "control": true }),
        PanelRotation::Off => json!({ "state": "off", "resume_in_s": null, "control": true }),
        PanelRotation::Paused { until } => {
            let left = until.saturating_duration_since(now);
            let secs = left.as_secs() + u64::from(left.subsec_nanos() > 0);
            json!({ "state": "paused", "resume_in_s": secs, "control": true })
        }
    }
}

/// 実行ループ側の持ち手。
pub struct Panel {
    keys: Receiver<PanelInput>,
    shared: Arc<Shared>,
    addr: SocketAddr,
    /// 管理ページを無効にした理由(`[admin]` が無効なら None)
    #[cfg_attr(not(test), allow(dead_code))] // 理由は prepare が stderr に出す。テストが読む
    admin_disabled: Option<String>,
    #[cfg(test)]
    reaper: Reaper,
}

impl Panel {
    /// 設定どおりに待ち受けを始める。失敗したら Err(キオスクはパネルなしで動き続ける)。
    /// `display` はモニターの切り替え先(HA 連携が無ければ None。`/api/v1/display` は 409)。
    /// `admin` は管理ページの材料(`[admin]` が有効で、管理トークンが規則を満たすときだけ管理ページが動く)。
    /// `notices` はだいだいの通知の帳簿(`[daidai]` が無効なら None)。
    pub fn start(
        cfg: &config::Panel,
        display: Option<Arc<dyn DisplayControl>>,
        admin: Option<AdminContext>,
        notices: Option<Arc<NoticeBoard>>,
    ) -> Result<Self, String> {
        let addr = check_listen(&cfg.listen)?;
        let token = read_token(&cfg.token_file)?;
        let server = Server::http(addr).map_err(|e| format!("{addr} で待ち受けられない: {e}"))?;
        Ok(Self::spawn(
            server,
            token,
            cfg.max_rate_per_sec,
            display,
            admin,
            notices,
        ))
    }

    fn spawn(
        server: Server,
        token: String,
        max_rate_per_sec: u32,
        display: Option<Arc<dyn DisplayControl>>,
        admin: Option<AdminContext>,
        notices: Option<Arc<NoticeBoard>>,
    ) -> Self {
        let addr = server.server_addr().to_ip().expect("TCP で待ち受けている");
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                view: None,
                display: DisplayStatus::default(),
                generation: 0,
            }),
            changed: Condvar::new(),
            host: hostname(),
            started: Instant::now(),
            sse: AtomicUsize::new(0),
            last_request: Mutex::new(None),
            display_control: display.is_some(),
            notices: notices.clone(),
            llm: OnceLock::new(),
            ack_rate: Mutex::new(RateLimit::new(max_rate_per_sec)),
        });
        if let Some(n) = &notices {
            // 帳簿は Panel の作り直しをまたいで生きる。弱い参照にして、古い Panel を引き止めない
            let weak = Arc::downgrade(&shared);
            n.set_waker(Arc::new(move || {
                if let Some(s) = weak.upgrade() {
                    s.wake();
                }
            }));
        }
        let (tx, keys) = channel();
        let reaper = Reaper::default();
        let (admin, admin_disabled) = admin::prepare(admin, &token, &shared, &tx, addr, &reaper);
        #[cfg(test)]
        let test_reaper = reaper.clone();
        let s = shared.clone();
        std::thread::Builder::new()
            .name("panel".into())
            .spawn(move || {
                let rate = RateLimit::new(max_rate_per_sec);
                serve(server, token, rate, tx, display, s, admin, reaper)
            })
            .expect("panel スレッドを起動できる");
        Self {
            keys,
            shared,
            addr,
            admin_disabled,
            #[cfg(test)]
            reaper: test_reaper,
        }
    }

    /// `llm` ブロックを足す。ブロックが変わったら(取得のスレッドが知らせる)SSE へ送る。
    pub fn attach_llm(&self, board: Arc<LlmBoard>) {
        let weak = Arc::downgrade(&self.shared);
        board.set_waker(Arc::new(move || {
            if let Some(s) = weak.upgrade() {
                s.wake();
            }
        }));
        let _ = self.shared.llm.set(board);
    }

    #[cfg(test)]
    fn reapers(&self) -> usize {
        self.reaper.active()
    }

    #[cfg(test)]
    fn admin_disabled(&self) -> Option<&str> {
        self.admin_disabled.as_deref()
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// 届いている操作。
    pub fn inputs(&self) -> TryIter<'_, PanelInput> {
        self.keys.try_iter()
    }

    /// 画面とモニターの状態を置く。前と同じなら何もしない(SSE には変わったときだけ送る)。
    pub fn publish(&self, view: Option<PanelView>, display: DisplayStatus) {
        let mut st = self.shared.state.lock().unwrap();
        if st.view != view || st.display != display {
            st.view = view;
            st.display = display;
            st.generation += 1;
            self.shared.changed.notify_all();
        }
    }

    /// 状態ログの `panel=`。SSE を開いているか、直近に要求があれば connected。
    pub fn stat(&self) -> &'static str {
        let recent = self
            .shared
            .last_request
            .lock()
            .unwrap()
            .is_some_and(|t| t.elapsed() < CONNECTED_FOR);
        if recent || self.shared.sse.load(Ordering::Relaxed) > 0 {
            "connected"
        } else {
            "idle"
        }
    }
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "-".into())
}

fn peer(req: &Request) -> String {
    req.remote_addr().map_or("-".into(), |a| a.ip().to_string())
}

fn json_response(code: u16, body: &Value) -> Response<std::io::Cursor<Vec<u8>>> {
    Response::from_data(body.to_string().into_bytes())
        .with_status_code(code)
        .with_header(Header::from_bytes("Content-Type", "application/json").unwrap())
        .with_header(Header::from_bytes("Cache-Control", "no-store").unwrap())
        .with_header(Header::from_bytes("X-Content-Type-Options", "nosniff").unwrap())
}

fn error(code: u16, msg: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    json_response(code, &json!({ "error": msg }))
}

/// tiny_http が、本文をこの長さまでなら要求を渡す前に接続のスレッドで読み切る閾値(tiny_http 0.12 の
/// request.rs の `content_length <= 1024 && !expects_continue`)。パネルの `MAX_BODY` とは別の話。
const PREFETCH_MAX: u64 = 1024;
/// 本文を、tiny_http が要求を渡す前に読み切っているか。読み切っていれば、読んでも手放しても待たない。
/// 本文が空(`Content-Length` が無いか 0 で、`Transfer-Encoding` も無い)なら、tiny_http は `Expect` が
/// あっても空の reader を作ってすぐ次の要求を解析するので、読み切っている扱いにする。そうでない要求
/// (1 KiB を超える本文、本文があって `Expect` つき、`Transfer-Encoding`(chunked)、`Connection: upgrade`)は
/// 本文を読み残したまま届く。読むと相手が送るまで止まり、手放すと(`EqualReader` の `Drop` が)残りを
/// 読み捨てようとして相手が送るか切るまで止まる。
fn body_prefetched(req: &Request) -> bool {
    // tiny_http は `Connection` を最初の 1 つだけ見て upgrade を判定する(request.rs)。重複していても
    // 同じ規則で見ないと、読み切った要求まで未読と誤判定する。
    let upgrade = req
        .headers()
        .iter()
        .find(|h| h.field.equiv("Connection"))
        .is_some_and(|h| h.value.as_str().to_ascii_lowercase().contains("upgrade"));
    if upgrade || has_header(req, "Transfer-Encoding") {
        return false;
    }
    match req.body_length() {
        None | Some(0) => true,
        Some(n) => n as u64 <= PREFETCH_MAX && !has_header(req, "Expect"),
    }
}

fn has_header(req: &Request, name: &'static str) -> bool {
    req.headers().iter().any(|h| h.field.equiv(name))
}

/// 動いている後始末スレッドの数を数える。スレッドが終わる(または起動に失敗して閉じが捨てられる)
/// ときに減る。
struct ReapCount(Arc<AtomicUsize>);

impl Drop for ReapCount {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// 応答と手放し。本文を読み残した要求は、要求ごとに作る短命のスレッドで応答して手放す。
///
/// 読み残した要求を手放すと、tiny_http の `EqualReader` の `Drop` が残りを読み捨てようとして、相手が
/// 送るか切るまで戻らない(取り出したストリームを drop しても同じで、tiny_http を変えずに接続を
/// 強制的に閉じる手は無い)。パネルのスレッドや管理ワーカーが待たないよう、その待ちは要求ごとの
/// スレッドに持たせる。スレッドは相手が送るか切ると終わり、fd も接続のスレッドも相手の切断と同時に
/// 回収される。
///
/// 同時数の上限は置かない。上限を置いて溢れた要求を捨てる(`mem::forget` など)と、止まった接続が
/// 溜まったときに fd と接続のスレッドが恒久的に残る。tiny_http は接続ごとにスレッドを持つので、
/// ここで増えるスレッドも接続の数に収まる(接続数に上限が無いのは既存のパネルと同じで、LAN 限定で
/// 受け入れる)。
#[derive(Clone, Default)]
struct Reaper {
    active: Arc<AtomicUsize>,
}

impl Reaper {
    /// 応答して要求を手放す。本文を読み切っている要求は、その場で応答する(待たない)。
    fn reply(&self, req: Request, resp: Response<std::io::Cursor<Vec<u8>>>) {
        if body_prefetched(&req) {
            let _ = req.respond(resp);
            return;
        }
        let who = peer(&req);
        self.active.fetch_add(1, Ordering::AcqRel);
        let count = ReapCount(self.active.clone());
        let spawned = std::thread::Builder::new()
            .name("panel-reap".into())
            .spawn(move || {
                let _count = count;
                // 応答は先に書かれる。そのあと手放すときに、読み残しの本文が来るか接続が切れるまで待つ
                let _ = req.respond(resp);
            });
        if let Err(e) = spawned {
            // スレッドを起こせない(資源が尽きている)。起動に失敗した閉じに入っていた要求は、応答を
            // 書けないまま、ここ(spawn の中)で同期に手放される。待ちを逃れる手は無いので、この
            // ときだけ許す
            eprintln!("panel: 後始末のスレッドを起こせない。{who} の要求を応答せずに手放す: {e}");
        }
    }

    /// 動いている後始末スレッドの数(テスト用)。
    #[cfg(test)]
    fn active(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }
}

fn authorized(req: &Request, token: &str) -> bool {
    req.headers()
        .iter()
        .find(|h| h.field.equiv("Authorization"))
        .and_then(|h| h.value.as_str().strip_prefix("Bearer "))
        .is_some_and(|t| same_secret(t.trim().as_bytes(), token.as_bytes()))
}

fn serve(
    server: Server,
    token: String,
    mut rate: RateLimit,
    keys: Sender<PanelInput>,
    display: Option<Arc<dyn DisplayControl>>,
    shared: Arc<Shared>,
    admin: Option<admin::Admin>,
    reaper: Reaper,
) {
    for mut req in server.incoming_requests() {
        let path = req.url().split('?').next().unwrap_or("").to_string();
        let method = req.method().clone();
        // CORS の事前確認には応えない(Access-Control-Allow-* はどの応答にも付けない)
        if method == Method::Options {
            reaper.reply(req, error(405, "メソッドが違う"));
            continue;
        }
        let (route, auth) = Route::of(&path);
        if route == Route::Healthz {
            reaper.reply(req, json_response(200, &json!({ "ok": true })));
            continue;
        }
        // 管理ページが無効なら、管理の経路は認証より前に 404
        if route.is_admin() && admin.is_none() {
            reaper.reply(req, error(404, "ない"));
            continue;
        }
        let ok = match auth {
            Auth::Open => true,
            Auth::Panel => authorized(&req, &token),
            Auth::Admin => admin.as_ref().is_some_and(|a| authorized(&req, a.token())),
        };
        if !ok {
            eprintln!("panel: {} {method} {path} -> 401", peer(&req));
            reaper.reply(req, error(401, "Authorization: Bearer <token> が必要"));
            continue;
        }
        if auth == Auth::Panel {
            *shared.last_request.lock().unwrap() = Some(Instant::now());
        }
        if !route.allows(&method) {
            reaper.reply(req, error(405, "メソッドが違う"));
            continue;
        }
        if let (true, Some(a)) = (route.is_admin(), &admin) {
            // 本文の読み取り・処理・応答は管理ワーカーに任せる(パネルのキー操作を待たせない)
            if let Err(req) = a.submit(req, route) {
                reaper.reply(
                    *req,
                    json_response(429, &json!({"error": "管理の処理中", "retry_after_s": 1})),
                );
            }
            continue;
        }
        let resp = match route {
            Route::Status => match shared.snapshot().0 {
                Some(v) => json_response(200, &v),
                None => error(503, "起動中"),
            },
            Route::Events => {
                if shared.sse.load(Ordering::Relaxed) >= MAX_SSE {
                    error(503, "SSE の接続が多すぎる")
                } else {
                    shared.sse.fetch_add(1, Ordering::Relaxed);
                    let s = shared.clone();
                    let who = peer(&req);
                    eprintln!("panel: {who} events 接続");
                    std::thread::spawn(move || {
                        events(req, &s);
                        s.sse.fetch_sub(1, Ordering::Relaxed);
                        eprintln!("panel: {who} events 切断");
                    });
                    continue;
                }
            }
            Route::Input => {
                if !rate.allow(Instant::now()) {
                    error(429, "操作が速すぎる")
                } else {
                    let (name, result) = input(&mut req, &keys);
                    let code = result.as_ref().map_or_else(|(c, _)| *c, |_| 204);
                    eprintln!("panel: {} input {name:?} -> {code}", peer(&req));
                    match result {
                        Ok(()) => Response::from_data(Vec::new()).with_status_code(204),
                        Err((code, msg)) => error(code, &msg),
                    }
                }
            }
            Route::Screen => {
                if !rate.allow(Instant::now()) {
                    error(429, "操作が速すぎる")
                } else {
                    let (id, result) = select_screen(&mut req, &keys, &shared);
                    let code = result.as_ref().map_or_else(|(c, _)| *c, |_| 204);
                    eprintln!("panel: {} screen {id:?} -> {code}", peer(&req));
                    match result {
                        Ok(()) => Response::from_data(Vec::new()).with_status_code(204),
                        Err((code, msg)) => error(code, &msg),
                    }
                }
            }
            Route::Display => {
                if !rate.allow(Instant::now()) {
                    error(429, "操作が速すぎる")
                } else {
                    let (mode, result) = set_display(&mut req, display.as_deref());
                    let code = result.as_ref().map_or_else(|(c, _)| *c, |_| 204);
                    eprintln!("panel: {} display {mode:?} -> {code}", peer(&req));
                    match result {
                        Ok(()) => Response::from_data(Vec::new()).with_status_code(204),
                        Err((code, msg)) => error(code, &msg),
                    }
                }
            }
            Route::DaidaiAck => match &shared.notices {
                None => error(404, "だいだいの通知は無効"),
                Some(board) => {
                    if !shared.ack_rate.lock().unwrap().allow(Instant::now()) {
                        error(429, "操作が速すぎる")
                    } else {
                        let (id, result) = ack_notice(&mut req, board);
                        let code = result.as_ref().map_or_else(|(c, _)| *c, |_| 204);
                        eprintln!("panel: {} daidai ack {id:?} -> {code}", peer(&req));
                        match result {
                            Ok(()) => Response::from_data(Vec::new()).with_status_code(204),
                            Err((code, msg)) => error(code, &msg),
                        }
                    }
                }
            },
            Route::Rotation => {
                if !rate.allow(Instant::now()) {
                    error(429, "操作が速すぎる")
                } else {
                    let (mode, result) = set_rotation(&mut req, &keys, &shared);
                    let code = result.as_ref().map_or_else(|(c, _)| *c, |_| 204);
                    eprintln!("panel: {} rotation {mode:?} -> {code}", peer(&req));
                    match result {
                        Ok(()) => Response::from_data(Vec::new()).with_status_code(204),
                        Err((code, msg)) => error(code, &msg),
                    }
                }
            }
            _ => error(404, "ない"),
        };
        reaper.reply(req, resp);
    }
}

type HttpError = (u16, String);

/// 本文 `{"<field>": "<値>"}` の値を読む。
fn read_field(req: &mut Request, field: &str, example: &str) -> Result<String, HttpError> {
    // 大きいと言っている本文は読まずに断る(途中で止まる相手を待たない)
    if req.body_length().is_some_and(|n| n as u64 > MAX_BODY) {
        return Err((413, "本文が大きすぎる".into()));
    }
    // tiny_http が読み切っていない本文は、パネルのスレッドでは読まない(相手が送るまで止まる)。
    // 断った要求は `reply` が後始末スレッドへ回す
    if !body_prefetched(req) {
        return Err(if has_header(req, "Expect") {
            (417, "Expect は受け付けない".into())
        } else if has_header(req, "Transfer-Encoding") {
            (
                411,
                "Content-Length の本文だけ受け付ける(chunked は不可)".into(),
            )
        } else {
            (400, "この形の本文は受け付けない".into())
        });
    }
    let mut body = Vec::new();
    req.as_reader()
        .take(MAX_BODY + 1)
        .read_to_end(&mut body)
        .map_err(|e| (400, format!("本文を読めない: {e}")))?;
    if body.len() as u64 > MAX_BODY {
        return Err((413, "本文が大きすぎる".into()));
    }
    serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| v.get(field).and_then(Value::as_str).map(str::to_string))
        .ok_or_else(|| {
            (
                400,
                format!(r#"本文は {{"{field}": "{example}"}} の形の JSON"#),
            )
        })
}

/// `POST /api/v1/daidai/ack` の本文 `{"id": "…"}` を読んで、その通知とそれより古い今の通知を既読にする。
/// 今の通知に無い id・既に既読のものは何もせず成功(冪等)。戻り値: (id(ログ用), 結果)。
fn ack_notice(req: &mut Request, board: &NoticeBoard) -> (String, Result<(), HttpError>) {
    let id = match read_field(req, "id", "n-20261108-0731") {
        Ok(i) => i,
        Err(e) => return ("-".into(), Err(e)),
    };
    if !crate::daidai::is_notice_id(&id) {
        return (
            "-".into(),
            Err((400, "id は英数字と _ . : - の 1〜64 文字".into())),
        );
    }
    board.ack(&id);
    (id, Ok(()))
}

/// `POST /api/v1/display` の本文を読んで、モニターの手動オーバーライドを切り替える。
fn set_display(
    req: &mut Request,
    display: Option<&dyn DisplayControl>,
) -> (String, Result<(), HttpError>) {
    let mode = match read_field(req, "mode", "force_off") {
        Ok(m) => m,
        Err(e) => return ("-".into(), Err(e)),
    };
    let result = if !matches!(mode.as_str(), "auto" | "force_on" | "force_off") {
        Err((400, "mode は auto / force_on / force_off".into()))
    } else if let Some(d) = display {
        d.set_mode(&mode)
            .map_err(|e| (502, format!("Home Assistant を切り替えられない: {e}")))
    } else {
        Err((
            409,
            "モニターを切り替えられない(home_assistant と screen_power.mode_entity が未設定)"
                .into(),
        ))
    };
    (mode, result)
}

/// `POST /api/v1/rotation` の本文を読んで、自動巡回を再開する(on)・止めたままにする(off)。
/// 巡回していない(`[rotation] enabled = false` か、回せる画面が無い)なら 409。戻り値: (mode(ログ用), 結果)。
fn set_rotation(
    req: &mut Request,
    keys: &Sender<PanelInput>,
    shared: &Shared,
) -> (String, Result<(), HttpError>) {
    let mode = match read_field(req, "mode", "off") {
        Ok(m) => m,
        Err(e) => return ("-".into(), Err(e)),
    };
    let on = match mode.as_str() {
        "on" => true,
        "off" => false,
        _ => return (mode, Err((400, "mode は on / off".into()))),
    };
    let enabled = match &shared.state.lock().unwrap().view {
        None => Err((503, "起動中".to_string())),
        Some(v) if v.rotation.is_none() => Err((
            409,
            "巡回していない([rotation] enabled = false か、回せる画面が無い)".to_string(),
        )),
        Some(_) => Ok(()),
    };
    let result = enabled.and_then(|()| {
        keys.send(PanelInput::Rotation(on))
            .map_err(|_| (503, "キオスクが終了中".to_string()))
    });
    (mode, result)
}

/// `POST /api/v1/input` の本文を読んでキーを送る。戻り値: (キーの名前(ログ用), 結果)。Err は (状態コード, 本文)。
fn input(req: &mut Request, keys: &Sender<PanelInput>) -> (String, Result<(), HttpError>) {
    let name = match read_field(req, "key", "next") {
        Ok(n) => n,
        Err(e) => return ("-".into(), Err(e)),
    };
    let result = parse_key(&name).map_err(|msg| (400, msg)).and_then(|key| {
        keys.send(PanelInput::Key(key))
            .map_err(|_| (503, "キオスクが終了中".to_string()))
    });
    (name, result)
}

/// `POST /api/v1/screen` の本文を読んで、登録されている画面なら切り替えを送る。戻り値: (id(ログ用), 結果)。
fn select_screen(
    req: &mut Request,
    keys: &Sender<PanelInput>,
    shared: &Shared,
) -> (String, Result<(), HttpError>) {
    let id = match read_field(req, "id", "photo") {
        Ok(i) => i,
        Err(e) => return ("-".into(), Err(e)),
    };
    let found = {
        let st = shared.state.lock().unwrap();
        match &st.view {
            None => Err((503, "起動中".to_string())),
            Some(v) => v
                .screens
                .iter()
                .find(|s| s.id == id)
                .map(|s| s.id)
                .ok_or_else(|| (404, format!("登録されていない画面 {id:?}"))),
        }
    };
    let result = found.and_then(|sid| {
        keys.send(PanelInput::Screen(sid))
            .map_err(|_| (503, "キオスクが終了中".to_string()))
    });
    (id, result)
}

/// SSE。最初に今の状態を送り、以後は変わるたびに送る。15 秒ごとに keepalive。
fn events(req: Request, shared: &Shared) {
    let mut w = req.into_writer();
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n";
    if w.write_all(head.as_bytes())
        .and_then(|_| w.flush())
        .is_err()
    {
        return;
    }
    let mut seen = None;
    loop {
        let (json, generation) = shared.snapshot();
        let msg = match json {
            Some(v) if seen != Some(generation) => {
                seen = Some(generation);
                format!("event: status\ndata: {v}\n\n")
            }
            _ => {
                let st = shared.state.lock().unwrap();
                let (st, timeout) = shared
                    .changed
                    .wait_timeout_while(st, KEEPALIVE, |s| {
                        Some(s.generation) == seen || s.view.is_none()
                    })
                    .unwrap();
                drop(st);
                if !timeout.timed_out() {
                    continue;
                }
                ": keepalive\n\n".to_string()
            }
        };
        if w.write_all(msg.as_bytes()).and_then(|_| w.flush()).is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screen::{PanelKeys, ScreenInfo};
    use std::io::BufRead;

    const TOKEN: &str = "test-token-0123456789";

    #[test]
    fn body_prefetched_looks_at_the_first_connection_header_only() {
        // tiny_http は最初の `Connection` だけで upgrade を判定する。同じ規則で見る
        let req = |values: &[&str]| -> Request {
            let mut t = tiny_http::TestRequest::new().with_method(Method::Post);
            for v in values {
                t = t.with_header(Header::from_bytes("Connection", *v).unwrap());
            }
            t.into()
        };
        assert!(body_prefetched(&req(&["keep-alive", "upgrade"])));
        assert!(!body_prefetched(&req(&["upgrade", "keep-alive"])));
        assert!(!body_prefetched(&req(&["Keep-Alive, Upgrade"])));
        assert!(body_prefetched(&req(&["close"])));
    }

    fn view(current: usize) -> PanelView {
        PanelView {
            screens: vec![
                ScreenInfo {
                    id: "status",
                    title: "STATUS",
                },
                ScreenInfo {
                    id: "photo",
                    title: "PHOTO FRAME",
                },
            ],
            current,
            page: (current == 0).then_some("OVERVIEW"),
            photo: Some((12, 187)),
            feed_online: true,
            rotation: None,
            menu: None,
            keys: PanelKeys::default(),
        }
    }

    fn start(rate: u32) -> (Panel, String) {
        start_with(rate, None)
    }

    fn start_with(rate: u32, display: Option<Arc<dyn DisplayControl>>) -> (Panel, String) {
        let server = Server::http("127.0.0.1:0").unwrap();
        let p = Panel::spawn(server, TOKEN.into(), rate, display, None, None);
        let base = format!("http://{}", p.addr());
        (p, base)
    }

    /// HA の代わり。受け取ったモードを記録し、`fail` なら失敗する。
    #[derive(Default)]
    struct FakeDisplay {
        modes: Mutex<Vec<String>>,
        fail: bool,
    }

    impl DisplayControl for FakeDisplay {
        fn set_mode(&self, mode: &str) -> Result<(), String> {
            if self.fail {
                return Err("connection refused".into());
            }
            self.modes.lock().unwrap().push(mode.into());
            Ok(())
        }
    }

    fn post_display(base: &str, body: &str) -> u16 {
        agent()
            .post(format!("{base}/api/v1/display"))
            .header("Authorization", format!("Bearer {TOKEN}"))
            .content_type("application/json")
            .send(body)
            .unwrap()
            .status()
            .as_u16()
    }

    #[test]
    fn display_mode_goes_to_the_control() {
        let fake = Arc::new(FakeDisplay::default());
        let (_p, base) = start_with(20, Some(fake.clone()));
        assert_eq!(post_display(&base, r#"{"mode":"force_off"}"#), 204);
        assert_eq!(post_display(&base, r#"{"mode":"auto"}"#), 204);
        assert_eq!(post_display(&base, r#"{"mode":"off"}"#), 400);
        assert_eq!(post_display(&base, r#"{"key":"next"}"#), 400);
        assert_eq!(*fake.modes.lock().unwrap(), ["force_off", "auto"]);

        let failing = Arc::new(FakeDisplay {
            fail: true,
            ..Default::default()
        });
        let (_p, base) = start_with(20, Some(failing));
        assert_eq!(
            post_display(&base, r#"{"mode":"force_on"}"#),
            502,
            "HA に届かない"
        );

        let (_p, base) = start(20);
        assert_eq!(
            post_display(&base, r#"{"mode":"force_on"}"#),
            409,
            "HA 連携なし"
        );
    }

    #[test]
    fn status_reports_the_monitor() {
        let (p, base) = start_with(20, Some(Arc::new(FakeDisplay::default())));
        p.publish(
            Some(view(1)),
            DisplayStatus {
                on: false,
                mode: Some("force_off"),
            },
        );
        let v: Value = serde_json::from_str(&get(&base, "/api/v1/status", true).1).unwrap();
        assert_eq!(
            v["display"],
            json!({"on": false, "mode": "force_off", "control": true})
        );

        // HA 連携が無ければ切り替えられない
        let (p, base) = start(20);
        p.publish(
            Some(view(1)),
            DisplayStatus {
                on: true,
                mode: None,
            },
        );
        let v: Value = serde_json::from_str(&get(&base, "/api/v1/status", true).1).unwrap();
        assert_eq!(
            v["display"],
            json!({"on": true, "mode": null, "control": false})
        );
    }

    #[test]
    fn status_reports_the_menu() {
        let (p, base) = start(20);
        let menu = |p: &Panel, m| {
            p.publish(
                Some(PanelView { menu: m, ..view(0) }),
                DisplayStatus::default(),
            );
            let v: Value = serde_json::from_str(&get(&base, "/api/v1/status", true).1).unwrap();
            v["menu"].clone()
        };
        assert_eq!(menu(&p, None), Value::Null, "閉じている");
        assert_eq!(menu(&p, Some(1)), json!({"index": 1, "id": "photo"}));
        assert_eq!(menu(&p, Some(0)), json!({"index": 0, "id": "status"}));
    }

    #[test]
    fn status_reports_the_keys() {
        let (p, base) = start(20);
        p.publish(
            Some(PanelView {
                keys: PanelKeys {
                    prev: Some("前の画面"),
                    next: Some("次の画面"),
                    select: Some("詳細"),
                    up: None,
                    down: None,
                    menu: Some("メニュー"),
                },
                ..view(0)
            }),
            DisplayStatus::default(),
        );
        let v: Value = serde_json::from_str(&get(&base, "/api/v1/status", true).1).unwrap();
        assert_eq!(
            v["keys"],
            json!({"prev": "前の画面", "next": "次の画面", "select": "詳細", "up": null, "down": null, "menu": "メニュー"})
        );
    }

    #[test]
    fn status_reports_the_rotation() {
        let (p, base) = start(20);
        let rotation = |p: &Panel, r| {
            p.publish(
                Some(PanelView {
                    rotation: r,
                    ..view(1)
                }),
                DisplayStatus::default(),
            );
            let v: Value = serde_json::from_str(&get(&base, "/api/v1/status", true).1).unwrap();
            v["rotation"].clone()
        };
        assert_eq!(rotation(&p, None), Value::Null, "巡回が無効");
        assert_eq!(
            rotation(&p, Some(PanelRotation::On)),
            json!({"state": "on", "resume_in_s": null, "control": true})
        );
        let until = Instant::now() + Duration::from_secs(240);
        let v = rotation(&p, Some(PanelRotation::Paused { until }));
        assert_eq!(v["state"], "paused");
        assert_eq!(v["control"], true);
        let left = v["resume_in_s"].as_u64().unwrap();
        assert!((1..=240).contains(&left), "{left}");
        assert_eq!(
            rotation(&p, Some(PanelRotation::Off)),
            json!({"state": "off", "resume_in_s": null, "control": true}),
            "止めたまま"
        );
        let v: Value = serde_json::from_str(&get(&base, "/api/v1/status", true).1).unwrap();
        assert_eq!(v["schema_version"], 1, "項目と値を足すだけ");
    }

    #[test]
    fn resume_in_s_rounds_up_and_stops_at_zero() {
        let now = Instant::now();
        let at = |ms| {
            rotation_json(
                PanelRotation::Paused {
                    until: now + Duration::from_millis(ms),
                },
                now,
            )["resume_in_s"]
                .clone()
        };
        assert_eq!(at(240_000), 240);
        assert_eq!(at(239_001), 240, "切り上げ");
        assert_eq!(at(1), 1);
        assert_eq!(at(0), 0);
        let past = rotation_json(
            PanelRotation::Paused { until: now },
            now + Duration::from_secs(3),
        );
        assert_eq!(past["resume_in_s"], 0, "過ぎていても 0 未満にしない");
    }

    fn agent() -> ureq::Agent {
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(5)))
            .build()
            .into()
    }

    fn post(base: &str, auth: Option<&str>, body: &str) -> u16 {
        post_to(base, "/api/v1/input", auth, body)
    }

    fn post_to(base: &str, path: &str, auth: Option<&str>, body: &str) -> u16 {
        let mut r = agent().post(format!("{base}{path}"));
        if let Some(t) = auth {
            r = r.header("Authorization", format!("Bearer {t}"));
        }
        r.content_type("application/json")
            .send(body)
            .unwrap()
            .status()
            .as_u16()
    }

    fn get(base: &str, path: &str, auth: bool) -> (u16, String) {
        let mut r = agent().get(format!("{base}{path}"));
        if auth {
            r = r.header("Authorization", format!("Bearer {TOKEN}"));
        }
        let mut resp = r.call().unwrap();
        let code = resp.status().as_u16();
        (code, resp.body_mut().read_to_string().unwrap_or_default())
    }

    /// キーが実行ループ側に届くまで少し待つ。
    fn recv_key(p: &Panel) -> Option<PanelInput> {
        for _ in 0..100 {
            if let Some(k) = p.inputs().next() {
                return Some(k);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }

    #[test]
    fn listen_must_name_one_interface() {
        assert!(check_listen("192.168.0.132:8790").is_ok());
        assert!(check_listen("127.0.0.1:8790").is_ok());
        assert!(check_listen("0.0.0.0:8790").is_err());
        assert!(check_listen("[::]:8790").is_err());
        assert!(check_listen("192.168.0.132").is_err(), "ポートが無い");
    }

    #[test]
    fn keys_map_to_keypress() {
        assert_eq!(parse_key("prev"), Ok(KeyPress::Prev));
        assert_eq!(parse_key("next"), Ok(KeyPress::Next));
        assert_eq!(parse_key("select"), Ok(KeyPress::Select));
        assert_eq!(parse_key("up"), Ok(KeyPress::Up));
        assert_eq!(parse_key("down"), Ok(KeyPress::Down));
        assert_eq!(parse_key("menu"), Ok(KeyPress::Menu));
        for k in ["quit", "Next", ""] {
            assert!(parse_key(k).is_err(), "{k}");
        }
    }

    #[test]
    fn rate_limit_resets_after_a_second() {
        let mut r = RateLimit::new(2);
        let t = Instant::now();
        assert!(r.allow(t) && r.allow(t));
        assert!(!r.allow(t + Duration::from_millis(500)));
        assert!(r.allow(t + Duration::from_secs(1)));
    }

    #[test]
    fn token_file_must_be_private_and_long_enough() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("miharashi-panel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("panel.token");
        std::fs::write(&p, format!("{TOKEN}\n")).unwrap();
        let path = p.to_str().unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_token(path).is_err(), "誰でも読める");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(read_token(path).is_ok(), "グループ(hermes)には読ませてよい");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_token(path).unwrap(), TOKEN, "末尾の改行は除く");
        std::fs::write(&p, "short\n").unwrap();
        assert!(read_token(path).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_server_keeps_answering_after_six_idle_seconds() {
        // 待ち受けソケットに受信の期限を掛けると、新しい接続が 5 秒無いだけで待ち受けが止まった
        let (p, base) = start(20);
        p.publish(Some(view(0)), DisplayStatus::default());
        std::thread::sleep(Duration::from_secs(6));
        assert_eq!(get(&base, "/api/v1/status", true).0, 200);
        assert_eq!(post(&base, Some(TOKEN), r#"{"key":"next"}"#), 204);
        assert!(recv_key(&p).is_some());
    }

    #[test]
    fn healthz_is_open_and_everything_else_needs_the_token() {
        let (_p, base) = start(20);
        assert_eq!(
            get(&base, "/api/v1/healthz", false),
            (200, r#"{"ok":true}"#.into())
        );
        assert_eq!(get(&base, "/api/v1/status", false).0, 401);
        assert_eq!(post(&base, None, r#"{"key":"next"}"#), 401);
        assert_eq!(
            post(&base, Some("wrong-token-0123456789"), r#"{"key":"next"}"#),
            401
        );
        assert_eq!(get(&base, "/api/v1/screen", true).0, 405);
        assert_eq!(
            post_to(&base, "/api/v1/screen", None, r#"{"id":"photo"}"#),
            401
        );
        assert_eq!(get(&base, "/api/v1/nothing", true).0, 404);
        assert_eq!(get(&base, "/api/v1/input", true).0, 405);
        assert_eq!(get(&base, "/api/v1/rotation", true).0, 405);
        assert_eq!(
            post_to(&base, "/api/v1/rotation", None, r#"{"mode":"off"}"#),
            401
        );
    }

    #[test]
    fn input_reaches_the_run_loop() {
        let (p, base) = start(20);
        assert_eq!(p.stat(), "idle");
        assert_eq!(post(&base, Some(TOKEN), r#"{"key":"next"}"#), 204);
        assert_eq!(recv_key(&p), Some(PanelInput::Key(KeyPress::Next)));
        assert_eq!(post(&base, Some(TOKEN), r#"{"key":"select"}"#), 204);
        assert_eq!(recv_key(&p), Some(PanelInput::Key(KeyPress::Select)));
        assert_eq!(post(&base, Some(TOKEN), r#"{"key":"menu"}"#), 204);
        assert_eq!(recv_key(&p), Some(PanelInput::Key(KeyPress::Menu)));
        assert_eq!(post(&base, Some(TOKEN), r#"{"key":"quit"}"#), 400);
        assert_eq!(post(&base, Some(TOKEN), "next"), 400);
        assert_eq!(post(&base, Some(TOKEN), &"x".repeat(2000)), 413);
        assert_eq!(recv_key(&p), None, "拒否したものは届かない");
        assert_eq!(p.stat(), "connected");
    }

    #[test]
    fn bursts_get_429() {
        let (p, base) = start(3);
        let codes: Vec<u16> = (0..5)
            .map(|_| post(&base, Some(TOKEN), r#"{"key":"prev"}"#))
            .collect();
        assert_eq!(codes, [204, 204, 204, 429, 429]);
        assert_eq!(p.inputs().count(), 3);
    }

    #[test]
    fn screen_selects_only_registered_ids() {
        let (p, base) = start(20);
        let screen = |body: &str| post_to(&base, "/api/v1/screen", Some(TOKEN), body);
        assert_eq!(screen(r#"{"id":"photo"}"#), 503, "画面の一覧がまだない");
        p.publish(Some(view(0)), DisplayStatus::default());
        assert_eq!(screen(r#"{"id":"photo"}"#), 204);
        assert_eq!(recv_key(&p), Some(PanelInput::Screen("photo")));
        assert_eq!(screen(r#"{"id":"room"}"#), 404, "登録されていない");
        assert_eq!(screen(r#"{"key":"photo"}"#), 400);
        assert_eq!(recv_key(&p), None, "拒否したものは届かない");
    }

    #[test]
    fn rotation_on_off_reaches_the_run_loop() {
        let (p, base) = start(20);
        let rotation = |body: &str| post_to(&base, "/api/v1/rotation", Some(TOKEN), body);
        assert_eq!(rotation(r#"{"mode":"off"}"#), 503, "まだ置かれていない");
        p.publish(Some(view(0)), DisplayStatus::default());
        assert_eq!(rotation(r#"{"mode":"off"}"#), 409, "巡回が無効");
        assert_eq!(recv_key(&p), None, "拒否したものは届かない");
        p.publish(
            Some(PanelView {
                rotation: Some(PanelRotation::On),
                ..view(0)
            }),
            DisplayStatus::default(),
        );
        assert_eq!(rotation(r#"{"mode":"off"}"#), 204);
        assert_eq!(recv_key(&p), Some(PanelInput::Rotation(false)));
        assert_eq!(rotation(r#"{"mode":"on"}"#), 204);
        assert_eq!(recv_key(&p), Some(PanelInput::Rotation(true)));
        assert_eq!(rotation(r#"{"mode":"paused"}"#), 400, "知らない mode");
        assert_eq!(rotation(r#"{"mode":"Off"}"#), 400);
        assert_eq!(rotation(r#"{"key":"off"}"#), 400, "項目が違う");
        assert_eq!(rotation(&"x".repeat(2000)), 413);
        assert_eq!(recv_key(&p), None, "拒否したものは届かない");
    }

    #[test]
    fn rotation_bursts_get_429() {
        let (p, base) = start(2);
        p.publish(
            Some(PanelView {
                rotation: Some(PanelRotation::On),
                ..view(0)
            }),
            DisplayStatus::default(),
        );
        let codes: Vec<u16> = (0..3)
            .map(|_| post_to(&base, "/api/v1/rotation", Some(TOKEN), r#"{"mode":"off"}"#))
            .collect();
        assert_eq!(codes, [204, 204, 429]);
        assert_eq!(p.inputs().count(), 2);
    }

    #[test]
    fn status_follows_what_the_run_loop_publishes() {
        let (p, base) = start(20);
        assert_eq!(
            get(&base, "/api/v1/status", true).0,
            503,
            "まだ置かれていない"
        );
        p.publish(Some(view(1)), DisplayStatus::default());
        let (code, body) = get(&base, "/api/v1/status", true);
        assert_eq!(code, 200);
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["schema_version"], 1);
        assert_eq!(v["screen"]["id"], "photo");
        assert_eq!(v["screen"]["index"], 1);
        assert_eq!(v["screen"]["count"], 2);
        assert_eq!(v["screens"][0]["id"], "status");
        assert_eq!(v["photo"]["position"], 12);
        assert_eq!(v["photo"]["total"], 187);
        assert_eq!(v["feed"], "online");
        p.publish(Some(view(0)), DisplayStatus::default());
        let v: Value = serde_json::from_str(&get(&base, "/api/v1/status", true).1).unwrap();
        assert_eq!(v["screen"]["id"], "status");
        assert_eq!(v["screen"]["page"], "OVERVIEW");
    }

    #[test]
    fn events_send_the_current_status_then_each_change() {
        let (p, base) = start(20);
        p.publish(Some(view(0)), DisplayStatus::default());
        let mut s = std::net::TcpStream::connect(p.addr()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(
            s,
            "GET /api/v1/events HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {TOKEN}\r\n\r\n"
        )
        .unwrap();
        let mut r = std::io::BufReader::new(s);
        let mut data = || loop {
            let mut line = String::new();
            assert!(r.read_line(&mut line).unwrap() > 0, "切れた");
            if let Some(d) = line.strip_prefix("data: ") {
                return serde_json::from_str::<Value>(d).unwrap();
            }
        };
        assert_eq!(data()["screen"]["id"], "status");
        p.publish(Some(view(0)), DisplayStatus::default());
        p.publish(Some(view(1)), DisplayStatus::default());
        assert_eq!(data()["screen"]["id"], "photo", "同じ状態は送らない");
        let on = DisplayStatus {
            on: true,
            mode: Some("auto"),
        };
        p.publish(Some(view(1)), on);
        assert_eq!(data()["display"]["on"], true, "モニターだけ変わっても送る");
        let menu = PanelView {
            menu: Some(0),
            ..view(1)
        };
        p.publish(Some(menu), on);
        assert_eq!(
            data()["menu"],
            json!({"index": 0, "id": "status"}),
            "メニューの状態だけ変わっても送る"
        );
        p.publish(Some(view(1)), on);
        assert_eq!(data()["menu"], Value::Null, "閉じたときも送る");
        let keys = PanelView {
            keys: PanelKeys {
                select: Some("概要"),
                ..PanelKeys::default()
            },
            ..view(1)
        };
        p.publish(Some(keys), on);
        assert_eq!(
            data()["keys"]["select"],
            "概要",
            "キーの意味だけ変わっても送る"
        );
        p.publish(Some(view(1)), on);
        assert_eq!(data()["keys"]["select"], Value::Null);
        let until = Instant::now() + Duration::from_secs(300);
        let paused = |until| PanelView {
            rotation: Some(PanelRotation::Paused { until }),
            ..view(1)
        };
        p.publish(Some(paused(until)), on);
        let v = data();
        assert_eq!(
            v["rotation"]["state"], "paused",
            "巡回の状態だけ変わっても送る"
        );
        let first = v["rotation"]["resume_in_s"].as_u64().unwrap();
        let generation = p.shared.state.lock().unwrap().generation;
        std::thread::sleep(Duration::from_millis(1100));
        p.publish(Some(paused(until)), on);
        assert_eq!(
            p.shared.state.lock().unwrap().generation,
            generation,
            "止めている間、時間が進むだけでは送らない"
        );
        p.publish(Some(paused(until + Duration::from_secs(5))), on);
        let v = data();
        assert_eq!(v["rotation"]["state"], "paused");
        assert!(
            v["rotation"]["resume_in_s"].as_u64().unwrap() > first,
            "もう一度操作して止める時間が延びたら送る"
        );
        let rotation = |r| PanelView {
            rotation: Some(r),
            ..view(1)
        };
        p.publish(Some(rotation(PanelRotation::On)), on);
        assert_eq!(data()["rotation"]["state"], "on");
        p.publish(Some(rotation(PanelRotation::Off)), on);
        assert_eq!(
            data()["rotation"],
            json!({"state": "off", "resume_in_s": null, "control": true}),
            "止めたままにしたら送る"
        );
        p.publish(Some(rotation(PanelRotation::On)), on);
        assert_eq!(data()["rotation"]["state"], "on", "再開したら送る");
        assert_eq!(p.stat(), "connected");
        let _ = base;
    }

    // ---- だいだいの通知(Issue #101) ----

    fn notice_feed(cards: &[(&str, &str, i64)]) -> crate::daidai::DaidaiSnapshot {
        // (id, title, 何秒前に掲示したか)
        let now = chrono::Utc::now().timestamp();
        let cards: Vec<String> = cards
            .iter()
            .map(|(id, title, ago)| {
                let at = chrono::DateTime::from_timestamp(now - ago, 0).unwrap();
                format!(
                    r#"{{"id":"{id}","title":"{title}","body":"本文 {id}","posted_at":"{}"}}"#,
                    at.to_rfc3339()
                )
            })
            .collect();
        crate::daidai::parse_feed(&format!(
            r#"{{"version":1,"avatar_pose":"idle","cards":[{}]}}"#,
            cards.join(",")
        ))
    }

    fn start_with_board(rate: u32, board: &Arc<NoticeBoard>) -> (Panel, String) {
        let server = Server::http("127.0.0.1:0").unwrap();
        let p = Panel::spawn(server, TOKEN.into(), rate, None, None, Some(board.clone()));
        let base = format!("http://{}", p.addr());
        (p, base)
    }

    /// 時計を `now_ms`(UNIX ミリ秒)に止めた帳簿。rev は `now_ms` から、変化のたびに 1 ずつ増える。
    fn new_board(now_ms: i64) -> Arc<NoticeBoard> {
        Arc::new(NoticeBoard::with_clock(None, Arc::new(move || now_ms)))
    }

    fn observe(board: &NoticeBoard, snap: &crate::daidai::DaidaiSnapshot) {
        board.observe(snap, chrono::Utc::now());
    }

    fn status(base: &str) -> Value {
        serde_json::from_str(&get(base, "/api/v1/status", true).1).unwrap()
    }

    /// 値の型だけを残した形(キーの集合と型を比べる)。
    fn shape(v: &Value) -> Value {
        match v {
            Value::Null => json!("null"),
            Value::Bool(_) => json!("bool"),
            Value::Number(n) if n.is_u64() || n.is_i64() => json!("int"),
            Value::Number(_) => json!("float"),
            Value::String(_) => json!("string"),
            Value::Array(a) => Value::Array(a.iter().map(shape).collect()),
            Value::Object(o) => {
                Value::Object(o.iter().map(|(k, v)| (k.clone(), shape(v))).collect())
            }
        }
    }

    /// `llm` ブロックは置き場をつないだとき(`[llm]` が有効)だけ出て、変化は SSE へ知らせる。
    #[test]
    fn status_has_an_llm_block_only_when_attached() {
        let (p, base) = start(20);
        p.publish(Some(view(0)), DisplayStatus::default());
        assert!(status(&base).get("llm").is_none());
        let board = Arc::new(LlmBoard::new(Duration::from_secs(5)));
        p.attach_llm(board.clone());
        assert_eq!(status(&base)["llm"]["state"], "unavailable");
        let body = crate::llm::sample::normal().to_string();
        let data = crate::llm::parse_status(&body, chrono::DateTime::UNIX_EPOCH).unwrap();
        board.put(data, Instant::now());
        let v = status(&base);
        assert_eq!(
            v["llm"],
            json!({"state": "ok", "active": null, "paused": false, "faults": []})
        );
        assert_eq!(v["schema_version"], 1);
    }

    #[test]
    fn status_has_a_daidai_block_only_with_a_board_that_has_observed() {
        // 帳簿なし(daidai が無効): キーそのものが無い(null も出さない)
        let (p, base) = start(20);
        p.publish(Some(view(0)), DisplayStatus::default());
        assert!(status(&base).get("daidai").is_none());

        // 帳簿はあるが最初の observe の前: まだ出さない
        let board = new_board(1_794_700_000);
        let (p, base) = start_with_board(20, &board);
        p.publish(Some(view(0)), DisplayStatus::default());
        assert!(status(&base).get("daidai").is_none());

        observe(
            &board,
            &notice_feed(&[("n-b", "古い", 3300), ("n-a", "おはよう", 12)]),
        );
        let v = status(&base);
        assert_eq!(
            v["schema_version"], 1,
            "既存の項目と schema_version は変えない"
        );
        assert_eq!(v["screen"]["id"], "status");
        let d = &v["daidai"];
        assert!(d["rev"].is_u64(), "rev は整数: {}", d["rev"]);
        assert_eq!(d["rev"], 1_794_700_001u64);
        assert_eq!(d["unseen"], 2);
        assert_eq!(d["ack"], true);
        assert_eq!(d["avatar_pose"], "idle");
        let n = d["notices"].as_array().unwrap();
        assert_eq!(n.len(), 2);
        assert_eq!(n[0]["id"], "n-a", "新しい順");
        assert_eq!(n[0]["title"], "おはよう");
        assert_eq!(n[0]["body"], "本文 n-a");
        assert_eq!(n[0]["priority"], "normal");
        assert!(n[0]["age_s"].is_u64());
        assert!((12..=14).contains(&n[0]["age_s"].as_u64().unwrap()));
        assert_eq!(n[1]["id"], "n-b");
    }

    /// miharashi-panel の app/src/test/resources/fixtures/status-daidai.json(Panel 側の見本)。
    const PANEL_FIXTURE: &str = r#"{"daidai":{"ack":true,"avatar_pose":"idle","notices":[{"age_s":12,"body":"今日は燃えるごみの日です","id":"n-20261108-0731","priority":"normal","title":"おはよう"},{"age_s":3300,"body":"傘を持って出かけてください","id":"n-20261108-0630","priority":"normal","title":"午後は雨"}],"rev":128,"unseen":2},"feed":"online","generated_at":"2026-11-08T07:31:12+09:00","host":"geoframe-n100","schema_version":1,"screen":{"count":2,"id":"status","index":0,"page":"OVERVIEW","title":"STATUS"},"screens":[{"id":"status","title":"STATUS"},{"id":"photo","title":"PHOTO FRAME"}],"uptime_s":3600}"#;

    #[test]
    fn the_daidai_block_has_the_same_keys_and_types_as_the_panel_fixture() {
        let fixture: Value = serde_json::from_str(PANEL_FIXTURE).unwrap();
        // rev 127 から始めて、最初の observe で 128
        let board = new_board(127);
        let (p, base) = start_with_board(20, &board);
        p.publish(Some(view(0)), DisplayStatus::default());
        let feed = {
            let now = chrono::Utc::now().timestamp();
            let at = |ago: i64| {
                chrono::DateTime::from_timestamp(now - ago, 0)
                    .unwrap()
                    .to_rfc3339()
            };
            crate::daidai::parse_feed(&format!(
                r#"{{"version":1,"avatar_pose":"idle","cards":[
                    {{"id":"n-20261108-0731","title":"おはよう","body":"今日は燃えるごみの日です","posted_at":"{}"}},
                    {{"id":"n-20261108-0630","title":"午後は雨","body":"傘を持って出かけてください","posted_at":"{}"}}
                ]}}"#,
                at(12),
                at(3300)
            ))
        };
        observe(&board, &feed);
        let v = status(&base);
        assert_eq!(shape(&v["daidai"]), shape(&fixture["daidai"]));
        let (got, want) = (&v["daidai"], &fixture["daidai"]);
        for key in ["rev", "unseen", "ack", "avatar_pose"] {
            assert_eq!(got[key], want[key], "{key}");
        }
        for (g, w) in got["notices"]
            .as_array()
            .unwrap()
            .iter()
            .zip(want["notices"].as_array().unwrap())
        {
            for key in ["id", "title", "body", "priority"] {
                assert_eq!(g[key], w[key], "{key}");
            }
            let (ga, wa) = (g["age_s"].as_i64().unwrap(), w["age_s"].as_i64().unwrap());
            assert!((wa..=wa + 3).contains(&ga), "{ga} {wa}");
        }
        // 見本のほかのキーも、こちらの /status に同じ型である
        for (k, w) in fixture.as_object().unwrap() {
            if k != "daidai" {
                assert_eq!(shape(&v[k]), shape(w), "{k}");
            }
        }
    }

    #[test]
    fn ack_marks_read_and_answers_204_400_404_401_405() {
        let board = new_board(1000);
        let (p, base) = start_with_board(20, &board);
        p.publish(Some(view(0)), DisplayStatus::default());
        observe(
            &board,
            &notice_feed(&[("n-c", "c", 10), ("n-b", "b", 20), ("n-a", "a", 30)]),
        );
        let ack = |body: &str| post_to(&base, "/api/v1/daidai/ack", Some(TOKEN), body);
        let d = status(&base)["daidai"].clone();
        let (rev, unseen) = (d["rev"].as_u64().unwrap(), d["unseen"].as_u64().unwrap());
        assert_eq!(unseen, 3);
        // 知らない id・形の合う id は 204 で何も変えない
        assert_eq!(ack(r#"{"id":"n-zzz"}"#), 204);
        assert_eq!(status(&base)["daidai"]["rev"], rev);
        // その id とそれより古いものが既読
        assert_eq!(ack(r#"{"id":"n-b"}"#), 204);
        let d = status(&base)["daidai"].clone();
        assert_eq!(d["unseen"], 1);
        assert_eq!(d["rev"], rev + 1);
        // 既読のものをもう一度: 204、変化なし
        assert_eq!(ack(r#"{"id":"n-a"}"#), 204);
        assert_eq!(status(&base)["daidai"]["rev"], rev + 1);
        // 形の違うもの
        for bad in [
            r#"{"id":"has space"}"#,
            r#"{"id":""}"#,
            r#"{"id":5}"#,
            r#"{"key":"n-a"}"#,
            "n-a",
            "",
        ] {
            assert_eq!(ack(bad), 400, "{bad}");
        }
        let long = format!(r#"{{"id":"{}"}}"#, "x".repeat(65));
        assert_eq!(ack(&long), 400);
        assert_eq!(ack(&"x".repeat(2000)), 413);
        // 認証と経路
        assert_eq!(
            post_to(&base, "/api/v1/daidai/ack", None, r#"{"id":"n-a"}"#),
            401
        );
        assert_eq!(get(&base, "/api/v1/daidai/ack", true).0, 405);
        assert_eq!(
            status(&base)["daidai"]["rev"],
            rev + 1,
            "拒否したものは何も変えない"
        );
        assert_eq!(p.inputs().count(), 0, "実行ループには何も渡さない");

        // 無効(帳簿なし)なら 404(認証のあと)
        let (_p, base) = start(20);
        assert_eq!(
            post_to(&base, "/api/v1/daidai/ack", Some(TOKEN), r#"{"id":"n-a"}"#),
            404
        );
        assert_eq!(
            post_to(&base, "/api/v1/daidai/ack", None, r#"{"id":"n-a"}"#),
            401
        );
    }

    #[test]
    fn ack_has_its_own_rate_limit_bucket() {
        let board = new_board(1000);
        let (p, base) = start_with_board(3, &board);
        p.publish(Some(view(0)), DisplayStatus::default());
        observe(&board, &notice_feed(&[("n-a", "a", 1)]));
        let acks: Vec<u16> = (0..5)
            .map(|_| post_to(&base, "/api/v1/daidai/ack", Some(TOKEN), r#"{"id":"n-a"}"#))
            .collect();
        assert_eq!(acks, [204, 204, 204, 429, 429]);
        // ack を連打しても、操作は 429 にならない
        let codes: Vec<u16> = (0..3)
            .map(|_| post(&base, Some(TOKEN), r#"{"key":"prev"}"#))
            .collect();
        assert_eq!(codes, [204, 204, 204]);
        assert_eq!(p.inputs().count(), 3);
        // 逆に、操作を使い切っても ack は別の枠
        assert_eq!(post(&base, Some(TOKEN), r#"{"key":"prev"}"#), 429);
        std::thread::sleep(Duration::from_millis(1100));
        for _ in 0..3 {
            assert_eq!(post(&base, Some(TOKEN), r#"{"key":"prev"}"#), 204);
        }
        assert_eq!(post(&base, Some(TOKEN), r#"{"key":"prev"}"#), 429);
        assert_eq!(
            post_to(&base, "/api/v1/daidai/ack", Some(TOKEN), r#"{"id":"n-a"}"#),
            204
        );
    }

    /// SSE を開いて、`data:` の行を 1 つずつ読む(読み取りは 1 秒で諦める = 1 秒以内に届くことを確かめる)。
    fn sse(p: &Panel) -> impl FnMut() -> Value {
        let mut s = std::net::TcpStream::connect(p.addr()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        write!(
            s,
            "GET /api/v1/events HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {TOKEN}\r\n\r\n"
        )
        .unwrap();
        let mut r = std::io::BufReader::new(s);
        move || loop {
            let mut line = String::new();
            let n = r
                .read_line(&mut line)
                .expect("1 秒以内に status が届く(読み取りが期限切れ)");
            assert!(n > 0, "切れた");
            if let Some(d) = line.strip_prefix("data: ") {
                return serde_json::from_str::<Value>(d).unwrap();
            }
        }
    }

    #[test]
    fn sse_sends_a_board_change_and_an_ack_within_a_second_without_publish() {
        let board = new_board(1000);
        let (p, base) = start_with_board(20, &board);
        p.publish(Some(view(0)), DisplayStatus::default());
        observe(&board, &notice_feed(&[("n-a", "a", 1)]));
        let mut data = sse(&p);
        let first = data();
        assert_eq!(first["daidai"]["unseen"], 1);
        let generation = p.shared.state.lock().unwrap().generation;

        // これ以降、実行ループの publish は呼ばない
        let started = Instant::now();
        observe(&board, &notice_feed(&[("n-b", "b", 0), ("n-a", "a", 1)]));
        let v = data();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(v["daidai"]["unseen"], 2);
        assert_eq!(v["daidai"]["notices"][0]["id"], "n-b");
        assert_eq!(
            v["daidai"]["rev"],
            first["daidai"]["rev"].as_u64().unwrap() + 1
        );

        let started = Instant::now();
        assert_eq!(
            post_to(&base, "/api/v1/daidai/ack", Some(TOKEN), r#"{"id":"n-b"}"#),
            204
        );
        let v = data();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(v["daidai"]["unseen"], 0);
        assert_eq!(
            v["daidai"]["rev"],
            first["daidai"]["rev"].as_u64().unwrap() + 2
        );

        // 変化の無い取得・既読では送らない(generation も進まない)
        let g = p.shared.state.lock().unwrap().generation;
        assert_eq!(g, generation + 2);
        observe(&board, &notice_feed(&[("n-b", "b", 0), ("n-a", "a", 1)]));
        post_to(&base, "/api/v1/daidai/ack", Some(TOKEN), r#"{"id":"n-b"}"#);
        assert_eq!(p.shared.state.lock().unwrap().generation, g);
    }

    #[test]
    fn a_new_panel_takes_over_the_boards_waker() {
        // パネルは再起動・再試行で作り直される。帳簿の知らせ先は新しい方に置き換わる
        let board = new_board(1000);
        let (old, _) = start_with_board(20, &board);
        old.publish(Some(view(0)), DisplayStatus::default());
        let (p, _) = start_with_board(20, &board);
        p.publish(Some(view(0)), DisplayStatus::default());
        let mut data = sse(&p);
        data();
        observe(&board, &notice_feed(&[("n-a", "a", 1)]));
        assert_eq!(data()["daidai"]["unseen"], 1);
        drop(old);
    }
}
