//! 管理ページの API(docs/admin-web/design.md)。パネルのスレッドは認証とパスの判定だけをして、
//! 管理の `Request` をここの管理ワーカー(1 本)に渡す。本文の読み取り・処理・応答はワーカーで行うので、
//! 遅いクライアントがいても操作パネルのキーは待たされない。
//!
//! 今ある経路: `GET /api/v1/admin/overview`、`POST /api/v1/admin/restart`、`PUT /api/v1/admin/config`、
//! `GET /api/v1/admin/ha/sensors`。
//! 静的ファイル `/admin`、`/admin/app.js`、`/admin/app.css` も同じワーカーで返す(埋め込み。認証なし)。
use super::{
    AdminSources, HttpError, PanelInput, RateLimit, Reaper, Route, Shared, TokenState,
    body_prefetched, error, json_response, same_secret,
};
use crate::config::{
    self, Config, LoadedConfig, Overlay, OverlayErrorKind, overlay_generation, remove_boot_marker,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::Read;
use std::net::SocketAddr;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tiny_http::{Header, Request, Response};

/// `Panel::start` に渡す、管理ページの材料。
pub struct AdminContext {
    pub loaded: LoadedConfig,
    /// プロセスの起動時刻(再起動の抑止と `uptime_s` の基準)
    pub started: Instant,
    pub sources: AdminSources,
}

/// 本文の上限。これを超えたら 413。
const MAX_BODY: usize = 16 * 1024;
/// 本文を読み切るまでの期限(受信を始めてから、読み取り全体で)。超えたらワーカーは読むのを諦める。
const BODY_DEADLINE: Duration = Duration::from_secs(5);
/// 期限を過ぎても読み取りから戻らない読み取りスレッドの数の上限。超えたら新しい本文は 429 で断る。
const MAX_STALLED_READERS: usize = 4;
/// 起動からこの時間は再起動を受け付けない(systemd の起動制限に掛からないように)。
const RESTART_AFTER: Duration = Duration::from_secs(120);

/// パネルのスレッドが持つ、管理ワーカーへの入口。
pub(super) struct Admin {
    token: String,
    tx: Sender<Job>,
    /// ワーカーが 1 件を受け取ってから応答を終えるまで立つ(待ち行列は作らない)
    busy: Arc<AtomicBool>,
}

struct Job {
    req: Request,
    route: Route,
}

impl Admin {
    pub(super) fn token(&self) -> &str {
        &self.token
    }

    /// ワーカーに渡す。忙しい(処理中)・ワーカーが無いときは要求を返す(呼び出し側が 429 を返す)。
    /// `Request` は大きいので箱に入れて返す。
    pub(super) fn submit(&self, req: Request, route: Route) -> Result<(), Box<Request>> {
        if self
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(Box::new(req));
        }
        self.tx.send(Job { req, route }).map_err(|e| {
            self.busy.store(false, Ordering::Release);
            Box::new(e.0.req)
        })
    }
}

/// ワーカーが使うもの。
struct Ctx {
    loaded: LoadedConfig,
    started: Instant,
    sources: AdminSources,
    /// `restart`・`PUT config`・`ha/sensors` で共有する(1 秒に 5 回)
    limiter: Mutex<RateLimit>,
    /// HA センサー一覧の取得中(同時に 1 本まで)
    ha_sensors_busy: Arc<AtomicBool>,
    /// 再起動を受け付けて、終了を待っている
    restart_requested: AtomicBool,
    shared: Arc<Shared>,
    keys: Sender<PanelInput>,
    /// 本文を読み残した要求の応答と手放しを任せる(要求ごとのスレッド)
    reaper: Reaper,
    /// 動いている読み取りスレッドの数
    readers: Arc<AtomicUsize>,
}

/// 管理トークンのファイルを読む。`agents::read_token` と同じ厳しい規則: 実行ユーザーの 0600、または
/// root:実行グループの 0640。16 文字以上で 1 行。`euid` / `egid` は実行ユーザーとグループ。
fn read_admin_token(path: &str, euid: u32, egid: u32) -> Result<String, String> {
    use crate::token_file::{check_owner_and_mode, open_regular_nofollow, read_bounded};
    // 開き方と検査は T3 の token と同じ(リンクを追跡しない・開いた FD で通常ファイル・所有者・権限・8192 バイトまで)。
    // 中身の形式は従来のまま(前後の空白を落とし、16 文字以上で 1 行)。
    let (file, meta) =
        open_regular_nofollow(path).map_err(|e| format!("{path}: {}", e.message()))?;
    check_owner_and_mode(&meta, euid, egid).map_err(|e| format!("{path}: {}", e.message()))?;
    let bytes = read_bounded(&file).map_err(|e| format!("{path}: {}", e.message()))?;
    let text = String::from_utf8(bytes).map_err(|_| format!("{path}: 読めない文字がある"))?;
    let token = text.trim();
    if token.len() < 16 {
        return Err(format!("{path}: トークンが短い(16 文字以上)"));
    }
    if token.contains(['\r', '\n']) {
        return Err(format!("{path}: トークンは 1 行で書く"));
    }
    Ok(token.to_string())
}

/// `[admin]` が有効なら管理トークンを読み、管理ワーカーを起こす。管理トークンが規則を満たさない、
/// またはパネルのトークンと同じ値なら、管理ページだけを無効にして(stderr に 1 行)キオスクは動かす。
/// 戻り値: (入口、無効にした理由)。
pub(super) fn prepare(
    ctx: Option<AdminContext>,
    panel_token: &str,
    shared: &Arc<Shared>,
    keys: &Sender<PanelInput>,
    local: SocketAddr,
    reaper: &Reaper,
) -> (Option<Admin>, Option<String>) {
    let Some(ctx) = ctx.filter(|c| c.loaded.effective.admin.enabled) else {
        return (None, None);
    };
    let path = ctx.loaded.effective.admin.token_file.clone();
    let token = read_admin_token(
        &path,
        crate::agents::effective_uid(),
        crate::agents::effective_gid(),
    )
    .and_then(|t| {
        if same_secret(t.as_bytes(), panel_token.as_bytes()) {
            Err(format!("{path}: パネルのトークンと同じ値(別の値にする)"))
        } else {
            Ok(t)
        }
    });
    let token = match token {
        Ok(t) => t,
        Err(e) => {
            eprintln!("admin: 管理ページを無効にした(キオスクは動かす): {e}");
            return (None, Some(e));
        }
    };
    let (tx, rx) = channel();
    let busy = Arc::new(AtomicBool::new(false));
    let ctx = Arc::new(Ctx {
        loaded: ctx.loaded,
        started: ctx.started,
        sources: ctx.sources,
        limiter: Mutex::new(RateLimit::new(5)),
        ha_sensors_busy: Arc::new(AtomicBool::new(false)),
        restart_requested: AtomicBool::new(false),
        shared: shared.clone(),
        keys: keys.clone(),
        reaper: reaper.clone(),
        readers: Arc::new(AtomicUsize::new(0)),
    });
    let b = busy.clone();
    std::thread::Builder::new()
        .name("admin".into())
        .spawn(move || worker(rx, ctx, b))
        .expect("admin スレッドを起動できる");
    eprintln!("admin: 管理ページが有効({local})");
    (Some(Admin { token, tx, busy }), None)
}

fn worker(rx: Receiver<Job>, ctx: Arc<Ctx>, busy: Arc<AtomicBool>) {
    for job in rx {
        // 1 件の失敗(panic)でワーカーを止めない
        let r = std::panic::catch_unwind(AssertUnwindSafe(|| handle(job, &ctx)));
        if r.is_err() {
            eprintln!("admin: 処理中に panic した");
        }
        busy.store(false, Ordering::Release);
    }
}

fn handle(job: Job, ctx: &Ctx) {
    let Job { req, route } = job;
    let who = super::peer(&req);
    let (req, body) = match read_body(req, ctx) {
        Body::Done(req, body) => (req, body),
        Body::Refused(req, (code, msg)) => {
            eprintln!("admin: {who} 本文 -> {code}: {msg}");
            // 本文を読み残した接続は使い回さない。読み残しの手放しは後始末スレッドに任せる
            ctx.reaper.reply(
                req,
                error(code, &msg).with_header(Header::from_bytes("Connection", "close").unwrap()),
            );
            return;
        }
        Body::GaveUp => {
            eprintln!(
                "admin: {who} 本文 -> 408: 期限に間に合わなかった(読み取りスレッドが後で応える)"
            );
            return;
        }
    };
    // 本文を使うのは PUT config だけ
    match route {
        Route::AdminOverview => {
            let _ = req.respond(json_response(200, &overview(ctx)));
        }
        Route::AdminRestart => restart(req, ctx, &who),
        Route::AdminConfig => put_config(req, ctx, &who, &body),
        Route::AdminHaSensors => spawn_ha_sensors(req, ctx, &who),
        Route::AdminPage => {
            let resp = static_file(req.url().split('?').next().unwrap_or(""));
            let _ = req.respond(resp);
        }
        // 表に無い管理の経路
        _ => {
            let _ = req.respond(error(404, "ない"));
        }
    }
}

const INDEX_HTML: &str = include_str!("admin/index.html");
const APP_JS: &str = include_str!("admin/app.js");
const APP_CSS: &str = include_str!("admin/app.css");

/// ページに付ける CSP。インラインの script・style は許さず、自分の origin だけを許す。
const PAGE_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
                        img-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

/// 埋め込んだ静的ファイルの応答。`path` は表(`Route::of`)にある 3 つのどれか。
fn static_file(path: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    let (body, content_type) = match path {
        "/admin" => (INDEX_HTML, "text/html; charset=utf-8"),
        "/admin/app.js" => (APP_JS, "text/javascript; charset=utf-8"),
        "/admin/app.css" => (APP_CSS, "text/css; charset=utf-8"),
        _ => return error(404, "ない"),
    };
    let h = |name: &str, value: &str| Header::from_bytes(name, value).unwrap();
    Response::from_data(body.as_bytes().to_vec())
        .with_chunked_threshold(usize::MAX)
        .with_header(h("Content-Type", content_type))
        .with_header(h("Content-Security-Policy", PAGE_CSP))
        .with_header(h("X-Frame-Options", "DENY"))
        .with_header(h("Cache-Control", "no-store"))
        .with_header(h("X-Content-Type-Options", "nosniff"))
        .with_header(h("Referrer-Policy", "no-referrer"))
}

/// 本文を読んだ結果。
enum Body {
    /// 読み切った(要求は手元に戻る。本文は読み切っているので、応答しても手放しても待たない)
    Done(Request, Vec<u8>),
    /// 断る(要求は手元に戻る。呼び出し側が応答を書いて、後始末スレッドへ渡す)
    Refused(Request, HttpError),
    /// 期限までに読み切れなかった。要求は読み取りスレッドの手元に残る(そのスレッドが読み取りから
    /// 戻ったときに 408 を書く)ので、ワーカーはもう触れない
    GaveUp,
}

/// 読み取りスレッドとワーカーの受け渡し。1 回ずつ使い捨てなので、大きさの差は気にしない。
#[allow(clippy::large_enum_variant)]
enum Phase {
    Reading,
    Done(Request, Result<Vec<u8>, HttpError>),
    GaveUp,
}

struct Handoff {
    phase: Mutex<Phase>,
    changed: Condvar,
}

/// 動いている読み取りスレッドの数を数える。
struct ReaderCount(Arc<AtomicUsize>);

impl Drop for ReaderCount {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// 本文を読む(上限 16 KiB は 413、読み始めから 5 秒の絶対期限は 408)。
///
/// tiny_http が読み切っていない本文(`body_prefetched` が偽)は、相手が送るまで `read` が戻らず、
/// 戻るまで `Request` は読み取りの中に居るので、期限が来ても 408 を書けない。そこで読み取りを
/// 要求ごとの別スレッドで行い、ワーカーは期限まで待って諦める(`Body::GaveUp`)。読み取りが戻った
/// ところで、そのスレッドが 408 を書いて手放す(手放しで止まるのもそのスレッドだけ)。
fn read_body(mut req: Request, ctx: &Ctx) -> Body {
    let deadline = Instant::now() + BODY_DEADLINE;
    match req.body_length() {
        Some(0) => return Body::Done(req, Vec::new()),
        Some(n) if n > MAX_BODY => return Body::Refused(req, (413, "本文が大きすぎる".into())),
        _ => {}
    }
    if body_prefetched(&req) {
        // メモリの中にある(または空)。待たずに読める
        return match read_limited(req.as_reader(), || false) {
            Ok(body) => Body::Done(req, body),
            Err(e) => Body::Refused(req, e),
        };
    }
    if ctx.readers.fetch_add(1, Ordering::AcqRel) >= MAX_STALLED_READERS {
        ctx.readers.fetch_sub(1, Ordering::AcqRel);
        return Body::Refused(req, (429, "本文を待っている要求が多い".into()));
    }
    let count = ReaderCount(ctx.readers.clone());
    let hand = Arc::new(Handoff {
        phase: Mutex::new(Phase::Reading),
        changed: Condvar::new(),
    });
    // spawn が失敗したときに要求を取り戻せるよう、箱に入れて渡す
    let slot = Arc::new(Mutex::new(Some(req)));
    let (h, s) = (hand.clone(), slot.clone());
    let spawned = std::thread::Builder::new()
        .name("admin-body".into())
        .spawn(move || {
            let _count = count;
            let Some(mut req) = s.lock().unwrap().take() else {
                return;
            };
            let gave_up = || matches!(*h.phase.lock().unwrap(), Phase::GaveUp);
            let result = read_limited(req.as_reader(), gave_up);
            let mut phase = h.phase.lock().unwrap();
            if matches!(*phase, Phase::GaveUp) {
                // ワーカーは諦めて先へ進んだ。ここで 408 を書いて手放す(読み残しの手放しはここで待つ)
                drop(phase);
                let resp = error(408, "本文の受信が遅い")
                    .with_header(Header::from_bytes("Connection", "close").unwrap());
                let _ = req.respond(resp);
            } else {
                *phase = Phase::Done(req, result);
                h.changed.notify_one();
            }
        });
    if spawned.is_err() {
        let req = slot
            .lock()
            .unwrap()
            .take()
            .expect("起動に失敗した読み取りが要求を持っていない");
        return Body::Refused(req, (503, "読み取りスレッドを起こせない".into()));
    }
    let wait = deadline.saturating_duration_since(Instant::now());
    let phase = hand.phase.lock().unwrap();
    let (mut phase, _) = hand
        .changed
        .wait_timeout_while(phase, wait, |p| matches!(p, Phase::Reading))
        .unwrap();
    // 読み切っていれば受け取り、そうでなければ諦めたと印を付ける(以降は読み取りスレッドの持ち物)
    match std::mem::replace(&mut *phase, Phase::GaveUp) {
        Phase::Done(req, Ok(body)) => Body::Done(req, body),
        Phase::Done(req, Err(e)) => Body::Refused(req, e),
        Phase::Reading | Phase::GaveUp => Body::GaveUp,
    }
}

/// 本文を最後まで読む(上限は `MAX_BODY`)。1 回の `read` は止まりうるので、`gave_up` が真になったら
/// 次の `read` に入る前に切り上げる。
fn read_limited(reader: &mut dyn Read, gave_up: impl Fn() -> bool) -> Result<Vec<u8>, HttpError> {
    let mut body = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return Ok(body),
            Ok(n) => {
                body.extend_from_slice(&buf[..n]);
                if body.len() > MAX_BODY {
                    return Err((413, "本文が大きすぎる".into()));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err((400, format!("本文を読めない: {e}"))),
        }
        if gave_up() {
            return Err((408, "本文の受信が遅い".into()));
        }
    }
}

/// `error` / `overlay.error` に出す文字列: URL のクエリを落とし、200 文字で切る。
fn clip(s: &str) -> String {
    super::feeds::clip_error(s)
}

fn rfc3339(t: chrono::DateTime<chrono::Local>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

/// 管理ページに見せる 1 項目の定義。
struct ItemSpec {
    key: &'static str,
    section: &'static str,
    kind: &'static str,
    label: &'static str,
    note: Option<&'static str>,
    unit: Option<&'static str>,
    min: Option<f64>,
    max: Option<f64>,
    step: Option<f64>,
    options: &'static [&'static str],
    advanced: bool,
}

const fn item_spec(
    key: &'static str,
    section: &'static str,
    kind: &'static str,
    label: &'static str,
) -> ItemSpec {
    ItemSpec {
        key,
        section,
        kind,
        label,
        note: None,
        unit: None,
        min: None,
        max: None,
        step: None,
        options: &[],
        advanced: false,
    }
}

impl ItemSpec {
    const fn note(mut self, note: &'static str) -> Self {
        self.note = Some(note);
        self
    }

    const fn options(mut self, options: &'static [&'static str]) -> Self {
        self.options = options;
        self
    }

    const fn unit(mut self, unit: &'static str) -> Self {
        self.unit = Some(unit);
        self
    }

    const fn range_u64(mut self, (min, max): (u64, u64), step: f64) -> Self {
        self.min = Some(min as f64);
        self.max = Some(max as f64);
        self.step = Some(step);
        self
    }

    const fn range_u32(mut self, (min, max): (u32, u32), step: f64) -> Self {
        self.min = Some(min as f64);
        self.max = Some(max as f64);
        self.step = Some(step);
        self
    }

    const fn range_f64(mut self, (min, max): (f64, f64), step: f64) -> Self {
        self.min = Some(min);
        self.max = Some(max);
        self.step = Some(step);
        self
    }

    const fn range_f32(mut self, (min, max): (f32, f32), step: f64) -> Self {
        self.min = Some(min as f64);
        self.max = Some(max as f64);
        self.step = Some(step);
        self
    }

    const fn advanced(mut self) -> Self {
        self.advanced = true;
        self
    }
}

const CUBE_LAYOUTS: &[&str] = &["full", "third", "both"];
const VRM_SCREENS: &[&str] = &["photo", "agents"];
const VRM_REGIONS: &[&str] = &["left", "center", "right"];
const START_SCREENS: &[&str] = &[
    "status",
    "photo",
    "room",
    "aircraft",
    "agents",
    "daidai",
    "printer",
    "llm",
    "cube",
    "cube-third",
    "dirty-a",
    "dirty-b",
];
const REFRESH_SCREENS: &[&str] = &["status", "photo", "room", "aircraft"];

/// 管理ページに見せる全項目。`home_assistant.url` は表示だけ。
const ITEMS: [ItemSpec; 55] = [
    // geoframe (6)
    item_spec("geoframe.url", "geoframe", "url", "GEOFRAME の URL"),
    item_spec(
        "geoframe.photo_interval_secs",
        "geoframe",
        "int",
        "写真の切替間隔",
    )
    .unit("秒")
    .range_u64(config::GEOFRAME_PHOTO_INTERVAL_RANGE, 1.0),
    item_spec(
        "geoframe.card_secs",
        "geoframe",
        "int",
        "旅・季節カードの表示時間",
    )
    .unit("秒")
    .range_u64(config::GEOFRAME_CARD_SECS_RANGE, 1.0),
    item_spec(
        "geoframe.home_radius_km",
        "geoframe",
        "float",
        "自宅判定の半径",
    )
    .unit("km")
    .range_f64(config::GEOFRAME_HOME_RADIUS_RANGE, 1.0),
    item_spec(
        "geoframe.reconnect_min_secs",
        "geoframe",
        "int",
        "再接続の最小間隔",
    )
    .unit("秒")
    .range_u64(config::GEOFRAME_RECONNECT_RANGE, 1.0)
    .advanced(),
    item_spec(
        "geoframe.reconnect_max_secs",
        "geoframe",
        "int",
        "再接続の最大間隔",
    )
    .unit("秒")
    .range_u64(config::GEOFRAME_RECONNECT_RANGE, 1.0)
    .advanced(),
    // home_assistant (1)
    item_spec(
        "home_assistant.url",
        "home_assistant",
        "readonly",
        "Home Assistant の URL",
    )
    .note("設定ファイルでだけ変えられる"),
    // room (7)
    item_spec("room.enabled", "room", "bool", "室内の画面")
        .note("HA の url か room.forecast_area が無いと画面は出ない"),
    item_spec(
        "room.forecast_area",
        "room",
        "string",
        "天気予報の地域コード",
    )
    .note("気象庁 class10 の 6 桁コード(例: 130010)。空なら HA の自宅位置から自動判定"),
    item_spec("room.history_hours", "room", "int", "履歴グラフの範囲")
        .unit("時間")
        .range_u64(config::ROOM_HISTORY_HOURS_RANGE, 1.0),
    item_spec("room.tiles", "room", "room_tiles", "室内センサーのタイル")
        .note("最大 6 枚。HA からセンサー一覧を取得して選べます"),
    item_spec("room.poll_secs", "room", "int", "センサーの取得間隔")
        .unit("秒")
        .range_u64(config::ROOM_POLL_SECS_RANGE, 1.0)
        .advanced(),
    item_spec("room.history_minutes", "room", "int", "履歴の更新間隔")
        .unit("分")
        .range_u64(config::ROOM_HISTORY_MINUTES_RANGE, 1.0)
        .advanced(),
    item_spec("room.forecast_minutes", "room", "int", "天気予報の更新間隔")
        .unit("分")
        .range_u64(config::ROOM_FORECAST_MINUTES_RANGE, 1.0)
        .advanced(),
    // aircraft (4)
    item_spec("aircraft.enabled", "aircraft", "bool", "航空機の画面"),
    item_spec("aircraft.url", "aircraft", "url", "tar1090 の URL"),
    item_spec(
        "aircraft.radius_km",
        "aircraft",
        "float",
        "レーダー表示半径",
    )
    .unit("km")
    .range_f64(config::AIRCRAFT_RADIUS_RANGE, 1.0),
    item_spec("aircraft.poll_secs", "aircraft", "int", "機体の取得間隔")
        .unit("秒")
        .range_u64(config::AIRCRAFT_POLL_SECS_RANGE, 1.0)
        .advanced(),
    // agents (6)
    item_spec("agents.enabled", "agents", "bool", "T3(エージェント)画面"),
    item_spec("agents.url", "agents", "url", "T3(エージェント)の URL")
        .note("ホストは allowed_hosts の範囲"),
    item_spec(
        "agents.recent_hours",
        "agents",
        "int",
        "最近の活動とみなす時間",
    )
    .unit("時間")
    .range_u64(config::AGENTS_RECENT_HOURS_RANGE, 1.0),
    item_spec("agents.stale_secs", "agents", "int", "古いとみなす秒数")
        .unit("秒")
        .range_u64(config::AGENTS_STALE_SECS_RANGE, 1.0),
    item_spec("agents.poll_secs", "agents", "int", "取得間隔")
        .unit("秒")
        .range_u64(config::AGENTS_POLL_SECS_RANGE, 1.0)
        .advanced(),
    item_spec("agents.timeout_secs", "agents", "int", "通信タイムアウト")
        .unit("秒")
        .range_u64(config::AGENTS_TIMEOUT_SECS_RANGE, 1.0)
        .advanced(),
    // daidai (3)
    item_spec("daidai.enabled", "daidai", "bool", "だいだい画面"),
    item_spec(
        "daidai.video_max_fps",
        "daidai",
        "int",
        "ポーズ動画の上限 fps",
    )
    .unit("fps")
    .range_u32(config::DAIDAI_VIDEO_MAX_FPS_RANGE, 1.0),
    item_spec("daidai.poll_secs", "daidai", "int", "フィードの読込間隔")
        .unit("秒")
        .range_u64(config::DAIDAI_POLL_SECS_RANGE, 1.0)
        .advanced(),
    // llm (2)
    item_spec("llm.enabled", "llm", "bool", "ローカル LLM の画面"),
    item_spec("llm.poll_secs", "llm", "int", "状態の取得間隔")
        .unit("秒")
        .range_u64(config::LLM_POLL_SECS_RANGE, 1.0)
        .advanced(),
    // printer (3)
    item_spec("printer.enabled", "printer", "bool", "3D プリンタ画面")
        .note("有効にするには設定ファイルで printer.host の設定が必要"),
    item_spec("printer.poll_secs", "printer", "int", "状態の取得間隔")
        .unit("秒")
        .range_u64(config::PRINTER_POLL_SECS_RANGE, 1.0),
    item_spec("printer.stale_secs", "printer", "int", "古いとみなす秒数")
        .unit("秒")
        .range_u64(config::PRINTER_STALE_SECS_RANGE, 1.0),
    // cube (3)
    item_spec("cube.enabled", "cube", "bool", "キューブの画面"),
    item_spec("cube.layout", "cube", "select", "レイアウト").options(CUBE_LAYOUTS),
    item_spec("cube.fps", "cube", "int", "上限 fps")
        .unit("fps")
        .range_u32(config::CUBE_FPS_RANGE, 1.0)
        .note("0 は上限なし(vsync のみ)"),
    // vrm (4)
    item_spec("vrm.enabled", "vrm", "bool", "VRM の画面")
        .note("有効にするには設定ファイルに vrm.model と、1 つ以上の vrm.screens が要る"),
    item_spec("vrm.screens", "vrm", "multi_select", "表示する画面").options(VRM_SCREENS),
    item_spec("vrm.region", "vrm", "select", "表示位置").options(VRM_REGIONS),
    item_spec("vrm.fps", "vrm", "int", "上限 fps")
        .unit("fps")
        .range_u32(config::VRM_FPS_RANGE, 1.0),
    // rotation (3)
    item_spec("rotation.enabled", "rotation", "bool", "自動巡回")
        .note("有効にすると ui.start_screen より最初の手順が優先される"),
    item_spec(
        "rotation.pause_after_input_secs",
        "rotation",
        "int",
        "操作後に一時停止する時間",
    )
    .unit("秒")
    .range_u64(config::ROTATION_PAUSE_RANGE, 1.0),
    item_spec(
        "rotation.steps",
        "rotation",
        "rotation_steps",
        "巡回ステップ",
    )
    .note("最大 64 件。無効な画面の手順は実行時にスキップされる"),
    // ui (3)
    item_spec("ui.start_screen", "ui", "select", "起動時の画面").options(START_SCREENS),
    item_spec("ui.refresh_minutes", "ui", "int", "焼き付き対策の間隔")
        .unit("分")
        .range_u64(config::UI_REFRESH_MINUTES_RANGE, 1.0)
        .note("0 なら焼き付き対策を行わない"),
    item_spec(
        "ui.refresh_screens",
        "ui",
        "multi_select",
        "焼き付き対策の対象画面",
    )
    .options(REFRESH_SCREENS),
    // alerts (6)
    item_spec("alerts.quake", "alerts", "bool", "地震アラート"),
    item_spec("alerts.disaster", "alerts", "bool", "災害アラート"),
    item_spec(
        "alerts.disaster_radius_km",
        "alerts",
        "float",
        "災害アラートの半径",
    )
    .unit("km")
    .range_f64(config::ALERTS_RADIUS_RANGE, 1.0),
    item_spec("alerts.show_minutes", "alerts", "int", "表示を続ける時間")
        .unit("分")
        .range_u64(config::ALERTS_SHOW_MINUTES_RANGE, 1.0),
    item_spec(
        "alerts.quake_poll_secs",
        "alerts",
        "int",
        "地震情報の取得間隔",
    )
    .unit("秒")
    .range_u64(config::ALERTS_QUAKE_POLL_RANGE, 1.0)
    .advanced(),
    item_spec(
        "alerts.disaster_poll_secs",
        "alerts",
        "int",
        "警報の取得間隔",
    )
    .unit("秒")
    .range_u64(config::ALERTS_DISASTER_POLL_RANGE, 1.0)
    .advanced(),
    // screen_power (3)
    item_spec(
        "screen_power.idle_minutes",
        "screen_power",
        "int",
        "不在で消灯するまでの時間",
    )
    .unit("分")
    .range_u64(config::SCREEN_POWER_IDLE_RANGE, 1.0),
    item_spec(
        "screen_power.override_decay_minutes",
        "screen_power",
        "int",
        "HA 切断時に自動へ戻す時間",
    )
    .unit("分")
    .range_u64(config::SCREEN_POWER_DECAY_RANGE, 1.0),
    item_spec(
        "screen_power.poll_secs",
        "screen_power",
        "int",
        "HA への問い合わせ間隔",
    )
    .unit("秒")
    .range_u64(config::SCREEN_POWER_POLL_RANGE, 1.0)
    .advanced(),
    // power (1)
    item_spec("power.price_per_kwh", "power", "float", "電気代の単価")
        .unit("円/kWh")
        .range_f32(config::POWER_PRICE_RANGE, 0.1)
        .note("0 なら電気代を表示しない"),
];

fn json_f32(v: f32) -> Value {
    if !v.is_finite() {
        return Value::Null;
    }
    let clean = format!("{v}").parse::<f64>().unwrap_or(v as f64);
    json!(clean)
}

fn config_item_value(cfg: &Config, key: &str) -> Value {
    match key {
        "geoframe.url" => json!(cfg.geoframe.url),
        "geoframe.photo_interval_secs" => json!(cfg.geoframe.photo_interval_secs),
        "geoframe.card_secs" => json!(cfg.geoframe.card_secs),
        "geoframe.home_radius_km" => json!(cfg.geoframe.home_radius_km),
        "geoframe.reconnect_min_secs" => json!(cfg.geoframe.reconnect_min_secs),
        "geoframe.reconnect_max_secs" => json!(cfg.geoframe.reconnect_max_secs),
        "home_assistant.url" => json!(cfg.home_assistant.url),
        "room.enabled" => json!(cfg.room.enabled),
        "room.forecast_area" => json!(cfg.room.forecast_area),
        "room.history_hours" => json!(cfg.room.history_hours),
        "room.tiles" => serde_json::to_value(&cfg.room.tiles).unwrap_or_else(|_| json!([])),
        "room.poll_secs" => json!(cfg.room.poll_secs),
        "room.history_minutes" => json!(cfg.room.history_minutes),
        "room.forecast_minutes" => json!(cfg.room.forecast_minutes),
        "aircraft.enabled" => json!(cfg.aircraft.enabled),
        "aircraft.url" => json!(cfg.aircraft.url),
        "aircraft.radius_km" => json!(cfg.aircraft.radius_km),
        "aircraft.poll_secs" => json!(cfg.aircraft.poll_secs),
        "agents.enabled" => json!(cfg.agents.enabled),
        "agents.url" => json!(cfg.agents.url),
        "agents.recent_hours" => json!(cfg.agents.recent_hours),
        "agents.stale_secs" => json!(cfg.agents.stale_secs),
        "agents.poll_secs" => json!(cfg.agents.poll_secs),
        "agents.timeout_secs" => json!(cfg.agents.timeout_secs),
        "daidai.enabled" => json!(cfg.daidai.enabled),
        "daidai.video_max_fps" => json!(cfg.daidai.video_max_fps),
        "daidai.poll_secs" => json!(cfg.daidai.poll_secs),
        "llm.enabled" => json!(cfg.llm.enabled),
        "llm.poll_secs" => json!(cfg.llm.poll_secs),
        "printer.enabled" => json!(cfg.printer.enabled),
        "printer.poll_secs" => json!(cfg.printer.poll_secs),
        "printer.stale_secs" => json!(cfg.printer.stale_secs),
        "cube.enabled" => json!(cfg.cube.enabled),
        "cube.layout" => json!(cfg.cube.layout),
        "cube.fps" => json!(cfg.cube.fps),
        "vrm.enabled" => json!(cfg.vrm.enabled),
        "vrm.screens" => json!(cfg.vrm.screens),
        "vrm.region" => json!(cfg.vrm.region),
        "vrm.fps" => json!(cfg.vrm.fps),
        "rotation.enabled" => json!(cfg.rotation.enabled),
        "rotation.pause_after_input_secs" => json!(cfg.rotation.pause_after_input_secs),
        "rotation.steps" => serde_json::to_value(&cfg.rotation.steps).unwrap_or_else(|_| json!([])),
        "ui.start_screen" => json!(cfg.ui.start_screen),
        "ui.refresh_minutes" => json!(cfg.ui.refresh_minutes),
        "ui.refresh_screens" => json!(cfg.ui.refresh_screens),
        "alerts.quake" => json!(cfg.alerts.quake),
        "alerts.disaster" => json!(cfg.alerts.disaster),
        "alerts.disaster_radius_km" => json!(cfg.alerts.disaster_radius_km),
        "alerts.show_minutes" => json!(cfg.alerts.show_minutes),
        "alerts.quake_poll_secs" => json!(cfg.alerts.quake_poll_secs),
        "alerts.disaster_poll_secs" => json!(cfg.alerts.disaster_poll_secs),
        "screen_power.idle_minutes" => json!(cfg.screen_power.idle_minutes),
        "screen_power.override_decay_minutes" => json!(cfg.screen_power.override_decay_minutes),
        "screen_power.poll_secs" => json!(cfg.screen_power.poll_secs),
        "power.price_per_kwh" => json_f32(cfg.power.price_per_kwh),
        _ => Value::Null,
    }
}

fn overlay_item_value(ov: &Overlay, key: &str) -> Value {
    match key {
        "geoframe.url" => json!(ov.geoframe.url),
        "geoframe.photo_interval_secs" => json!(ov.geoframe.photo_interval_secs),
        "geoframe.card_secs" => json!(ov.geoframe.card_secs),
        "geoframe.home_radius_km" => json!(ov.geoframe.home_radius_km),
        "geoframe.reconnect_min_secs" => json!(ov.geoframe.reconnect_min_secs),
        "geoframe.reconnect_max_secs" => json!(ov.geoframe.reconnect_max_secs),
        "room.enabled" => json!(ov.room.enabled),
        "room.forecast_area" => json!(ov.room.forecast_area),
        "room.history_hours" => json!(ov.room.history_hours),
        "room.tiles" => ov
            .room
            .tiles
            .as_ref()
            .and_then(|t| serde_json::to_value(t).ok())
            .unwrap_or(Value::Null),
        "room.poll_secs" => json!(ov.room.poll_secs),
        "room.history_minutes" => json!(ov.room.history_minutes),
        "room.forecast_minutes" => json!(ov.room.forecast_minutes),
        "aircraft.enabled" => json!(ov.aircraft.enabled),
        "aircraft.url" => json!(ov.aircraft.url),
        "aircraft.radius_km" => json!(ov.aircraft.radius_km),
        "aircraft.poll_secs" => json!(ov.aircraft.poll_secs),
        "agents.enabled" => json!(ov.agents.enabled),
        "agents.url" => json!(ov.agents.url),
        "agents.recent_hours" => json!(ov.agents.recent_hours),
        "agents.stale_secs" => json!(ov.agents.stale_secs),
        "agents.poll_secs" => json!(ov.agents.poll_secs),
        "agents.timeout_secs" => json!(ov.agents.timeout_secs),
        "daidai.enabled" => json!(ov.daidai.enabled),
        "daidai.video_max_fps" => json!(ov.daidai.video_max_fps),
        "daidai.poll_secs" => json!(ov.daidai.poll_secs),
        "llm.enabled" => json!(ov.llm.enabled),
        "llm.poll_secs" => json!(ov.llm.poll_secs),
        "printer.enabled" => json!(ov.printer.enabled),
        "printer.poll_secs" => json!(ov.printer.poll_secs),
        "printer.stale_secs" => json!(ov.printer.stale_secs),
        "cube.enabled" => json!(ov.cube.enabled),
        "cube.layout" => json!(ov.cube.layout),
        "cube.fps" => json!(ov.cube.fps),
        "vrm.enabled" => json!(ov.vrm.enabled),
        "vrm.screens" => json!(ov.vrm.screens),
        "vrm.region" => json!(ov.vrm.region),
        "vrm.fps" => json!(ov.vrm.fps),
        "rotation.enabled" => json!(ov.rotation.enabled),
        "rotation.pause_after_input_secs" => json!(ov.rotation.pause_after_input_secs),
        "rotation.steps" => ov
            .rotation
            .steps
            .as_ref()
            .and_then(|s| serde_json::to_value(s).ok())
            .unwrap_or(Value::Null),
        "ui.start_screen" => json!(ov.ui.start_screen),
        "ui.refresh_minutes" => json!(ov.ui.refresh_minutes),
        "ui.refresh_screens" => json!(ov.ui.refresh_screens),
        "alerts.quake" => json!(ov.alerts.quake),
        "alerts.disaster" => json!(ov.alerts.disaster),
        "alerts.disaster_radius_km" => json!(ov.alerts.disaster_radius_km),
        "alerts.show_minutes" => json!(ov.alerts.show_minutes),
        "alerts.quake_poll_secs" => json!(ov.alerts.quake_poll_secs),
        "alerts.disaster_poll_secs" => json!(ov.alerts.disaster_poll_secs),
        "screen_power.idle_minutes" => json!(ov.screen_power.idle_minutes),
        "screen_power.override_decay_minutes" => json!(ov.screen_power.override_decay_minutes),
        "screen_power.poll_secs" => json!(ov.screen_power.poll_secs),
        "power.price_per_kwh" => ov.power.price_per_kwh.map(json_f32).unwrap_or(Value::Null),
        _ => Value::Null,
    }
}

fn config_item_eq(key: &str, a: &Config, b: &Config) -> bool {
    match key {
        "geoframe.url" => a.geoframe.url == b.geoframe.url,
        "geoframe.photo_interval_secs" => {
            a.geoframe.photo_interval_secs == b.geoframe.photo_interval_secs
        }
        "geoframe.card_secs" => a.geoframe.card_secs == b.geoframe.card_secs,
        "geoframe.home_radius_km" => a.geoframe.home_radius_km == b.geoframe.home_radius_km,
        "geoframe.reconnect_min_secs" => {
            a.geoframe.reconnect_min_secs == b.geoframe.reconnect_min_secs
        }
        "geoframe.reconnect_max_secs" => {
            a.geoframe.reconnect_max_secs == b.geoframe.reconnect_max_secs
        }
        "home_assistant.url" => a.home_assistant.url == b.home_assistant.url,
        "room.enabled" => a.room.enabled == b.room.enabled,
        "room.forecast_area" => a.room.forecast_area == b.room.forecast_area,
        "room.history_hours" => a.room.history_hours == b.room.history_hours,
        "room.tiles" => a.room.tiles == b.room.tiles,
        "room.poll_secs" => a.room.poll_secs == b.room.poll_secs,
        "room.history_minutes" => a.room.history_minutes == b.room.history_minutes,
        "room.forecast_minutes" => a.room.forecast_minutes == b.room.forecast_minutes,
        "aircraft.enabled" => a.aircraft.enabled == b.aircraft.enabled,
        "aircraft.url" => a.aircraft.url == b.aircraft.url,
        "aircraft.radius_km" => a.aircraft.radius_km == b.aircraft.radius_km,
        "aircraft.poll_secs" => a.aircraft.poll_secs == b.aircraft.poll_secs,
        "agents.enabled" => a.agents.enabled == b.agents.enabled,
        "agents.url" => a.agents.url == b.agents.url,
        "agents.recent_hours" => a.agents.recent_hours == b.agents.recent_hours,
        "agents.stale_secs" => a.agents.stale_secs == b.agents.stale_secs,
        "agents.poll_secs" => a.agents.poll_secs == b.agents.poll_secs,
        "agents.timeout_secs" => a.agents.timeout_secs == b.agents.timeout_secs,
        "daidai.enabled" => a.daidai.enabled == b.daidai.enabled,
        "daidai.video_max_fps" => a.daidai.video_max_fps == b.daidai.video_max_fps,
        "daidai.poll_secs" => a.daidai.poll_secs == b.daidai.poll_secs,
        "llm.enabled" => a.llm.enabled == b.llm.enabled,
        "llm.poll_secs" => a.llm.poll_secs == b.llm.poll_secs,
        "printer.enabled" => a.printer.enabled == b.printer.enabled,
        "printer.poll_secs" => a.printer.poll_secs == b.printer.poll_secs,
        "printer.stale_secs" => a.printer.stale_secs == b.printer.stale_secs,
        "cube.enabled" => a.cube.enabled == b.cube.enabled,
        "cube.layout" => a.cube.layout == b.cube.layout,
        "cube.fps" => a.cube.fps == b.cube.fps,
        "vrm.enabled" => a.vrm.enabled == b.vrm.enabled,
        "vrm.screens" => a.vrm.screens == b.vrm.screens,
        "vrm.region" => a.vrm.region == b.vrm.region,
        "vrm.fps" => a.vrm.fps == b.vrm.fps,
        "rotation.enabled" => a.rotation.enabled == b.rotation.enabled,
        "rotation.pause_after_input_secs" => {
            a.rotation.pause_after_input_secs == b.rotation.pause_after_input_secs
        }
        "rotation.steps" => a.rotation.steps == b.rotation.steps,
        "ui.start_screen" => a.ui.start_screen == b.ui.start_screen,
        "ui.refresh_minutes" => a.ui.refresh_minutes == b.ui.refresh_minutes,
        "ui.refresh_screens" => a.ui.refresh_screens == b.ui.refresh_screens,
        "alerts.quake" => a.alerts.quake == b.alerts.quake,
        "alerts.disaster" => a.alerts.disaster == b.alerts.disaster,
        "alerts.disaster_radius_km" => a.alerts.disaster_radius_km == b.alerts.disaster_radius_km,
        "alerts.show_minutes" => a.alerts.show_minutes == b.alerts.show_minutes,
        "alerts.quake_poll_secs" => a.alerts.quake_poll_secs == b.alerts.quake_poll_secs,
        "alerts.disaster_poll_secs" => a.alerts.disaster_poll_secs == b.alerts.disaster_poll_secs,
        "screen_power.idle_minutes" => a.screen_power.idle_minutes == b.screen_power.idle_minutes,
        "screen_power.override_decay_minutes" => {
            a.screen_power.override_decay_minutes == b.screen_power.override_decay_minutes
        }
        "screen_power.poll_secs" => a.screen_power.poll_secs == b.screen_power.poll_secs,
        "power.price_per_kwh" => a.power.price_per_kwh == b.power.price_per_kwh,
        _ => true,
    }
}

/// Home Assistant から取得するセンサー一覧の上限。
const MAX_HA_SENSORS: usize = 500;
/// HA への問い合わせの上限時間。
const HA_SENSORS_TIMEOUT: Duration = Duration::from_secs(5);
/// HA `/api/states` 応答の読み取り上限。
const MAX_HA_STATES_BYTES: u64 = 16 * 1024 * 1024;

/// 制御文字・双方向制御文字・幅のない文字を取り除き、最大文字数で切る。
fn clean_ha_text(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut truncated = false;
    for ch in s.chars() {
        if ch.is_control()
            || matches!(
                ch,
                '\u{061C}'
                    | '\u{200B}'..='\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2060}'..='\u{206F}'
                    | '\u{FEFF}'
                    | '\u{FFF9}'..='\u{FFFB}'
            )
        {
            continue;
        }
        if count >= max_chars {
            truncated = true;
            break;
        }
        out.push(ch);
        count += 1;
    }
    let trimmed = out.trim().to_string();
    if truncated {
        format!("{trimmed}…")
    } else {
        trimmed
    }
}

fn ha_sensor_priority(device_class: Option<&str>) -> u8 {
    match device_class {
        Some("temperature") => 0,
        Some("humidity") => 1,
        Some("carbon_dioxide") => 2,
        Some("atmospheric_pressure") => 3,
        Some("pressure") => 4,
        Some("pm25") => 5,
        Some("volatile_organic_compounds") => 6,
        Some("illuminance") => 7,
        Some("power") => 8,
        Some("energy") => 9,
        _ => 50,
    }
}

/// Home Assistant `/api/states` の JSON から `sensor.*` の安全な要約だけを取り出す。
/// 戻り値: (最大 500 件に並べ替えて切った一覧、該当センサーの総数)。
fn extract_ha_sensors(doc: &Value) -> (Vec<Value>, usize) {
    let Some(items) = doc.as_array() else {
        return (Vec::new(), 0);
    };
    struct Row {
        numeric: bool,
        priority: u8,
        sort_name: String,
        entity_id: String,
        value: Value,
    }
    let mut rows = Vec::new();
    for entry in items {
        let Some(entity_id) = entry.get("entity_id").and_then(Value::as_str) else {
            continue;
        };
        if !entity_id.starts_with("sensor.") || !config::is_valid_ha_entity_id(entity_id) {
            continue;
        }
        let attrs = entry.get("attributes").and_then(Value::as_object);
        let raw_friendly = attrs
            .and_then(|a| a.get("friendly_name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let cleaned_friendly = clean_ha_text(raw_friendly, 80);
        let friendly_name = if cleaned_friendly.is_empty() {
            entity_id.to_string()
        } else {
            cleaned_friendly
        };
        let unit = attrs
            .and_then(|a| a.get("unit_of_measurement"))
            .and_then(Value::as_str)
            .map(|u| clean_ha_text(u, 24))
            .unwrap_or_default();
        let device_class = attrs
            .and_then(|a| a.get("device_class"))
            .and_then(Value::as_str)
            .map(|d| clean_ha_text(d, 32))
            .filter(|d| !d.is_empty());
        let raw_state = entry
            .get("state")
            .and_then(Value::as_str)
            .map(|s| clean_ha_text(s, 32))
            .unwrap_or_default();
        let numeric = raw_state.trim().parse::<f64>().is_ok_and(f64::is_finite);
        // 非数値の state には SSID・住所・予定名など個人情報が入り得るため、unavailable / unknown 以外は伏せる
        let state: Value = if numeric {
            Value::String(raw_state)
        } else if raw_state.eq_ignore_ascii_case("unavailable") {
            Value::String("unavailable".into())
        } else if raw_state.eq_ignore_ascii_case("unknown") {
            Value::String("unknown".into())
        } else {
            Value::Null
        };
        let priority = ha_sensor_priority(device_class.as_deref());
        let sort_name = friendly_name.to_lowercase();
        rows.push(Row {
            numeric,
            priority,
            sort_name,
            entity_id: entity_id.to_string(),
            value: json!({
                "entity_id": entity_id,
                "friendly_name": friendly_name,
                "state": state,
                "unit": unit,
                "device_class": device_class,
                "numeric": numeric,
            }),
        });
    }
    let total = rows.len();
    rows.sort_by(|a, b| {
        b.numeric
            .cmp(&a.numeric)
            .then_with(|| a.priority.cmp(&b.priority))
            .then_with(|| a.sort_name.cmp(&b.sort_name))
            .then_with(|| a.entity_id.cmp(&b.entity_id))
    });
    rows.truncate(MAX_HA_SENSORS);
    (rows.into_iter().map(|r| r.value).collect(), total)
}

struct BusyGuard(Arc<AtomicBool>);

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Home Assistant の `GET /api/states` を読み取り専用で呼び、`sensor.*` 一覧を返す。
/// 管理ワーカーを塞がないよう別スレッド(同時に 1 本まで)で実行する。リダイレクトは追わない。
fn spawn_ha_sensors(req: Request, ctx: &Ctx, who: &str) {
    if !ctx.limiter.lock().unwrap().allow(Instant::now()) {
        let _ = req.respond(json_response(
            429,
            &json!({"error": "操作が速すぎる", "retry_after_s": 1}),
        ));
        return;
    }
    if ctx
        .ha_sensors_busy
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        let _ = req.respond(json_response(
            429,
            &json!({"error": "HA センサー一覧を取得中", "retry_after_s": 1}),
        ));
        return;
    }
    let guard = BusyGuard(ctx.ha_sensors_busy.clone());
    let url = ctx.loaded.effective.home_assistant.url.clone();
    let token_file = ctx.loaded.effective.home_assistant.token_file.clone();
    let who = who.to_string();
    let slot = Arc::new(Mutex::new(Some(req)));
    let s = slot.clone();
    let spawned = std::thread::Builder::new()
        .name("admin-ha-sensors".into())
        .spawn(move || {
            let guard = guard;
            let Some(req) = s.lock().unwrap().take() else {
                return;
            };
            let (code, body, count) = fetch_ha_sensors(&url, &token_file);
            // 受信の遅いクライアントへの送信中に次の取得を 429 で塞がないよう、送信前に枠を返す
            drop(guard);
            eprintln!("admin: {who} ha/sensors -> {code} ({count} 件)");
            let _ = req.respond(json_response(code, &body));
        });
    if spawned.is_err() {
        let req = slot
            .lock()
            .unwrap()
            .take()
            .expect("起動に失敗した HA センサー取得が要求を持っていない");
        let _ = req.respond(error(503, "取得スレッドを起こせない"));
    }
}

fn fetch_ha_sensors(base_url: &str, token_file: &str) -> (u16, Value, usize) {
    if base_url.is_empty() {
        return (200, json!({"configured": false, "sensors": []}), 0);
    }
    let token = match crate::screen_power::read_token(token_file) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("admin: Home Assistant のトークンを読めない: {e}");
            return (
                502,
                json!({"error": "Home Assistant のトークンを読めない"}),
                0,
            );
        }
    };
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(HA_SENSORS_TIMEOUT))
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .into();
    let target = format!("{}/api/states", base_url.trim_end_matches('/'));
    let mut resp = match agent
        .get(&target)
        .header("Authorization", &format!("Bearer {token}"))
        .call()
    {
        Ok(r) => r,
        Err(e) => {
            return (
                502,
                json!({"error": clip(&format!("Home Assistant に接続できない: {e}"))}),
                0,
            );
        }
    };
    let status = resp.status().as_u16();
    if (300..400).contains(&status) {
        return (
            502,
            json!({"error": "Home Assistant がリダイレクトを返した(追跡しない)"}),
            0,
        );
    }
    if status != 200 {
        return (
            502,
            json!({"error": format!("Home Assistant が HTTP {status} を返した")}),
            0,
        );
    }
    let text = match resp
        .body_mut()
        .with_config()
        .limit(MAX_HA_STATES_BYTES)
        .read_to_string()
    {
        Ok(t) => t,
        Err(e) => {
            return (
                502,
                json!({"error": clip(&format!("Home Assistant の応答を読めない: {e}"))}),
                0,
            );
        }
    };
    let doc: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => {
            return (
                502,
                json!({"error": "Home Assistant の応答が JSON ではない"}),
                0,
            );
        }
    };
    let (sensors, total) = extract_ha_sensors(&doc);
    let shown = sensors.len();
    (
        200,
        json!({
            "configured": true,
            "sensors": sensors,
            "total": total,
            "truncated": total > MAX_HA_SENSORS,
        }),
        shown,
    )
}

/// 今の上書きファイル。(存在するか、世代、読めた内容)。読めない・TOML として読めないときの内容は None。
fn read_overlay_file(path: &Path) -> (bool, String, Option<Overlay>) {
    match std::fs::read(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (false, "none".into(), None),
        Err(_) => (true, "none".into(), None),
        Ok(bytes) => {
            let parsed = std::str::from_utf8(&bytes)
                .ok()
                .and_then(|t| toml::from_str::<Overlay>(t).ok());
            (true, overlay_generation(&bytes), parsed)
        }
    }
}

/// 起動時に上書きを外した(`boot_failed`)のと同じ世代の上書きが、まだ残っているか。
fn boot_failed_same_generation(report: &config::OverlayReport, current: &str) -> bool {
    report.error_kind == Some(OverlayErrorKind::BootFailed)
        && current
            == report
                .boot_failed_generation
                .as_deref()
                .unwrap_or(&report.generation)
}

fn retry_after_s(started: Instant) -> u64 {
    let left = RESTART_AFTER.saturating_sub(started.elapsed());
    left.as_secs() + u64::from(left.subsec_nanos() > 0)
}

/// overview の `tokens`。HA・パネル・管理ページと、T3 の接続ごとの token_file(`primary` と `extra_servers`)を
/// `check_token_file` / `check_agent_token_file` で調べる。値は返さない。
/// 各要素は id・label・path・state・modified_at(更新が止まっていないかを見る目安。ファイルが無ければ null)。
/// 追加先の接続は、`agents.rotation_state_dir` に配送役の結果があれば `rotation`(`panel/rotation.rs`)も付く。
/// T3 の id は取得元(feeds)と同じ(`agents` と `agents:<id>`)。
fn token_reports(cfg: &Config) -> Vec<Value> {
    let (uid, gid) = (
        crate::agents::effective_uid(),
        crate::agents::effective_gid(),
    );
    let report = |id: &str, label: &str, path: &str, state: TokenState, link: bool| {
        // リンクを追跡しない T3 の token は、リンク自体の時刻を見る
        let modified = if link {
            std::fs::symlink_metadata(path)
        } else {
            std::fs::metadata(path)
        }
        .and_then(|m| m.modified())
        .ok()
        .map(|t| rfc3339(t.into()));
        json!({"id": id, "label": label, "path": path, "state": state, "modified_at": modified})
    };
    let now = std::time::SystemTime::now();
    let mut out = Vec::new();
    // 取得が有効かどうかとは別に、ファイルそのものの状態を出す
    out.push({
        let path = &cfg.home_assistant.token_file;
        let state = super::feeds::check_token_file(path, uid, gid);
        report("home_assistant", "Home Assistant", path, state, false)
    });
    for server in cfg.agents.servers() {
        let (id, label) = super::feeds::agent_identity(&server.id, &server.label);
        let state = super::feeds::check_agent_token_file(&server.token_file, uid, gid);
        let mut row = report(&id, &label, &server.token_file, state, true);
        // 追加先だけ: 配送役の結果(token が正常でも、更新が失敗していれば接続別に出す)。未設定・ファイルなしは出さない
        if server.id != crate::config::PRIMARY_SERVER_ID
            && let Some(rotation) =
                super::rotation::report(&cfg.agents.rotation_state_dir, &server.id, uid, now)
        {
            row["rotation"] = rotation;
        }
        out.push(row);
    }
    for (id, label, path) in [
        ("panel", "操作パネル", &cfg.panel.token_file),
        ("admin", "管理ページ", &cfg.admin.token_file),
    ] {
        let state = super::feeds::check_token_file(path, uid, gid);
        out.push(report(id, label, path, state, false));
    }
    out
}

/// `GET /api/v1/admin/overview` の本文。
fn overview(ctx: &Ctx) -> Value {
    let startup = &ctx.loaded.report;
    let (exists, generation, overlay) = read_overlay_file(&startup.path);
    // 次回起動の値: 今の設定ファイルを読み直し、今の上書きを起動時と同じ規則で重ねる
    let reloaded = Config::reload_with_overlay(ctx.loaded.base_path.as_deref());
    let (next, allowed_hosts, mut error, mut error_kind) = match &reloaded {
        Ok(l) => (
            Some(&l.effective),
            l.base.admin.allowed_hosts.clone(),
            l.report.error.clone(),
            l.report.error_kind,
        ),
        Err(e) => (
            None,
            ctx.loaded.base.admin.allowed_hosts.clone(),
            Some(format!("設定ファイルが読めない: {e}")),
            None,
        ),
    };
    // 起動で外した上書きと同じ世代のままなら、読み直しでは分からない(印は起動時に消した)ので起動時の理由を出す
    let boot_failed = boot_failed_same_generation(startup, &generation);
    if boot_failed {
        error = startup.error.clone();
        error_kind = startup.error_kind;
    }
    let file_cfg = reloaded
        .as_ref()
        .map(|l| &l.base)
        .unwrap_or(&ctx.loaded.base);
    let ctx_cfg = reloaded
        .as_ref()
        .map(|l| &l.effective)
        .unwrap_or(&ctx.loaded.effective);
    let mut pending_restart = false;
    let items: Vec<Value> = ITEMS
        .iter()
        .map(|spec| {
            let eff_val = config_item_value(&ctx.loaded.effective, spec.key);
            let next_val = next.map(|c| {
                if !config_item_eq(spec.key, &ctx.loaded.effective, c) {
                    pending_restart = true;
                }
                config_item_value(c, spec.key)
            });
            let ov_val = overlay
                .as_ref()
                .map(|o| overlay_item_value(o, spec.key))
                .unwrap_or(Value::Null);
            let options = if spec.options.is_empty() {
                Value::Null
            } else {
                json!(spec.options)
            };
            json!({
                "key": spec.key,
                "section": spec.section,
                "kind": spec.kind,
                "label": spec.label,
                "effective": eff_val,
                "file": config_item_value(file_cfg, spec.key),
                "overlay": ov_val,
                "next": next_val,
                "note": spec.note,
                "unit": spec.unit,
                "min": spec.min,
                "max": spec.max,
                "step": spec.step,
                "options": options,
                "advanced": spec.advanced,
            })
        })
        .collect();
    let extra_agent_servers: Vec<Value> = ctx_cfg
        .agents
        .extra_servers
        .iter()
        .map(|s| {
            json!({
                "id": s.id,
                "label": s.label.as_deref().unwrap_or(&s.id),
                "url": s.url,
            })
        })
        .collect();
    let context = json!({
        "home_assistant_configured": !ctx_cfg.home_assistant.url.is_empty(),
        "screen_power_presence_configured": !ctx_cfg.screen_power.presence_entity.is_empty(),
        "screen_power_mode_configured": !ctx_cfg.screen_power.mode_entity.is_empty(),
        "printer_host_configured": !ctx_cfg.printer.host.is_empty(),
        "printer_camera": if ctx_cfg.printer.camera == "auto" { "auto" } else { "off" },
        "vrm_model_configured": !ctx_cfg.vrm.model.is_empty(),
        "extra_agent_servers": extra_agent_servers,
    });
    let screen = ctx
        .shared
        .state
        .lock()
        .unwrap()
        .view
        .as_ref()
        .and_then(|v| {
            v.screens
                .get(v.current)
                .map(|s| json!({"id": s.id, "title": s.title}))
        });
    let modified_at = ctx
        .loaded
        .base_path
        .as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .and_then(|m| m.modified().ok())
        .map(|t| rfc3339(t.into()));
    let retry = retry_after_s(ctx.started);
    let requested = ctx.restart_requested.load(Ordering::Acquire);
    json!({
        "schema_version": 1,
        "host": ctx.shared.host,
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_s": ctx.started.elapsed().as_secs(),
        "screen": screen,
        "config_file": {
            "path": ctx.loaded.base_path.as_ref().map(|p| p.display().to_string()),
            "modified_at": modified_at,
        },
        "overlay": {
            "path": startup.path.display().to_string(),
            "exists": exists,
            "generation": generation,
            "error": error.as_deref().map(clip),
            "error_kind": error_kind,
            "pending_restart": pending_restart,
        },
        "allowed_hosts": allowed_hosts,
        "context": context,
        "items": items,
        "feeds": ctx.sources.feeds(),
        "tokens": token_reports(&ctx.loaded.effective),
        "restart": {
            "allowed": retry == 0 && !requested && !boot_failed,
            "retry_after_s": retry,
            "requested": requested,
        },
        "generated_at": rfc3339(chrono::Local::now()),
    })
}

/// `POST /api/v1/admin/restart`。受け付けたら 202 を返してから実行ループに `Restart` を送る。
fn restart(req: Request, ctx: &Ctx, who: &str) {
    let (code, body) = restart_decision(ctx);
    eprintln!("admin: {who} restart -> {code}");
    let accepted = code == 202;
    let _ = req.respond(json_response(code, &body));
    if accepted {
        // 応答を返してから終了させる(先に終わると 202 が届かない)
        let _ = ctx.keys.send(PanelInput::Restart);
    }
}

fn restart_decision(ctx: &Ctx) -> (u16, Value) {
    if !ctx.limiter.lock().unwrap().allow(Instant::now()) {
        return (429, json!({"error": "操作が速すぎる", "retry_after_s": 1}));
    }
    if ctx.shared.state.lock().unwrap().view.is_none() {
        return (503, json!({"error": "起動中"}));
    }
    if ctx.restart_requested.load(Ordering::Acquire) {
        return (
            429,
            json!({"error": "再起動を受け付け済み(終了を待っている)", "retry_after_s": 1}),
        );
    }
    let startup = &ctx.loaded.report;
    let (_, generation, _) = read_overlay_file(&startup.path);
    if boot_failed_same_generation(startup, &generation) {
        return (
            409,
            json!({"error": "起動に失敗した上書きのまま。保存して世代を変えてから"}),
        );
    }
    let retry = retry_after_s(ctx.started);
    if retry > 0 {
        return (
            429,
            json!({
                "error": format!("起動から {} 秒たつまで再起動できない", RESTART_AFTER.as_secs()),
                "retry_after_s": retry,
            }),
        );
    }
    if ctx
        .restart_requested
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return (
            429,
            json!({"error": "再起動を受け付け済み(終了を待っている)", "retry_after_s": 1}),
        );
    }
    // 次の起動で上書きを外させないよう、印は先に消す(終了処理でも消すが、受け付けた時点で確実にする)
    if !startup.applied.is_empty() {
        remove_boot_marker(&config::boot_marker_dir(&startup.path));
    }
    (202, json!({"restart_in_s": 1}))
}

/// 上書きの文字列の長さの上限(バイト)。
const MAX_VALUE_BYTES: usize = 2048;

/// `PUT /api/v1/admin/config` の本文。外側の知らないキーも 400。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PutConfig {
    generation: String,
    overlay: Overlay,
}

/// 本文の `overlay` は JSON のオブジェクトで、その中の各テーブルもオブジェクトでなければならない。
/// serde は構造体を配列からも読む(`[]` や `[true, \"…\"]`)ので、読む前に形を確かめる。
fn overlay_shape_ok(body: &Value) -> bool {
    body.get("overlay")
        .and_then(Value::as_object)
        .is_some_and(|o| o.values().all(Value::is_object))
}

/// 世代の形: `none`、または `overlay_generation` が返す 16 桁の小文字の 16 進。
fn generation_form_ok(g: &str) -> bool {
    g == "none" || (g.len() == 16 && g.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// `PUT /api/v1/admin/config`。
fn put_config(req: Request, ctx: &Ctx, who: &str, body: &[u8]) {
    let (code, resp) = put_config_decision(ctx, body);
    eprintln!("admin: {who} config -> {code}");
    let resp = if code == 204 {
        Response::from_data(Vec::new()).with_status_code(204)
    } else {
        json_response(code, &resp)
    };
    let _ = req.respond(resp);
}

/// 検査して保存する(順番は設計書のとおり)。戻り値: (状態コード、204 以外の本文)。
fn put_config_decision(ctx: &Ctx, body: &[u8]) -> (u16, Value) {
    if !ctx.limiter.lock().unwrap().allow(Instant::now()) {
        return (429, json!({"error": "操作が速すぎる", "retry_after_s": 1}));
    }
    let value: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => return fail(400, format!("本文を読めない: {e}")),
    };
    // serde は構造体を配列からも読むので、本文も overlay もオブジェクトであることを先に確かめる
    if !value.is_object() {
        return fail(400, "本文はオブジェクトで書く");
    }
    if value.get("overlay").is_some() && !overlay_shape_ok(&value) {
        return fail(400, "overlay はオブジェクト(各項目もオブジェクト)で書く");
    }
    let put: PutConfig = match serde_json::from_value(value) {
        Ok(p) => p,
        Err(e) => return fail(400, format!("本文を読めない: {e}")),
    };
    if !generation_form_ok(&put.generation) {
        return fail(
            400,
            "generation は overview で受け取った値(16 桁の 16 進、または none)",
        );
    }
    if let Some((key, _)) = put
        .overlay
        .entries()
        .into_iter()
        .find(|(_, v)| v.len() > MAX_VALUE_BYTES)
    {
        return fail(
            400,
            format!("{key}: 値が長すぎる({MAX_VALUE_BYTES} バイトまで)"),
        );
    }
    // 1. 世代: 読み込んだ後に上書きファイルが変わっていたら保存しない
    let path = &ctx.loaded.report.path;
    let current = match std::fs::read(path) {
        Ok(bytes) => overlay_generation(&bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => "none".into(),
        Err(e) => return fail(500, format!("上書きファイルを読めない: {e}")),
    };
    if current != put.generation {
        return fail(409, "上書きファイルが変わっている。読み直してから保存する");
    }
    // 2. 今の設定ファイルを読み直す
    let (base, base_agents_url) = match Config::reload_base(ctx.loaded.base_path.as_deref()) {
        Ok(b) => b,
        Err(e) => {
            // TOML のエラーは設定ファイルの本文の抜粋を含む。応答には出さず、journal に残す
            eprintln!("admin: 設定ファイルを読めない: {e}");
            return fail(409, "設定ファイルが読めない(詳細は journal)");
        }
    };
    // 3. 上書きに固有の規則
    if let Err(e) = put.overlay.check(&base, base_agents_url.as_deref()) {
        return fail(400, e);
    }
    // 4. 重ねた設定を今と同じ規則で検証
    let mut merged = base.clone();
    put.overlay.apply(&mut merged);
    if let Err(e) = merged.validate() {
        return fail(400, e);
    }
    // 5. 書く
    if let Err(e) = config::save_overlay(path, &put.overlay) {
        eprintln!("admin: 上書きを保存できない: {e}");
        return fail(500, format!("保存できない: {e}"));
    }
    eprintln!(
        "admin: 上書きを保存した: {}({} 項目)",
        path.display(),
        put.overlay.entries().len()
    );
    (204, Value::Null)
}

fn fail(code: u16, msg: impl AsRef<str>) -> (u16, Value) {
    (code, json!({"error": clip(msg.as_ref())}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::panel::{DisplayStatus, Panel};
    use crate::screen::{PanelKeys, PanelView, ScreenInfo};
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    const PANEL_TOKEN: &str = "test-token-0123456789";
    const ADMIN_TOKEN: &str = "admin-token-0123456789ab";
    const A: &str = "http://192.0.2.50/tar1090/data/aircraft.json";
    const B: &str = "http://192.0.2.51/tar1090/data/aircraft.json";

    /// 一時ディレクトリの中に、設定ファイル・上書き・トークンを置く。
    struct Fx {
        dir: PathBuf,
    }

    impl Fx {
        fn new(name: &str) -> Fx {
            let dir = std::env::temp_dir().join(format!(
                "miharashi-admin-test-{}-{name}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let fx = Fx { dir };
            fx.token("admin.token", ADMIN_TOKEN, 0o600);
            fx
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.join(name)
        }

        fn token(&self, name: &str, value: &str, mode: u32) {
            let p = self.path(name);
            let _ = std::fs::remove_file(&p);
            std::fs::write(&p, format!("{value}\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        }

        /// 設定ファイルを書く。`extra` は `[admin]` 以外のセクション。`admin` は `[admin]` の追加の行。
        fn base(&self, admin: &str, extra: &str) -> PathBuf {
            let d = self.dir.display();
            let text = format!(
                "[panel]\nenabled = true\nlisten = \"127.0.0.1:8790\"\ntoken_file = \"{d}/panel.token\"\n\
                 [admin]\nenabled = true\ntoken_file = \"{d}/admin.token\"\noverlay_file = \"{d}/admin.toml\"\n\
                 allowed_hosts = [\"t3.example.test\"]\n{admin}\n\
                 [home_assistant]\nurl = \"http://192.0.2.10:8123\"\n{extra}\n"
            );
            let p = self.path("config.toml");
            std::fs::write(&p, text).unwrap();
            p
        }

        fn overlay(&self, text: &str) {
            std::fs::write(self.path("admin.toml"), text).unwrap();
        }
    }

    impl Drop for Fx {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn view() -> PanelView {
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
            current: 1,
            page: None,
            photo: None,
            feed_online: true,
            rotation: None,
            menu: None,
            keys: PanelKeys::default(),
        }
    }

    /// 起動から `age_s` 秒たった状態で、管理ページつきのパネルを立てる。
    fn start(loaded: LoadedConfig, age_s: u64) -> (Panel, String) {
        start_with(loaded, age_s, AdminSources::default())
    }

    fn start_with(loaded: LoadedConfig, age_s: u64, sources: AdminSources) -> (Panel, String) {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let ctx = AdminContext {
            loaded,
            started: Instant::now() - Duration::from_secs(age_s),
            sources,
        };
        let p = Panel::spawn(server, PANEL_TOKEN.into(), 20, None, Some(ctx), None);
        p.publish(Some(view()), DisplayStatus::default());
        let base = format!("http://{}", p.addr());
        (p, base)
    }

    fn agent() -> ureq::Agent {
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(8)))
            .build()
            .into()
    }

    fn call(method: &str, base: &str, path: &str, token: Option<&str>) -> (u16, Value) {
        let mut b = ureq::http::Request::builder()
            .method(method)
            .uri(format!("{base}{path}"));
        if let Some(t) = token {
            b = b.header("Authorization", format!("Bearer {t}"));
        }
        let mut resp = agent().run(b.body(()).unwrap()).unwrap();
        let code = resp.status().as_u16();
        let text = resp.body_mut().read_to_string().unwrap_or_default();
        (code, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    fn get(base: &str, path: &str, token: Option<&str>) -> (u16, Value) {
        call("GET", base, path, token)
    }

    fn overview(base: &str) -> Value {
        let (code, v) = get(base, "/api/v1/admin/overview", Some(ADMIN_TOKEN));
        assert_eq!(code, 200, "{v}");
        v
    }

    fn item<'a>(v: &'a Value, key: &str) -> &'a Value {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["key"] == key)
            .unwrap_or_else(|| panic!("{key} が無い"))
    }

    /// 生の HTTP を送り、閉じるまでの応答を全部読む。
    fn raw(addr: SocketAddr, request: &str) -> String {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
        s.write_all(request.as_bytes()).unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        String::from_utf8_lossy(&out).into_owned()
    }

    fn recv(p: &Panel) -> Option<PanelInput> {
        for _ in 0..100 {
            if let Some(k) = p.inputs().next() {
                return Some(k);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    }

    #[test]
    fn tokens_are_separate() {
        let fx = Fx::new("tokens");
        let loaded = Config::load_with_overlay(&fx.base("", ""), false).unwrap();
        let (p, base) = start(loaded, 200);
        assert_eq!(p.admin_disabled(), None);
        let path = "/api/v1/admin/overview";
        assert_eq!(get(&base, path, None).0, 401, "トークン無し");
        assert_eq!(
            get(&base, path, Some(PANEL_TOKEN)).0,
            401,
            "パネルのトークン"
        );
        assert_eq!(get(&base, path, Some("wrong-token-0123456789")).0, 401);
        assert_eq!(get(&base, path, Some(ADMIN_TOKEN)).0, 200);
        // 管理トークンでパネルの経路は呼べない
        for (m, p) in [
            ("POST", "/api/v1/input"),
            ("GET", "/api/v1/status"),
            ("POST", "/api/v1/screen"),
        ] {
            assert_eq!(call(m, &base, p, Some(ADMIN_TOKEN)).0, 401, "{m} {p}");
        }
        assert_eq!(get(&base, "/api/v1/status", Some(PANEL_TOKEN)).0, 200);
        // 管理の表に無い経路も、管理トークンがなければ 401(あれば 404)
        assert_eq!(get(&base, "/api/v1/admin/nothing", None).0, 401);
        assert_eq!(
            get(&base, "/api/v1/admin/nothing", Some(PANEL_TOKEN)).0,
            401
        );
        assert_eq!(
            get(&base, "/api/v1/admin/nothing", Some(ADMIN_TOKEN)).0,
            404
        );
        // メソッドが違う経路は、認証のあとに 405
        assert_eq!(
            call("POST", &base, path, Some(ADMIN_TOKEN)).0,
            405,
            "overview は GET だけ"
        );
        assert_eq!(
            call("GET", &base, "/api/v1/admin/restart", Some(ADMIN_TOKEN)).0,
            405
        );
        // 管理のリクエストは「パネルがつながっている」を更新しない
        assert_eq!(p.stat(), "connected", "パネルのトークンの GET で更新された");
    }

    #[test]
    fn admin_requests_do_not_mark_the_panel_connected() {
        let fx = Fx::new("connected");
        let loaded = Config::load_with_overlay(&fx.base("", ""), false).unwrap();
        let (p, base) = start(loaded, 200);
        assert_eq!(p.stat(), "idle");
        overview(&base);
        assert_eq!(get(&base, "/api/v1/admin/overview", None).0, 401);
        assert_eq!(p.stat(), "idle", "管理のリクエストでは変わらない");
        assert_eq!(get(&base, "/api/v1/status", Some(PANEL_TOKEN)).0, 200);
        assert_eq!(p.stat(), "connected");
    }

    #[test]
    fn bad_admin_token_disables_only_the_admin_page() {
        let fx = Fx::new("disabled");
        let base_path = fx.base("", "");
        let cases: [(&str, Option<(&str, u32)>); 5] = [
            ("緩い権限", Some((ADMIN_TOKEN, 0o644))),
            ("グループ書き込み", Some((ADMIN_TOKEN, 0o660))),
            ("パネルと同じ値", Some((PANEL_TOKEN, 0o600))),
            ("短い", Some(("short", 0o600))),
            ("ファイル無し", None),
        ];
        for (name, file) in cases {
            let _ = std::fs::remove_file(fx.path("admin.token"));
            if let Some((value, mode)) = file {
                fx.token("admin.token", value, mode);
            }
            let loaded = Config::load_with_overlay(&base_path, false).unwrap();
            let (p, base) = start(loaded, 200);
            assert!(p.admin_disabled().is_some(), "{name}");
            for t in [None, Some(ADMIN_TOKEN), Some(PANEL_TOKEN)] {
                assert_eq!(get(&base, "/api/v1/admin/overview", t).0, 404, "{name}");
                assert_eq!(get(&base, "/admin", t).0, 404, "{name}");
                assert_eq!(get(&base, "/admin/app.js", t).0, 404, "{name}");
                assert_eq!(
                    call("POST", &base, "/api/v1/admin/restart", t).0,
                    404,
                    "{name}"
                );
            }
            // キオスク(パネル)は動く
            assert_eq!(
                get(&base, "/api/v1/status", Some(PANEL_TOKEN)).0,
                200,
                "{name}"
            );
        }
    }

    #[test]
    fn admin_page_is_off_unless_enabled() {
        let fx = Fx::new("off");
        let base_path = fx.base("", "");
        let text = std::fs::read_to_string(&base_path)
            .unwrap()
            .replace("[admin]\nenabled = true", "[admin]\nenabled = false");
        std::fs::write(&base_path, text).unwrap();
        let loaded = Config::load_with_overlay(&base_path, false).unwrap();
        let (p, base) = start(loaded, 200);
        assert_eq!(p.admin_disabled(), None, "無効にしたのではなく、使わない");
        assert_eq!(
            get(&base, "/api/v1/admin/overview", Some(ADMIN_TOKEN)).0,
            404
        );
        assert_eq!(get(&base, "/admin", None).0, 404);
        assert_eq!(get(&base, "/api/v1/status", Some(PANEL_TOKEN)).0, 200);
    }

    #[test]
    fn admin_token_file_rules() {
        let fx = Fx::new("rules");
        let (euid, egid) = (
            crate::agents::effective_uid(),
            crate::agents::effective_gid(),
        );
        let p = fx.path("admin.token");
        let path = p.to_str().unwrap();
        assert_eq!(read_admin_token(path, euid, egid).unwrap(), ADMIN_TOKEN);
        assert!(
            read_admin_token(path, euid + 1, egid).is_err(),
            "所有者が実行ユーザーではない"
        );
        fx.token("admin.token", ADMIN_TOKEN, 0o640);
        assert!(
            read_admin_token(path, euid, egid).is_err(),
            "0640 は root 所有のときだけ"
        );
        fx.token("admin.token", ADMIN_TOKEN, 0o400);
        assert!(read_admin_token(path, euid, egid).is_err());
        fx.token("admin.token", "a\nb-0123456789abcdef", 0o600);
        assert!(read_admin_token(path, euid, egid).is_err(), "1 行");
        assert!(read_admin_token("/nonexistent/admin.token", euid, egid).is_err());
    }

    #[test]
    fn overview_shows_effective_file_overlay_and_next() {
        let fx = Fx::new("items");
        let base_path = fx.base("", &format!("[aircraft]\nurl = \"{A}\"\n"));
        fx.overlay(&format!("[aircraft]\nurl = \"{B}\"\n"));
        let loaded = Config::load_with_overlay(&base_path, false).unwrap();
        assert_eq!(loaded.effective.aircraft.url, B);
        let (_p, base) = start(loaded, 200);
        let v = overview(&base);
        let it = item(&v, "aircraft.url");
        assert_eq!(it["kind"], "url");
        assert_eq!(it["effective"], B);
        assert_eq!(it["file"], A);
        assert_eq!(it["overlay"], B);
        assert_eq!(it["next"], B);
        assert_eq!(v["overlay"]["exists"], true);
        assert_eq!(v["overlay"]["pending_restart"], false);
        assert_eq!(v["overlay"]["error"], Value::Null);
        assert_eq!(v["overlay"]["generation"].as_str().unwrap().len(), 16);
        // 上書きが無い項目
        let it = item(&v, "geoframe.url");
        assert_eq!(it["overlay"], Value::Null);
        assert_eq!(it["effective"], it["file"]);
        // 表示だけの項目
        let it = item(&v, "home_assistant.url");
        assert_eq!(it["kind"], "readonly");
        assert_eq!(it["effective"], "http://192.0.2.10:8123");
        assert_eq!(it["overlay"], Value::Null);
        assert_eq!(it["note"], "設定ファイルでだけ変えられる");
        // 真偽の項目は JSON の真偽
        let it = item(&v, "vrm.enabled");
        assert_eq!(it["kind"], "bool");
        assert_eq!(it["effective"], false);
        assert!(it["note"].as_str().unwrap().contains("vrm.model"));
        assert!(item(&v, "room.enabled")["note"].is_string());
        assert_eq!(
            item(&v, "agents.url")["note"],
            "ホストは allowed_hosts の範囲"
        );
        assert_eq!(v["items"].as_array().unwrap().len(), ITEMS.len());
        assert_eq!(v["context"]["home_assistant_configured"], true);
        assert_eq!(v["context"]["printer_host_configured"], false);
        assert_eq!(v["context"]["printer_camera"], "off");
        assert_eq!(v["context"]["vrm_model_configured"], false);
        assert_eq!(v["context"]["extra_agent_servers"], json!([]));
        // 新しく増えた項目のメタデータ
        let tiles_item = item(&v, "room.tiles");
        assert_eq!(tiles_item["kind"], "room_tiles");
        assert_eq!(tiles_item["section"], "room");
        assert_eq!(tiles_item["effective"], json!([]));
        assert_eq!(tiles_item["overlay"], Value::Null);
        let price_item = item(&v, "power.price_per_kwh");
        assert_eq!(price_item["kind"], "float");
        assert_eq!(price_item["unit"], "円/kWh");
        assert_eq!(item(&v, "room.poll_secs")["advanced"], true);
        assert_eq!(item(&v, "rotation.steps")["kind"], "rotation_steps");
        // そのほかの項目
        assert_eq!(v["schema_version"], 1);
        assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(v["screen"], json!({"id": "photo", "title": "PHOTO FRAME"}));
        assert_eq!(v["allowed_hosts"], json!(["t3.example.test"]));
        // 取得元が何も登録されていなければ、どれも not_running
        let ids: Vec<&str> = v["feeds"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            [
                "geoframe",
                "home_assistant",
                "weather",
                "disaster",
                "aircraft",
                "agents"
            ]
        );
        assert!(
            v["feeds"]
                .as_array()
                .unwrap()
                .iter()
                .all(|f| f["state"] == "not_running" && f["last_ok"].is_null())
        );
        assert_eq!(v["tokens"].as_array().unwrap().len(), 4);
        assert_eq!(v["config_file"]["path"], base_path.display().to_string());
        assert!(v["config_file"]["modified_at"].is_string());
        assert!(v["uptime_s"].as_u64().unwrap() >= 200);
        assert!(v["generated_at"].is_string());
        assert_eq!(v["restart"]["allowed"], true);
        assert_eq!(v["restart"]["retry_after_s"], 0);
        assert_eq!(v["restart"]["requested"], false);
    }

    #[test]
    fn overview_reads_the_overlay_on_every_request() {
        let fx = Fx::new("reread");
        let base_path = fx.base("", &format!("[aircraft]\nurl = \"{A}\"\n"));
        let loaded = Config::load_with_overlay(&base_path, false).unwrap();
        let (_p, base) = start(loaded, 200);
        let v = overview(&base);
        assert_eq!(v["overlay"]["exists"], false);
        assert_eq!(v["overlay"]["generation"], "none");
        fx.overlay(&format!("[aircraft]\nurl = \"{B}\"\n"));
        let v = overview(&base);
        let it = item(&v, "aircraft.url");
        assert_eq!(
            (it["effective"].as_str(), it["overlay"].as_str()),
            (Some(A), Some(B))
        );
        assert_eq!(it["next"], B);
        assert_eq!(v["overlay"]["exists"], true);
        assert_ne!(v["overlay"]["generation"], "none");
        // 設定ファイルの更新も次の読み直しで効く。読めなければ next は null で理由が出る
        std::fs::write(&base_path, "[panel\n").unwrap();
        let v = overview(&base);
        assert_eq!(item(&v, "aircraft.url")["next"], Value::Null);
        assert_eq!(item(&v, "aircraft.url")["file"], A, "起動時に読んだ値");
        assert!(
            v["overlay"]["error"]
                .as_str()
                .unwrap()
                .starts_with("設定ファイルが読めない")
        );
        assert_eq!(
            v["overlay"]["pending_restart"], false,
            "分からないものは数えない"
        );
    }

    /// 起動時の上書き `at_start` で立て、そのあとファイルを `now` にして overview の
    /// (`pending_restart`、`overlay.error`、`overlay.error_kind`)を返す。
    fn pending(name: &str, at_start: Option<&str>, now: Option<&str>) -> (bool, Value, Value) {
        let fx = Fx::new(name);
        let base_path = fx.base("", &format!("[aircraft]\nurl = \"{A}\"\n"));
        if let Some(t) = at_start {
            fx.overlay(t);
        }
        let loaded = Config::load_with_overlay(&base_path, false).unwrap();
        let (_p, base) = start(loaded, 200);
        match now {
            Some(t) => fx.overlay(t),
            None => {
                let _ = std::fs::remove_file(fx.path("admin.toml"));
            }
        }
        let v = overview(&base);
        (
            v["overlay"]["pending_restart"].as_bool().unwrap(),
            v["overlay"]["error"].clone(),
            v["overlay"]["error_kind"].clone(),
        )
    }

    #[test]
    fn pending_restart_follows_next_vs_effective() {
        let a = format!("[aircraft]\nurl = \"{A}\"\n");
        let b = format!("[aircraft]\nurl = \"{B}\"\n");
        // 効いている値を変える保存 → true
        let (p, e, _) = pending("pend-change", None, Some(&b));
        assert!(p);
        assert_eq!(e, Value::Null);
        // 効いている値と同じ値の保存 → false
        let (p, e, _) = pending("pend-same", None, Some(&a));
        assert!(!p);
        assert_eq!(e, Value::Null);
        // 上書きを取り消して設定ファイルの値が効いている値と同じ → false
        let (p, _, _) = pending("pend-cancel-same", Some(&a), None);
        assert!(!p);
        // 上書き無しのまま → false
        let (p, _, _) = pending("pend-none", None, None);
        assert!(!p);
        // 効いている上書きを取り消す(設定ファイルの値に戻る)→ true
        let (p, _, _) = pending("pend-cancel", Some(&b), None);
        assert!(p);
        // 壊れた上書き: 効いている値が壊れる前の上書きから来ていれば true と理由
        let (p, e, kind) = pending("pend-broken", Some(&b), Some("[aircraft\nurl = \n"));
        assert!(p);
        assert!(e.as_str().unwrap().contains("TOML"), "{e}");
        assert_eq!(kind, "parse");
        // 壊れた上書きでも、効いている値が設定ファイルの値なら false
        let (p, e, _) = pending("pend-broken-base", None, Some("[aircraft\n"));
        assert!(!p);
        assert!(e.is_string());
        // 知らないキー・許されないホストは規則違反として理由が出る
        let (_, _, kind) = pending("pend-unknown", None, Some("[panel]\nlisten = \"x\"\n"));
        assert_eq!(kind, "unknown_key");
        let (_, _, kind) = pending(
            "pend-host",
            None,
            Some("[agents]\nurl = \"http://192.0.2.99:3773\"\n"),
        );
        assert_eq!(kind, "rule");
    }

    #[test]
    fn error_is_clipped_to_200_chars() {
        assert_eq!(clip("short"), "short");
        assert_eq!(clip(&"あ".repeat(200)).chars().count(), 200);
        let long = clip(&"あ".repeat(500));
        assert_eq!(long.chars().count(), 201);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn overview_shows_feeds_and_token_states() {
        let fx = Fx::new("feeds-tokens");
        fx.token("panel.token", "panel-token-0123456789", 0o600);
        fx.token("ha-token", "ha-token-0123456789", 0o644);
        fx.token("t3.token", "t3-token-0123456789", 0o600);
        let d = fx.dir.display();
        let base_path = fx.base(
            "",
            &format!("token_file = \"{d}/ha-token\"\n[agents]\ntoken_file = \"{d}/t3.token\"\n"),
        );
        let loaded = Config::load_with_overlay(&base_path, false).unwrap();
        // 取得元: GEOFRAME は ok、航空機は動いていない、T3 は認証が要る、HA は失敗
        let link = crate::photos::LinkShared::default();
        *link.lock().unwrap() = crate::photos::Link {
            last_ok: Some(chrono::Local::now()),
            status: Some(crate::photos::FeedStatus::Online),
        };
        let env = crate::env::Shared::default();
        env.lock().unwrap().status.fail("接続できない".into());
        let agents = crate::agents::Shared::default();
        agents.write().unwrap().connection = crate::agents::AgentConnection::AuthenticationRequired;
        let sources = AdminSources {
            geoframe: Ok(link),
            home_assistant: Ok(env),
            aircraft: Err("aircraft.enabled = false".into()),
            agents: Ok(vec![crate::agents::Connection {
                server_id: "primary".into(),
                label: "primary".into(),
                shared: agents,
            }]),
            ..AdminSources::default()
        };
        let (_p, base) = start_with(loaded, 200, sources);
        let v = overview(&base);
        let feeds = v["feeds"].as_array().unwrap();
        let by = |id: &str| feeds.iter().find(|f| f["id"] == id).unwrap();
        assert_eq!(by("geoframe")["state"], "ok");
        assert_eq!(by("geoframe")["label"], "GEOFRAME(写真)");
        assert!(by("geoframe")["last_ok"].as_str().unwrap().contains('T'));
        assert_eq!(by("home_assistant")["state"], "failing");
        assert_eq!(by("home_assistant")["error"], "接続できない");
        assert_eq!(by("aircraft")["state"], "not_running");
        assert_eq!(by("aircraft")["error"], "aircraft.enabled = false");
        assert_eq!(by("agents")["state"], "auth_required");
        assert_eq!(by("weather")["state"], "not_running");
        // トークン: HA は緩い、T3 は ok、パネルは ok、管理は ok
        let tokens = v["tokens"].as_array().unwrap();
        let tk = |id: &str| tokens.iter().find(|t| t["id"] == id).unwrap();
        assert_eq!(tk("home_assistant")["state"], "loose_permissions");
        assert_eq!(tk("home_assistant")["path"], format!("{d}/ha-token"));
        assert_eq!(tk("agents")["state"], "ok");
        assert_eq!(tk("panel")["state"], "ok");
        assert_eq!(tk("admin")["state"], "ok");
        // 値は返らない
        assert!(!v.to_string().contains("0123456789"));
        // T3 のトークンが無くなったら missing
        std::fs::remove_file(fx.path("t3.token")).unwrap();
        let v = overview(&base);
        let t = v["tokens"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == "agents")
            .unwrap()
            .clone();
        assert_eq!(t["state"], "missing");
    }

    /// 接続ごとの「取得の結果(feeds)」と「token ファイルの状態(tokens)」は別々に出る。
    /// 取得が成功/401 でも token が正常/欠落とは限らず、その組み合わせがそのまま見える。
    #[test]
    fn overview_separates_fetch_state_from_token_state_for_each_connection() {
        use crate::agents::{AgentConnection, Connection, Shared};
        let fx = Fx::new("multi-feeds-tokens");
        let d = fx.dir.display();
        fx.token("t3.token", "primary-secret-0123456789", 0o600);
        fx.token("t3-container.token", "container-secret-0123456789", 0o600);
        // spare は token が無い。linked はリンク(追跡しない)。loose は権限が緩い
        fx.token("real.token", "linked-secret-0123456789", 0o600);
        std::os::unix::fs::symlink(fx.path("real.token"), fx.path("t3-linked.token")).unwrap();
        let base_path = fx.base(
            "",
            &format!(
                "[agents]\ntoken_file = \"{d}/t3.token\"\n\
                 [[agents.extra_servers]]\nid = \"container\"\nlabel = \"コンテナ\"\nurl = \"http://192.0.2.31:3773\"\ntoken_file = \"{d}/t3-container.token\"\n\
                 [[agents.extra_servers]]\nid = \"spare\"\nurl = \"http://192.0.2.32:3773\"\ntoken_file = \"{d}/t3-spare.token\"\n\
                 [[agents.extra_servers]]\nid = \"linked\"\nurl = \"http://192.0.2.33:3773\"\ntoken_file = \"{d}/t3-linked.token\"\n"
            ),
        );
        let loaded = Config::load_with_overlay(&base_path, false).unwrap();
        assert_eq!(loaded.effective.agents.servers().len(), 4);
        let shared = |c: AgentConnection, err: Option<&str>| {
            let s = Shared::default();
            s.write().unwrap().connection = c;
            s.write().unwrap().error_summary = err.map(str::to_string);
            s
        };
        let conn = |id: &str, label: &str, s: Shared| Connection {
            server_id: id.into(),
            label: label.into(),
            shared: s,
        };
        let sources = AdminSources {
            agents: Ok(vec![
                // primary: 取得成功・token 正常
                conn("primary", "primary", shared(AgentConnection::Live, None)),
                // container: token は正常なのに T3 が 401
                conn(
                    "container",
                    "コンテナ",
                    shared(
                        AgentConnection::AuthenticationRequired,
                        Some("T3 が認証を拒否しました (401)"),
                    ),
                ),
                // spare: token ファイルが無いので認証できない
                conn(
                    "spare",
                    "spare",
                    shared(
                        AgentConnection::AuthenticationRequired,
                        Some("token ファイルがありません"),
                    ),
                ),
                conn(
                    "linked",
                    "linked",
                    shared(AgentConnection::Connecting, None),
                ),
            ]),
            ..AdminSources::default()
        };
        let (_p, base) = start_with(loaded, 200, sources);
        let v = overview(&base);
        let by = |list: &str, id: &str| {
            v[list]
                .as_array()
                .unwrap()
                .iter()
                .find(|x| x["id"] == id)
                .unwrap_or_else(|| panic!("{list} に {id} がありません"))
                .clone()
        };
        // 取得元(feeds): primary は従来の id、追加は agents:<id>
        assert_eq!(by("feeds", "agents")["state"], "ok");
        assert_eq!(by("feeds", "agents:container")["state"], "auth_required");
        assert_eq!(by("feeds", "agents:container")["label"], "T3(コンテナ)");
        assert_eq!(
            by("feeds", "agents:container")["error"],
            "T3 が認証を拒否しました (401)"
        );
        assert_eq!(by("feeds", "agents:spare")["state"], "auth_required");
        assert_eq!(by("feeds", "agents:linked")["state"], "connecting");
        // トークン(tokens): 同じ id で、取得の結果とは独立に出る
        assert_eq!(by("tokens", "agents")["state"], "ok");
        assert_eq!(by("tokens", "agents")["label"], "T3(エージェント)");
        assert_eq!(by("tokens", "agents")["path"], format!("{d}/t3.token"));
        assert!(
            by("tokens", "agents")["modified_at"]
                .as_str()
                .unwrap()
                .contains('T')
        );
        assert_eq!(
            by("tokens", "agents:container")["state"],
            "ok",
            "token は正常。拒否しているのは T3 側(取得元の 401)"
        );
        assert_eq!(by("tokens", "agents:container")["label"], "T3(コンテナ)");
        assert_eq!(by("tokens", "agents:spare")["state"], "missing");
        assert_eq!(by("tokens", "agents:spare")["label"], "T3(spare)");
        assert!(by("tokens", "agents:spare")["modified_at"].is_null());
        assert_eq!(by("tokens", "agents:linked")["state"], "symlink");
        // 並びは従来どおり(HA、T3 の各接続、パネル、管理)。1 接続 1 行
        let ids: Vec<&str> = v["tokens"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            ids,
            [
                "home_assistant",
                "agents",
                "agents:container",
                "agents:spare",
                "agents:linked",
                "panel",
                "admin"
            ]
        );
        // どの値も返らない
        let text = v.to_string();
        for secret in ["primary-secret", "container-secret", "linked-secret"] {
            assert!(!text.contains(secret), "{secret}");
        }
    }

    /// 追加先の配送役が残した結果(秘密なし)を、接続 id ごとに取り込む。token ファイルも取得も正常な接続で
    /// 更新が失敗していれば、その接続の行だけに失敗が出る。状態が無い接続・primary は従来どおり(rotation なし)。
    /// 稼働中の worker が最後の取得に使った token_file の世代も、取得元(feeds)に接続別に出る。
    #[test]
    fn overview_shows_delivery_failures_and_worker_revisions_per_connection() {
        use crate::agents::{AgentConnection, Connection, Shared};
        let fx = Fx::new("rotation-per-connection");
        let d = fx.dir.display();
        fx.token("t3.token", "primary-secret-0123456789", 0o600);
        fx.token("t3-container.token", "container-secret-0123456789", 0o600);
        fx.token("t3-spare.token", "spare-secret-0123456789", 0o600);
        fx.token("t3-quiet.token", "quiet-secret-0123456789", 0o600);
        let rot = fx.path("rot");
        std::fs::create_dir(&rot).unwrap();
        std::fs::set_permissions(&rot, std::fs::Permissions::from_mode(0o700)).unwrap();
        let write_state = |id: &str, body: serde_json::Value| {
            let p = rot.join(format!("{id}.state.json"));
            std::fs::write(&p, body.to_string()).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        };
        let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
        write_state(
            "container",
            json!({"server": "container", "started_at": now, "finished_at": now, "result": "worker-unconfirmed",
                   "exit_code": 3, "stage": "worker", "remaining_old": [], "detail": "稼働中の worker が新しい token で取得できたか確認できません"}),
        );
        write_state(
            "spare",
            json!({"server": "spare", "started_at": now, "finished_at": now, "result": "ok", "exit_code": 0,
                   "stage": "done", "remaining_old": [], "detail": ""}),
        );
        // quiet は状態ファイルがまだ無い(未設定扱い)
        let base_path = fx.base(
            "",
            &format!(
                "[agents]\ntoken_file = \"{d}/t3.token\"\nrotation_state_dir = \"{d}/rot\"\n\
                 [[agents.extra_servers]]\nid = \"container\"\nurl = \"http://192.0.2.31:3773\"\ntoken_file = \"{d}/t3-container.token\"\n\
                 [[agents.extra_servers]]\nid = \"spare\"\nurl = \"http://192.0.2.32:3773\"\ntoken_file = \"{d}/t3-spare.token\"\n\
                 [[agents.extra_servers]]\nid = \"quiet\"\nurl = \"http://192.0.2.33:3773\"\ntoken_file = \"{d}/t3-quiet.token\"\n"
            ),
        );
        let loaded = Config::load_with_overlay(&base_path, false).unwrap();
        // 取得はどの接続も正常(Live)。token ファイルも正常。最後の取得に使った世代は接続ごとに違う
        let shared = |rev: &str| {
            let s = Shared::default();
            s.write().unwrap().connection = AgentConnection::Live;
            s.write().unwrap().token_revision = Some(rev.into());
            s
        };
        let conn = |id: &str, rev: &str| Connection {
            server_id: id.into(),
            label: id.into(),
            shared: shared(rev),
        };
        let sources = AdminSources {
            agents: Ok(vec![
                conn("primary", "r1.1.1.1.1.10"),
                conn("container", "r1.2.2.2.2.20"),
                conn("spare", "r1.3.3.3.3.30"),
                conn("quiet", "r1.4.4.4.4.40"),
            ]),
            ..AdminSources::default()
        };
        let (_p, base) = start_with(loaded, 200, sources);
        let v = overview(&base);
        let by = |list: &str, id: &str| {
            v[list]
                .as_array()
                .unwrap()
                .iter()
                .find(|x| x["id"] == id)
                .unwrap_or_else(|| panic!("{list} に {id} がありません"))
                .clone()
        };
        // token も取得も正常なのに、container だけ更新に失敗している
        assert_eq!(by("tokens", "agents:container")["state"], "ok");
        assert_eq!(by("feeds", "agents:container")["state"], "ok");
        let rotation = &by("tokens", "agents:container")["rotation"];
        assert_eq!(rotation["status"], "attention");
        assert_eq!(rotation["result"], "worker-unconfirmed");
        assert_eq!(rotation["exit_code"], 3);
        assert!(
            rotation["detail"]
                .as_str()
                .unwrap()
                .contains("確認できません"),
            "{rotation}"
        );
        // 成功した接続は ok。状態の無い接続・primary には rotation が付かない(従来の形)
        assert_eq!(by("tokens", "agents:spare")["rotation"]["status"], "ok");
        assert!(by("tokens", "agents:quiet").get("rotation").is_none());
        assert!(by("tokens", "agents").get("rotation").is_none());
        // 他の接続の状態が混ざらない
        assert_ne!(
            by("tokens", "agents:container")["rotation"],
            by("tokens", "agents:spare")["rotation"]
        );
        // worker が最後の取得に使った世代は接続別。取得元(feeds)にだけ出て、他の取得元には出ない
        assert_eq!(by("feeds", "agents")["token_revision"], "r1.1.1.1.1.10");
        assert_eq!(
            by("feeds", "agents:container")["token_revision"],
            "r1.2.2.2.2.20"
        );
        assert_eq!(
            by("feeds", "agents:quiet")["token_revision"],
            "r1.4.4.4.4.40"
        );
        assert!(by("feeds", "weather").get("token_revision").is_none());
        // どの秘密(token の値)も返らない
        let text = v.to_string();
        for secret in [
            "primary-secret",
            "container-secret",
            "spare-secret",
            "quiet-secret",
        ] {
            assert!(!text.contains(secret), "{secret}");
        }
        // 状態ファイルが壊れた・危険な接続は「読めない」。ほかの接続の表示は変わらない
        std::fs::write(rot.join("spare.state.json"), "{broken").unwrap();
        let v = overview(&base);
        let spare = v["tokens"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["id"] == "agents:spare")
            .unwrap()
            .clone();
        assert_eq!(spare["rotation"]["status"], "unreadable");
        assert_eq!(spare["state"], "ok", "token の状態とは別に出る");
    }

    /// 実際の worker(本物の取得処理)→ 管理 API(本物の HTTP)の一連: 取得に成功した token_file の世代が
    /// `feeds[agents:<id>].token_revision` に出る。token_file を新しい実体に差し替えても、worker が読み直す(30 秒ごと)
    /// までは取得に成功し続けるが世代は古いまま(新しい世代で成功したことにはならない)。値(token)はどこにも出ない。
    #[test]
    fn a_real_worker_reports_its_token_revision_through_the_real_admin_api() {
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let t3_url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut first = String::new();
                    let _ = reader.read_line(&mut first);
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                            break;
                        }
                    }
                    let body = if first.contains("/.well-known/t3/environment") {
                        json!({"orchestrationProtocolVersion": 2, "environmentId": "env-real"})
                    } else {
                        json!({"schemaVersion": 2, "snapshotSequence": 1, "projects": [], "threads": [], "archivedThreads": []})
                    }
                    .to_string();
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                });
            }
        });
        let fx = Fx::new("real-worker-revision");
        let d = fx.dir.display();
        fx.token("t3.token", "primary-secret-0123456789", 0o600);
        fx.token("t3-container.token", "real-secret-0123456789", 0o600);
        let base_path = fx.base(
            "",
            &format!(
                "[agents]\nenabled = true\ntoken_file = \"{d}/t3.token\"\nurl = \"http://192.0.2.99:3773\"\npoll_secs = 1\n\
                 [[agents.extra_servers]]\nid = \"container\"\nurl = \"{t3_url}\"\ntoken_file = \"{d}/t3-container.token\"\n"
            ),
        );
        let loaded = Config::load_with_overlay(&base_path, false).unwrap();
        // 本物の worker を container だけ起動する(primary は起動しない)
        let connections = crate::agents::start_selected(
            &loaded.effective.agents,
            Some(&["container".to_string()]),
        );
        let (_p, base) = start_with(
            loaded,
            200,
            AdminSources {
                agents: Ok(connections),
                ..AdminSources::default()
            },
        );
        let feed = |v: &Value| {
            v["feeds"]
                .as_array()
                .unwrap()
                .iter()
                .find(|f| f["id"] == "agents:container")
                .unwrap()
                .clone()
        };
        let end = Instant::now() + Duration::from_secs(15);
        let first = loop {
            let f = feed(&overview(&base));
            if f["state"] == "ok" && f["token_revision"].is_string() {
                break f;
            }
            assert!(Instant::now() < end, "worker が取得に成功しない: {f}");
            std::thread::sleep(Duration::from_millis(100));
        };
        let (euid, egid) = (
            crate::agents::effective_uid(),
            crate::agents::effective_gid(),
        );
        let path = fx.path("t3-container.token");
        let (_, on_disk) =
            crate::token_file::read_private_token_with_revision(path.to_str().unwrap(), euid, egid)
                .unwrap();
        assert_eq!(
            first["token_revision"], on_disk,
            "worker が使った世代 = 今のファイルの世代"
        );
        // 受取ツールと同じ置き方(新しい実体を rename)。worker は次の読み直しまで古いファイルの token を使い続ける
        std::thread::sleep(Duration::from_millis(20));
        fx.token("t3-container.new", "real-secret-0123456789", 0o600);
        std::fs::rename(fx.path("t3-container.new"), &path).unwrap();
        let (_, replaced) =
            crate::token_file::read_private_token_with_revision(path.to_str().unwrap(), euid, egid)
                .unwrap();
        assert_ne!(replaced, on_disk);
        std::thread::sleep(Duration::from_millis(2500));
        let after = feed(&overview(&base));
        assert_eq!(after["state"], "ok", "取得は続いている");
        assert_eq!(
            after["token_revision"], on_disk,
            "worker がまだ読み直していない間は、置き直した世代では成功していない"
        );
        assert_ne!(after["token_revision"], replaced);
        let text = overview(&base).to_string();
        assert!(!text.contains("real-secret") && !text.contains("primary-secret"));
    }

    /// 手動の実機確認用(通常のテストでは動かさない: `cargo test -p miharashi-app -- --ignored manual_headless`)。
    /// 画面を使わず、指定した設定の `MIHARASHI_MANUAL_SERVER` の接続だけの本物の worker と、本物の管理 API を 127.0.0.1 の
    /// 一時ポートで立てる。`MIHARASHI_MANUAL_URL_FILE` に管理 API の origin を書き、`MIHARASHI_MANUAL_STOP_FILE` ができたら終わる。
    /// 配送役(`systemd/miharashi-t3-remote-token`)が稼働中の worker を観測して失効する流れを、本番の miharashi に触れずに
    /// 再現するために使う(設定・token_file・管理トークンは一時ディレクトリのものを `MIHARASHI_MANUAL_CONFIG` で渡す)。
    #[test]
    #[ignore = "手動の実機確認用"]
    fn manual_headless_worker_with_admin_api() {
        let var = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k} が要ります"));
        let config = PathBuf::from(var("MIHARASHI_MANUAL_CONFIG"));
        let loaded = Config::load_with_overlay(&config, false).unwrap();
        let connections = crate::agents::start_selected(
            &loaded.effective.agents,
            Some(&[var("MIHARASHI_MANUAL_SERVER")]),
        );
        let (_p, base) = start_with(
            loaded,
            200,
            AdminSources {
                agents: Ok(connections),
                ..AdminSources::default()
            },
        );
        std::fs::write(var("MIHARASHI_MANUAL_URL_FILE"), &base).unwrap();
        let stop = var("MIHARASHI_MANUAL_STOP_FILE");
        let end = Instant::now() + Duration::from_secs(1800);
        while !std::path::Path::new(&stop).exists() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// 追加の接続が無い設定では、tokens は従来の 4 件・従来の id・従来の並び。
    #[test]
    fn tokens_without_extra_servers_keep_the_legacy_shape() {
        let fx = Fx::new("tokens-legacy");
        let cfg = Config::load_with_overlay(&fx.base("", ""), false)
            .unwrap()
            .effective;
        let reports = token_reports(&cfg);
        let ids: Vec<&str> = reports.iter().map(|t| t["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["home_assistant", "agents", "panel", "admin"]);
        assert_eq!(reports[1]["path"], cfg.agents.token_file);
    }

    #[test]
    fn token_states_do_not_depend_on_the_home_assistant_url() {
        let fx = Fx::new("tokens-empty-ha-url");
        let d = fx.dir.display();
        let base_path = fx.base("", &format!("token_file = \"{d}/ha-token\"\n"));
        let mut cfg = Config::load_with_overlay(&base_path, false)
            .unwrap()
            .effective;
        cfg.home_assistant.url = String::new();
        let ha_state = |cfg: &Config| {
            token_reports(cfg)
                .into_iter()
                .find(|t| t["id"] == "home_assistant")
                .unwrap()["state"]
                .clone()
        };
        fx.token("ha-token", "ha-token-0123456789", 0o600);
        assert_eq!(ha_state(&cfg), "ok", "url が空でも正常なファイルは ok");
        fx.token("ha-token", "ha-token-0123456789", 0o644);
        assert_eq!(ha_state(&cfg), "loose_permissions");
        std::fs::remove_file(fx.path("ha-token")).unwrap();
        assert_eq!(ha_state(&cfg), "missing");
    }

    #[test]
    fn put_rejects_a_malformed_generation() {
        let fx = Fx::new("put-generation-form");
        let loaded = Config::load_with_overlay(&fx.base("", ""), false).unwrap();
        let (_p, base) = start(loaded, 200);
        for g in [
            "",
            "NONE",
            "9F2C1A7E3B5D8C40",
            "9f2c1a7e3b5d8c4",
            "9f2c1a7e3b5d8c400",
            "zzzzzzzzzzzzzzzz",
            "9f2c1a7e3b5d8c4é",
        ] {
            let (code, v) = put_overlay(&base, g, "{}");
            assert_eq!(code, 400, "{g}: {v}");
            assert!(v["error"].as_str().unwrap().contains("generation"), "{g}");
        }
        // 形が正しければ(違う世代でも)形の検査は通り、世代の比較で 409
        assert_eq!(put_overlay(&base, "0123456789abcdef", "{}").0, 409);
        assert_eq!(put_overlay(&base, "none", "{}").0, 204);
    }

    #[test]
    fn restart_reaches_the_run_loop_once() {
        let fx = Fx::new("restart");
        let loaded = Config::load_with_overlay(&fx.base("", ""), false).unwrap();
        let (p, base) = start(loaded, 200);
        let (code, v) = call("POST", &base, "/api/v1/admin/restart", Some(ADMIN_TOKEN));
        assert_eq!((code, v), (202, json!({"restart_in_s": 1})));
        assert_eq!(recv(&p), Some(PanelInput::Restart));
        // 受け付けたあとは 429
        let (code, v) = call("POST", &base, "/api/v1/admin/restart", Some(ADMIN_TOKEN));
        assert_eq!(code, 429, "{v}");
        assert!(v["retry_after_s"].is_u64());
        assert!(p.inputs().next().is_none(), "2 回目は届かない");
        let v = overview(&base);
        assert_eq!(v["restart"]["requested"], true);
        assert_eq!(v["restart"]["allowed"], false);
        // 認証が無ければ受け付けない
        assert_eq!(call("POST", &base, "/api/v1/admin/restart", None).0, 401);
        assert_eq!(
            call("POST", &base, "/api/v1/admin/restart", Some(PANEL_TOKEN)).0,
            401
        );
    }

    #[test]
    fn restart_waits_120_seconds_after_start() {
        let fx = Fx::new("restart-early");
        let loaded = Config::load_with_overlay(&fx.base("", ""), false).unwrap();
        let (p, base) = start(loaded, 10);
        let (code, v) = call("POST", &base, "/api/v1/admin/restart", Some(ADMIN_TOKEN));
        assert_eq!(code, 429);
        let wait = v["retry_after_s"].as_u64().unwrap();
        assert!((108..=110).contains(&wait), "{wait}");
        assert!(v["error"].as_str().unwrap().contains("120"));
        assert!(p.inputs().next().is_none());
        let v = overview(&base);
        assert_eq!(v["restart"]["allowed"], false);
        assert_eq!(v["restart"]["requested"], false);
        assert!((108..=110).contains(&v["restart"]["retry_after_s"].as_u64().unwrap()));
    }

    #[test]
    fn restart_is_503_before_the_first_publish() {
        let fx = Fx::new("restart-503");
        let loaded = Config::load_with_overlay(&fx.base("", ""), false).unwrap();
        let (p, base) = start(loaded, 200);
        p.publish(None, DisplayStatus::default());
        // None を置くと state.view は None に戻る
        assert_eq!(
            call("POST", &base, "/api/v1/admin/restart", Some(ADMIN_TOKEN)).0,
            503
        );
        assert!(p.inputs().next().is_none());
    }

    #[test]
    fn restart_removes_the_boot_marker_and_is_rate_limited() {
        let fx = Fx::new("restart-marker");
        let base_path = fx.base("", "");
        fx.overlay(&format!("[aircraft]\nurl = \"{B}\"\n"));
        let mut loaded = Config::load_with_overlay(&base_path, true).unwrap();
        loaded.arm_boot_marker();
        let marker = config::boot_marker_path(&loaded.report.path);
        assert!(marker.exists(), "上書きで起動した印");
        let (p, base) = start(loaded, 200);
        assert_eq!(
            call("POST", &base, "/api/v1/admin/restart", Some(ADMIN_TOKEN)).0,
            202
        );
        assert!(!marker.exists(), "受け付けたら印を消す");
        assert_eq!(recv(&p), Some(PanelInput::Restart));

        // 1 秒に 5 回まで(受け付け済みの 429 も数える)
        let codes: Vec<u16> = (0..6)
            .map(|_| call("POST", &base, "/api/v1/admin/restart", Some(ADMIN_TOKEN)).0)
            .collect();
        assert!(codes.contains(&429));
        assert!(codes.iter().all(|c| *c == 429), "{codes:?}");
    }

    #[test]
    fn restart_is_refused_while_a_failed_overlay_stays() {
        let fx = Fx::new("restart-bootfailed");
        let base_path = fx.base("", &format!("[aircraft]\nurl = \"{A}\"\n"));
        let overlay = format!("[aircraft]\nurl = \"{B}\"\n");
        fx.overlay(&overlay);
        // 上書きで起動して 60 秒以内に落ちた印(書いたプロセスはもういない)
        let generation = overlay_generation(overlay.as_bytes());
        std::fs::write(
            config::boot_marker_path(&fx.path("admin.toml")),
            format!(r#"{{"pid":4000000000,"generation":"{generation}"}}"#),
        )
        .unwrap();
        let loaded = Config::load_with_overlay(&base_path, true).unwrap();
        assert_eq!(loaded.report.error_kind, Some(OverlayErrorKind::BootFailed));
        let (p, base) = start(loaded, 200);
        let v = overview(&base);
        assert_eq!(v["overlay"]["error_kind"], "boot_failed");
        assert!(v["overlay"]["error"].is_string());
        assert_eq!(v["restart"]["allowed"], false);
        assert_eq!(
            item(&v, "aircraft.url")["effective"],
            A,
            "上書きは外れている"
        );
        let (code, body) = call("POST", &base, "/api/v1/admin/restart", Some(ADMIN_TOKEN));
        assert_eq!(code, 409);
        assert_eq!(
            body["error"],
            "起動に失敗した上書きのまま。保存して世代を変えてから"
        );
        assert!(p.inputs().next().is_none());
        // 保存して世代が変わると解ける
        fx.overlay(&format!("[aircraft]\nurl = \"{A}\"\n"));
        let v = overview(&base);
        assert_eq!(v["overlay"]["error_kind"], Value::Null);
        assert_eq!(v["restart"]["allowed"], true);
        assert_eq!(
            call("POST", &base, "/api/v1/admin/restart", Some(ADMIN_TOKEN)).0,
            202
        );
        assert_eq!(recv(&p), Some(PanelInput::Restart));
    }

    /// 本文を途中までしか送らない接続を開いたまま、パネルの操作が 1 秒以内に通ることを確かめる。
    fn panel_input_is_not_blocked(p: &Panel, base: &str, since: Instant) {
        let r = agent()
            .post(format!("{base}/api/v1/input"))
            .header("Authorization", format!("Bearer {PANEL_TOKEN}"))
            .content_type("application/json")
            .send(r#"{"key":"next"}"#)
            .unwrap();
        assert_eq!(r.status().as_u16(), 204);
        assert!(
            since.elapsed() < Duration::from_secs(1),
            "{:?}",
            since.elapsed()
        );
        assert_eq!(
            recv(p),
            Some(PanelInput::Key(crate::screen::KeyPress::Next))
        );
    }

    /// `Content-Length` に `declared` を書き、本文を 10 バイトだけ送って黙る接続(開いたままにして返す)。
    fn held(addr: SocketAddr, head: &str, declared: usize) -> TcpStream {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        write!(
            s,
            "{head}\r\nHost: x\r\nContent-Length: {declared}\r\n\r\n0123456789"
        )
        .unwrap();
        s
    }

    fn status_line(s: &mut TcpStream) -> String {
        let mut status = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(s), &mut status).unwrap();
        status
    }

    #[test]
    fn half_sent_bodies_held_open_do_not_block_the_panel() {
        // AC21。tiny_http は 1 KiB までの本文を、要求をパネルに渡す前に接続のスレッドで読む。
        // 途中までしか届かない接続は、その接続のスレッドが待つだけで、パネルのスレッドは塞がらない。
        // `Expect: 100-continue` つきは先読みされず、本文を読み残した要求がパネルに届く(後始末スレッドへ)
        let fx = Fx::new("held");
        let loaded = Config::load_with_overlay(&fx.base("", ""), false).unwrap();
        let (p, base) = start(loaded, 200);
        let auth = format!("Authorization: Bearer {ADMIN_TOKEN}");
        let mut conns = vec![
            held(p.addr(), "POST /api/v1/input HTTP/1.1", 1000),
            held(
                p.addr(),
                "POST /api/v1/input HTTP/1.1\r\nExpect: 100-continue",
                1000,
            ),
            held(
                p.addr(),
                &format!("PUT /api/v1/admin/config HTTP/1.1\r\n{auth}"),
                1000,
            ),
            held(
                p.addr(),
                &format!("PUT /api/v1/admin/config HTTP/1.1\r\n{auth}\r\nExpect: 100-continue"),
                1000,
            ),
        ];
        let t0 = Instant::now();
        std::thread::sleep(Duration::from_millis(300));
        // 認証のない Expect つきには 401 が返る(後始末スレッドが応答を先に書く)
        assert!(status_line(&mut conns[1]).starts_with("HTTP/1.1 401"));
        panel_input_is_not_blocked(&p, &base, t0);
        assert_eq!(
            get(&base, "/api/v1/status", Some(PANEL_TOKEN)).0,
            200,
            "status も答える"
        );
        assert!(p.inputs().next().is_none(), "遅い要求は何にもならない");
        drop(conns);
    }

    /// 本文を読み残した要求を `n` 本、開いたまま返す(パネルの経路で、認証が無いので 401 になる)。
    /// 1 本ずつ作り、401 を読めてから次を作る。未読の本文を持つ要求への応答は後始末スレッドが書いてから
    /// 手放しの待ちに入るので、401 を読めた時点でその接続の後始末スレッドは動いている。一斉に作ると、
    /// tiny_http の接続処理が待ち行列に残って、数えるときに全部が揃わないことがある。
    fn many_held(addr: SocketAddr, n: usize) -> Vec<TcpStream> {
        (0..n)
            .map(|_| {
                let mut s = held(
                    addr,
                    "POST /api/v1/input HTTP/1.1\r\nExpect: 100-continue",
                    1000,
                );
                assert!(status_line(&mut s).starts_with("HTTP/1.1 401"));
                s
            })
            .collect()
    }

    #[test]
    fn many_unread_bodies_held_open_do_not_block_the_panel() {
        // 本文を読み残した要求が何本溜まっても(後始末は要求ごとのスレッドで、上限も待ち行列も無い)、
        // パネルは止まらず、後続の応答も遅れない
        let fx = Fx::new("reaper-many");
        let loaded = Config::load_with_overlay(&fx.base("", ""), false).unwrap();
        let (p, base) = start(loaded, 200);
        // 40 本とも 401 が返る(手前の読み捨てに詰まらない)
        let conns = many_held(p.addr(), 40);
        let t0 = Instant::now();
        panel_input_is_not_blocked(&p, &base, t0);
        drop(conns);
    }

    #[test]
    fn pipelined_empty_bodies_with_expect_do_not_spawn_reapers() {
        // 本文が空(`Content-Length: 0`)なら、tiny_http は `Expect` があっても空の reader を作って
        // すぐ次の要求を解析する。同じ接続から続けて送られても、その場で応答して後始末スレッドは増えない
        let fx = Fx::new("reaper-empty-expect");
        let loaded = Config::load_with_overlay(&fx.base("", ""), false).unwrap();
        let (p, base) = start(loaded, 200);
        let mut s = TcpStream::connect(p.addr()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        // 認証が無いので 401 になる。応答は読まない
        let one = "POST /api/v1/input HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\nExpect: 100-continue\r\n\r\n";
        s.write_all(one.repeat(20).as_bytes()).unwrap();
        let t0 = Instant::now();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(p.reapers(), 0, "空の本文なのに後始末スレッドが増えた");
        panel_input_is_not_blocked(&p, &base, t0);
        assert_eq!(p.reapers(), 0);
        drop(s);
    }

    #[test]
    fn duplicate_connection_headers_follow_the_first_one_like_tiny_http() {
        // tiny_http は `Connection` を最初の 1 つだけ見て upgrade を判定する。`keep-alive` のあとに
        // `upgrade` が並んでも upgrade 扱いにならず、`Content-Length: 0` は空の reader(先読み済み)になる。
        // 全件を見て未読と誤判定すると、後始末スレッドが増える
        let fx = Fx::new("reaper-dup-connection");
        let loaded = Config::load_with_overlay(&fx.base("", ""), false).unwrap();
        let (p, base) = start(loaded, 200);
        let mut s = TcpStream::connect(p.addr()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        // 認証が無いので 401 になる。応答は読まない
        let one = "POST /api/v1/input HTTP/1.1\r\nHost: x\r\nConnection: keep-alive\r\nConnection: upgrade\r\nContent-Length: 0\r\n\r\n";
        s.write_all(one.repeat(20).as_bytes()).unwrap();
        let t0 = Instant::now();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            p.reapers(),
            0,
            "先頭の Connection は upgrade ではないのに後始末スレッドが増えた"
        );
        panel_input_is_not_blocked(&p, &base, t0);
        assert_eq!(p.reapers(), 0);
        drop(s);
    }

    #[test]
    fn reaper_threads_are_reclaimed_when_the_peers_close() {
        // 開いたままの接続を相手が全部閉じたら、後始末のスレッドは全部終わる(資源が残らない)
        let fx = Fx::new("reaper-reclaim");
        let loaded = Config::load_with_overlay(&fx.base("", ""), false).unwrap();
        let (p, base) = start(loaded, 200);
        // 40 本とも 401 を読めてから数える(後始末スレッドは 401 を書いたあとで待つ)
        let conns = many_held(p.addr(), 40);
        assert_eq!(p.reapers(), 40, "40 本とも読み捨てを待っている");
        panel_input_is_not_blocked(&p, &base, Instant::now());
        drop(conns);
        let t1 = Instant::now();
        while p.reapers() > 0 && t1.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(p.reapers(), 0, "切断のあとに後始末のスレッドが残っている");
    }

    #[test]
    fn a_slow_large_body_holds_only_the_admin_worker_until_the_deadline() {
        // 1 KiB を超える本文は管理ワーカーが読む(別スレッドで)。読み始めから 5 秒の絶対期限で、
        // ワーカーは諦めて空く。ゆっくり少しずつ送っても期限は延びない。408 は、読み取りが戻ったとき
        // (相手が次に送るか切ったとき)に読み取りスレッドが書く(止まった read には書き込めない)
        let fx = Fx::new("slow-large");
        let loaded = Config::load_with_overlay(&fx.base("", ""), false).unwrap();
        let (p, base) = start(loaded, 200);
        let mut slow = held(
            p.addr(),
            &format!("POST /api/v1/admin/restart HTTP/1.1\r\nAuthorization: Bearer {ADMIN_TOKEN}"),
            5000,
        );
        let t0 = Instant::now();
        std::thread::sleep(Duration::from_millis(300));
        panel_input_is_not_blocked(&p, &base, t0);
        // ワーカーが塞がっている間の管理の要求は 429
        let (code, v) = get(&base, "/api/v1/admin/overview", Some(ADMIN_TOKEN));
        assert_eq!(code, 429);
        assert_eq!(v, json!({"error": "管理の処理中", "retry_after_s": 1}));
        // 開始から 4.9 秒に少量送ってまた黙る
        std::thread::sleep(Duration::from_millis(4900).saturating_sub(t0.elapsed()));
        slow.write_all(b"abcdef").unwrap();
        // 5 秒の期限で、ワーカーは空く(残りを待ち続けない)
        let mut freed = None;
        while t0.elapsed() < Duration::from_secs(7) {
            if get(&base, "/api/v1/admin/overview", Some(ADMIN_TOKEN)).0 == 200 {
                freed = Some(t0.elapsed());
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let freed = freed.expect("ワーカーが空かない");
        assert!(
            (Duration::from_millis(4800)..Duration::from_secs(6)).contains(&freed),
            "5 秒ほどで空く: {freed:?}"
        );
        panel_input_is_not_blocked(&p, &base, Instant::now());
        assert!(p.inputs().next().is_none(), "遅い要求は再起動にならない");
        // 接続は開いたまま。次に何か届くと、読み取りスレッドが 408 を書く
        slow.write_all(b"g").unwrap();
        let status = status_line(&mut slow);
        assert!(status.starts_with("HTTP/1.1 408"), "{status}");
        assert!(p.inputs().next().is_none(), "遅い要求は再起動にならない");
    }

    #[test]
    fn a_rejected_body_is_answered_and_does_not_block_the_panel() {
        // 認証が無くて断る要求は 401 を返し、読み残した本文の読み捨てでパネルのスレッドを止めない
        let fx = Fx::new("slow-401");
        let loaded = Config::load_with_overlay(&fx.base("", ""), false).unwrap();
        let (p, base) = start(loaded, 200);
        let mut s = held(p.addr(), "PUT /nothing HTTP/1.1", 5000);
        let t0 = Instant::now();
        let status = status_line(&mut s);
        assert!(status.starts_with("HTTP/1.1 401"), "{status}");
        panel_input_is_not_blocked(&p, &base, t0);
        // 認証済みの大きい本文は、読まずに 413(応答は後始末スレッドが先の読み捨てから戻ったあと)。
        // どちらにせよパネルは止まらない
        let _s2 = held(
            p.addr(),
            &format!("POST /api/v1/input HTTP/1.1\r\nAuthorization: Bearer {PANEL_TOKEN}"),
            5000,
        );
        let t0 = Instant::now();
        std::thread::sleep(Duration::from_millis(300));
        panel_input_is_not_blocked(&p, &base, t0);
        // 認証済みの Expect つき(パネルの経路)も、パネルのスレッドで読まずに断る
        let _s3 = held(
            p.addr(),
            &format!(
                "POST /api/v1/input HTTP/1.1\r\nAuthorization: Bearer {PANEL_TOKEN}\r\nExpect: 100-continue"
            ),
            100,
        );
        let t0 = Instant::now();
        std::thread::sleep(Duration::from_millis(300));
        panel_input_is_not_blocked(&p, &base, t0);
    }

    #[test]
    fn events_survive_the_receive_timeout() {
        // 6 秒黙っていても、SSE の接続(読む側は黙ったまま)が切れないこと
        let fx = Fx::new("sse");
        let loaded = Config::load_with_overlay(&fx.base("", ""), false).unwrap();
        let (p, _base) = start(loaded, 200);
        let mut s = TcpStream::connect(p.addr()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(
            s,
            "GET /api/v1/events HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {PANEL_TOKEN}\r\n\r\n"
        )
        .unwrap();
        let mut r = std::io::BufReader::new(s);
        let mut next_data = || loop {
            let mut line = String::new();
            assert!(
                std::io::BufRead::read_line(&mut r, &mut line).unwrap() > 0,
                "切れた"
            );
            if let Some(d) = line.strip_prefix("data: ") {
                return serde_json::from_str::<Value>(d).unwrap();
            }
        };
        assert_eq!(next_data()["screen"]["id"], "photo");
        std::thread::sleep(Duration::from_secs(6));
        p.publish(
            Some(PanelView {
                current: 0,
                ..view()
            }),
            DisplayStatus::default(),
        );
        assert_eq!(next_data()["screen"]["id"], "status", "6 秒たっても届く");
    }

    #[test]
    fn oversized_bodies_are_413() {
        let fx = Fx::new("big");
        let loaded = Config::load_with_overlay(&fx.base("", ""), false).unwrap();
        let (p, _base) = start(loaded, 200);
        let r = raw(
            p.addr(),
            &format!(
                "POST /api/v1/admin/restart HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\
                 Authorization: Bearer {ADMIN_TOKEN}\r\nContent-Length: 20000\r\n\r\n"
            ),
        );
        assert!(r.starts_with("HTTP/1.1 413"), "{r}");
        assert!(p.inputs().next().is_none());
    }

    #[test]
    fn cross_site_requests_cannot_reach_the_admin_api() {
        let fx = Fx::new("csrf");
        let loaded = Config::load_with_overlay(&fx.base("", ""), false).unwrap();
        let (p, base) = start(loaded, 200);
        let lower = |r: &str| r.to_ascii_lowercase();
        // Origin 付きで Authorization 無し
        for (m, path) in [
            ("POST", "/api/v1/admin/restart"),
            ("PUT", "/api/v1/admin/config"),
            ("GET", "/api/v1/admin/overview"),
        ] {
            let r = raw(
                p.addr(),
                &format!(
                    "{m} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\
                     Origin: http://evil.example.test\r\nContent-Length: 0\r\n\r\n"
                ),
            );
            assert!(r.starts_with("HTTP/1.1 401"), "{m} {path}: {r}");
            assert!(!lower(&r).contains("access-control-allow"), "{r}");
        }
        // 事前確認はどれも 405
        for path in [
            "/api/v1/admin/overview",
            "/api/v1/admin/config",
            "/api/v1/admin/restart",
            "/api/v1/input",
            "/api/v1/status",
            "/admin",
            "/nothing",
        ] {
            let r = raw(
                p.addr(),
                &format!(
                    "OPTIONS {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\
                     Origin: http://evil.example.test\r\n\
                     Access-Control-Request-Method: POST\r\n\
                     Access-Control-Request-Headers: authorization\r\n\r\n"
                ),
            );
            assert!(r.starts_with("HTTP/1.1 405"), "{path}: {r}");
            assert!(!lower(&r).contains("access-control-allow"), "{path}: {r}");
        }
        // トークンはクエリでは受け取らない
        let (code, _) = get(
            &base,
            &format!("/api/v1/admin/overview?token={ADMIN_TOKEN}"),
            None,
        );
        assert_eq!(code, 401);
        let (code, _) = get(&base, &format!("/api/v1/status?token={PANEL_TOKEN}"), None);
        assert_eq!(code, 401);
        let (code, _) = call(
            "POST",
            &base,
            &format!("/api/v1/admin/restart?token={ADMIN_TOKEN}"),
            None,
        );
        assert_eq!(code, 401);
        assert!(p.inputs().next().is_none());
        // 正しい認証の応答にも Access-Control-Allow-* は付かず、JSON には nosniff が付く
        let r = raw(
            p.addr(),
            &format!(
                "GET /api/v1/admin/overview HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\
                 Origin: http://evil.example.test\r\nAuthorization: Bearer {ADMIN_TOKEN}\r\n\r\n"
            ),
        );
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        assert!(!lower(&r).contains("access-control-allow"));
        assert!(lower(&r).contains("x-content-type-options: nosniff"), "{r}");
        let r = raw(
            p.addr(),
            &format!(
                "GET /api/v1/status HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\
                 Authorization: Bearer {PANEL_TOKEN}\r\n\r\n"
            ),
        );
        assert!(
            lower(&r).contains("x-content-type-options: nosniff"),
            "既存の JSON にも: {r}"
        );
        let r = raw(
            p.addr(),
            "GET /api/v1/healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
        );
        assert!(lower(&r).contains("x-content-type-options: nosniff"), "{r}");
    }

    /// 認証なしで GET して、応答の全文(ステータス行・ヘッダー・本文)を返す。
    fn raw_get(p: &Panel, path: &str) -> String {
        raw(
            p.addr(),
            &format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"),
        )
    }

    #[test]
    fn static_pages_are_served_with_security_headers() {
        let fx = Fx::new("pages");
        let loaded = Config::load_with_overlay(&fx.base("", ""), false).unwrap();
        let (p, _base) = start(loaded, 200);
        let pages = [
            ("/admin", "text/html; charset=utf-8", INDEX_HTML),
            ("/admin/app.js", "text/javascript; charset=utf-8", APP_JS),
            ("/admin/app.css", "text/css; charset=utf-8", APP_CSS),
        ];
        for (path, content_type, body) in pages {
            // 認証なしで返る。クエリがあっても同じ
            for url in [path.to_string(), format!("{path}?x=1")] {
                let r = raw_get(&p, &url);
                assert!(r.starts_with("HTTP/1.1 200"), "{url}: {r}");
                let l = r.to_ascii_lowercase();
                assert!(
                    l.contains(&format!("content-type: {content_type}")),
                    "{url}: {r}"
                );
                assert!(
                    l.contains(&format!(
                        "content-security-policy: {}",
                        PAGE_CSP.to_ascii_lowercase()
                    )),
                    "{url}: {r}"
                );
                assert!(l.contains("x-frame-options: deny"), "{url}: {r}");
                assert!(l.contains("cache-control: no-store"), "{url}: {r}");
                assert!(l.contains("x-content-type-options: nosniff"), "{url}: {r}");
                assert!(l.contains("referrer-policy: no-referrer"), "{url}: {r}");
                assert!(!l.contains("access-control-allow"), "{url}: {r}");
                assert!(r.ends_with(body), "{url}: 本文が埋め込んだ内容と違う");
            }
        }
        // CSP は固定の文面(インラインを許す 'unsafe-inline' を含まない)
        assert_eq!(
            PAGE_CSP,
            "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
             img-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
        );
        assert!(!PAGE_CSP.contains("unsafe"));
        // GET 以外は 405。表に無い /admin/ 配下は管理トークンが要り(401)、あっても 404
        for m in ["POST", "PUT", "DELETE", "OPTIONS"] {
            for path in ["/admin", "/admin/app.js", "/admin/app.css"] {
                let r = raw(
                    p.addr(),
                    &format!(
                        "{m} {path} HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    ),
                );
                assert!(r.starts_with("HTTP/1.1 405"), "{m} {path}: {r}");
            }
        }
        assert!(raw_get(&p, "/admin/other").starts_with("HTTP/1.1 401"));
        assert!(raw_get(&p, "/admin/").starts_with("HTTP/1.1 401"));
        assert_eq!(
            call(
                "PUT",
                &format!("http://{}", p.addr()),
                "/api/v1/admin/config",
                None
            )
            .0,
            401
        );
    }

    #[test]
    fn static_pages_are_404_when_admin_is_disabled() {
        let fx = Fx::new("pages-off");
        let mut loaded = Config::load_with_overlay(&fx.base("", ""), false).unwrap();
        loaded.effective.admin.enabled = false;
        let (p, _base) = start(loaded, 200);
        for path in ["/admin", "/admin/app.js", "/admin/app.css"] {
            assert!(raw_get(&p, path).starts_with("HTTP/1.1 404"), "{path}");
        }
    }

    /// 埋め込んだページの安全な書き方の検査(docs/admin-web/design.md「ブラウザ」)。
    #[test]
    fn page_sources_avoid_unsafe_patterns() {
        for bad in [
            "innerHTML",
            "insertAdjacentHTML",
            "document.write",
            "outerHTML",
            "eval(",
            "new Function",
            "localStorage",
            "<a ",
            "href",
        ] {
            assert!(!APP_JS.contains(bad), "app.js に {bad} がある");
        }
        // 外部への通信先・外部の資源を書かない
        for bad in ["http://", "https://", "@import", "url("] {
            assert!(!APP_CSS.contains(bad), "app.css に {bad} がある");
        }
        // index.html: script は src つきだけ、style 属性・イベント属性・インラインの style は無い
        let html = INDEX_HTML.to_ascii_lowercase();
        assert!(!html.contains("<style"));
        assert!(!html.contains(" style="));
        for tag in html.split("<script").skip(1) {
            let open = &tag[..tag.find('>').unwrap()];
            assert!(
                open.contains("src=\"/admin/app.js\""),
                "インラインの script: {open}"
            );
            let close = tag.find("</script>").unwrap();
            assert!(tag[tag.find('>').unwrap() + 1..close].trim().is_empty());
        }
        let mut rest = html.as_str();
        while let Some(i) = rest.find('<') {
            rest = &rest[i + 1..];
            let end = rest.find('>').unwrap();
            let tag = &rest[..end];
            for w in tag.split_whitespace().skip(1) {
                assert!(!w.starts_with("on"), "イベント属性: <{tag}>");
            }
        }
        assert!(html.contains("type=\"password\""));
        assert!(html.contains("autocomplete=\"off\""));
        assert!(html.contains("<link rel=\"stylesheet\" href=\"/admin/app.css\">"));
        assert!(html.contains("<title>miharashi 管理</title>"));
        // 実在の自宅の情報を書かない(例は 192.0.2.x と example.test だけ)
        for text in [INDEX_HTML, APP_JS, APP_CSS] {
            assert!(!text.contains("192.168."));
            assert!(!text.contains("10.0."));
        }
    }

    // ---- PUT /api/v1/admin/config(T3) ----

    /// 本文つきで PUT する。429 は返さずにそのまま返す。
    fn put_raw(base: &str, token: Option<&str>, body: &str) -> (u16, Value) {
        let mut b = agent()
            .put(format!("{base}/api/v1/admin/config"))
            .content_type("application/json");
        if let Some(t) = token {
            b = b.header("Authorization", format!("Bearer {t}"));
        }
        let mut resp = b.send(body.to_string()).unwrap();
        let code = resp.status().as_u16();
        let text = resp.body_mut().read_to_string().unwrap_or_default();
        (code, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    /// 管理トークンで PUT する。レート制限(1 秒に 5 回)に当たったら待ってやり直す。
    fn put(base: &str, body: &str) -> (u16, Value) {
        loop {
            let (code, v) = put_raw(base, Some(ADMIN_TOKEN), body);
            if code != 429 {
                return (code, v);
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    fn put_overlay(base: &str, generation: &str, overlay: &str) -> (u16, Value) {
        put(
            base,
            &format!(r#"{{"generation":"{generation}","overlay":{overlay}}}"#),
        )
    }

    fn generation(base: &str) -> String {
        overview(base)["overlay"]["generation"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn overlay_bytes(fx: &Fx) -> Option<Vec<u8>> {
        std::fs::read(fx.path("admin.toml")).ok()
    }

    /// 保存の途中経過が残っていない(tmp が無い)。
    fn no_tmp(fx: &Fx) -> bool {
        std::fs::read_dir(&fx.dir)
            .unwrap()
            .flatten()
            .all(|e| !e.file_name().to_string_lossy().contains(".tmp-"))
    }

    const AGENTS_BASE: &str = "[agents]\nenabled = true\nurl = \"http://192.0.2.30:3773\"\n\
                               [ui]\nstart_screen = \"agents\"\n";

    #[test]
    fn ac4_validate_failure_is_400_and_the_overlay_is_unchanged() {
        let fx = Fx::new("put-ac4");
        let base_path = fx.base("", AGENTS_BASE);
        let before = "[room]\nenabled = false\n";
        fx.overlay(before);
        let loaded = Config::load_with_overlay(&base_path, false).unwrap();
        assert_eq!(loaded.report.error, None);
        let (_p, base) = start(loaded, 200);
        let g = generation(&base);
        let (code, v) = put_overlay(&base, &g, r#"{"agents":{"enabled":false}}"#);
        assert_eq!(code, 400, "{v}");
        assert_eq!(
            v["error"],
            "ui.start_screen = agents には agents.enabled = true が必要"
        );
        assert_eq!(overlay_bytes(&fx).unwrap(), before.as_bytes());
        assert!(!fx.path("admin.toml.prev").exists() && no_tmp(&fx));
        // 画面を有効のまま別の値を保存するのは通る
        let (code, v) = put_overlay(&base, &g, r#"{"agents":{"enabled":true}}"#);
        assert_eq!(code, 204, "{v}");
    }

    #[test]
    fn ac6_bad_bodies_are_400_and_the_overlay_is_unchanged() {
        let fx = Fx::new("put-ac6");
        let base_path = fx.base("", "");
        let before = "[room]\nenabled = false\n";
        fx.overlay(before);
        let loaded = Config::load_with_overlay(&base_path, false).unwrap();
        let (_p, base) = start(loaded, 200);
        let g = generation(&base);
        let long_url = format!("http://192.0.2.1/{}", "a".repeat(3000));
        let overlays: Vec<(String, &str)> = [
            // 外側の知らないキー
            (
                r#"{"panel":{"listen":"192.0.2.1:8790"}}"#.to_string(),
                "unknown field",
            ),
            // 内側の知らないキー(セキュリティ上 TOML 専用の項目は引き続き拒否)
            (
                r#"{"agents":{"token_file":"/tmp/x"}}"#.to_string(),
                "unknown field",
            ),
            (
                r#"{"vrm":{"model":"/tmp/m.vrm"}}"#.to_string(),
                "unknown field",
            ),
            (
                r#"{"daidai":{"feed_path":"/tmp/f.json"}}"#.to_string(),
                "unknown field",
            ),
            (
                r#"{"printer":{"host":"192.0.2.10"}}"#.to_string(),
                "unknown field",
            ),
            (
                r#"{"printer":{"model_dir":"/tmp"}}"#.to_string(),
                "unknown field",
            ),
            (
                r#"{"printer":{"camera":"auto"}}"#.to_string(),
                "unknown field",
            ),
            (
                r#"{"screen_power":{"mode_entity":"input_select.mode"}}"#.to_string(),
                "unknown field",
            ),
            (
                r#"{"screen_power":{"presence_entity":"person.home"}}"#.to_string(),
                "unknown field",
            ),
            (
                r#"{"ui":{"font":"/tmp/font.ttc"}}"#.to_string(),
                "unknown field",
            ),
            (
                r#"{"power":{"state_file":"/tmp/energy.json"}}"#.to_string(),
                "unknown field",
            ),
            (
                r#"{"agents":{"extra_servers":[]}}"#.to_string(),
                "unknown field",
            ),
            // 拡張項目の不正な値(無効画面を含む)
            (
                r#"{"daidai":{"enabled":false,"video_max_fps":99}}"#.to_string(),
                "daidai.video_max_fps",
            ),
            (
                r#"{"printer":{"enabled":false,"poll_secs":1}}"#.to_string(),
                "printer.poll_secs",
            ),
            (
                r#"{"agents":{"enabled":false,"timeout_secs":99}}"#.to_string(),
                "agents.timeout_secs",
            ),
            (
                r#"{"room":{"tiles":[{"label":"","entity":"sensor.temp"}]}}"#.to_string(),
                "room.tiles[0].label",
            ),
            (
                r#"{"room":{"tiles":[{"label":"温度","entity":"sensor.a/../b"}]}}"#.to_string(),
                "room.tiles[0].entity",
            ),
            (
                r#"{"rotation":{"steps":[{"screen":"photo","secs":2}]}}"#.to_string(),
                "rotation.steps[0].secs",
            ),
            (
                r#"{"power":{"price_per_kwh":-1}}"#.to_string(),
                "power.price_per_kwh",
            ),
            // 表示だけの項目
            (
                r#"{"home_assistant":{"url":"http://192.0.2.10:8123"}}"#.to_string(),
                "unknown field",
            ),
            // 型の違い
            (r#"{"room":{"enabled":"yes"}}"#.to_string(), "invalid type"),
            (r#"{"geoframe":{"url":5}}"#.to_string(), "invalid type"),
            // userinfo
            (
                r#"{"agents":{"url":"http://u:p@192.0.2.30:3773"}}"#.to_string(),
                "agents.url",
            ),
            (
                r#"{"geoframe":{"url":"http://u:p@192.0.2.20:8080"}}"#.to_string(),
                "geoframe.url",
            ),
            (
                r#"{"aircraft":{"url":"http://u@192.0.2.50/x.json"}}"#.to_string(),
                "aircraft.url",
            ),
            // 空白・引用符・制御文字
            (
                r#"{"geoframe":{"url":"http://192.0.2.20:8080/a b"}}"#.to_string(),
                "geoframe.url",
            ),
            (
                r#"{"aircraft":{"url":"http://192.0.2.50/\"x"}}"#.to_string(),
                "aircraft.url",
            ),
            (
                r#"{"aircraft":{"url":"http://192.0.2.50/\u0007"}}"#.to_string(),
                "aircraft.url",
            ),
            (
                r#"{"geoframe":{"url":"http://192.0.2.20:8080\n"}}"#.to_string(),
                "geoframe.url",
            ),
            (
                r#"{"agents":{"url":"http://192.0.2.30:3773\t"}}"#.to_string(),
                "agents.url",
            ),
            (
                r#"{"agents":{"url":"http://192.0.2.30:3773/\\x"}}"#.to_string(),
                "agents.url",
            ),
            // 画面が無効でも agents.url の形を検査する
            (
                r#"{"agents":{"enabled":false,"url":"ftp://192.0.2.30:3773"}}"#.to_string(),
                "agents.url",
            ),
            (
                r#"{"agents":{"enabled":false,"url":"not a url"}}"#.to_string(),
                "agents.url",
            ),
            (
                r#"{"agents":{"enabled":false,"url":"http://192.0.2.30:3773/path"}}"#.to_string(),
                "agents.url",
            ),
            // 許可されないホスト(設定ファイルに agents.url が無く、allowed_hosts は t3.example.test だけ)
            (
                r#"{"agents":{"url":"http://192.0.2.99:3773"}}"#.to_string(),
                "許可されていない",
            ),
            (
                r#"{"agents":{"enabled":false,"url":"https://t3.example.test:8443"}}"#.to_string(),
                "許可されていない",
            ),
            // 2 KiB を超える文字列
            (
                format!(r#"{{"geoframe":{{"url":"{long_url}"}}}}"#),
                "長すぎる",
            ),
        ]
        .into();
        for (overlay, want) in &overlays {
            let (code, v) = put_overlay(&base, &g, overlay);
            assert_eq!(code, 400, "{overlay}: {v}");
            let e = v["error"].as_str().unwrap();
            assert!(e.contains(want), "{overlay}: {e}");
            assert!(e.chars().count() <= 201, "{overlay}");
            assert_eq!(overlay_bytes(&fx).unwrap(), before.as_bytes(), "{overlay}");
            assert!(
                !fx.path("admin.toml.prev").exists() && no_tmp(&fx),
                "{overlay}"
            );
        }
        // 外側の知らないキー、足りないキー、読めない本文
        for body in [
            format!(r#"{{"generation":"{g}","overlay":{{}},"extra":1}}"#),
            format!(r#"{{"generation":"{g}"}}"#),
            format!(r#"{{"generation":"{g}","overlay":null}}"#),
            r#"{"overlay":{}}"#.to_string(),
            r#"{"generation":5,"overlay":{}}"#.to_string(),
            format!(r#"{{"generation":"{g}","overlay":[]}}"#),
            format!(r#"{{"generation":"{g}","overlay":{{"agents":[]}}}}"#),
            format!(
                r#"{{"generation":"{g}","overlay":{{"agents":[true,"http://192.0.2.30:3773"]}}}}"#
            ),
            format!(r#"{{"generation":"{g}","overlay":{{"agents":null}}}}"#),
            format!(r#"["{g}",{{}}]"#),
            "not json".to_string(),
            "[]".to_string(),
            String::new(),
        ] {
            let (code, v) = put(&base, &body);
            assert_eq!(code, 400, "{body}: {v}");
            assert!(v["error"].is_string(), "{body}");
            assert_eq!(overlay_bytes(&fx).unwrap(), before.as_bytes(), "{body}");
        }
        assert_eq!(generation(&base), g, "どれも保存されていない");
    }

    #[test]
    fn put_config_needs_the_admin_token_and_is_rate_limited() {
        let fx = Fx::new("put-auth");
        let loaded = Config::load_with_overlay(&fx.base("", ""), false).unwrap();
        let (_p, base) = start(loaded, 200);
        let body = r#"{"generation":"none","overlay":{"room":{"enabled":false}}}"#;
        assert_eq!(put_raw(&base, None, body).0, 401);
        assert_eq!(put_raw(&base, Some(PANEL_TOKEN), body).0, 401);
        assert!(overlay_bytes(&fx).is_none());
        // restart と同じ 1 秒に 5 回の枠。形が悪い本文も数える
        let codes: Vec<u16> = (0..10)
            .map(|_| put_raw(&base, Some(ADMIN_TOKEN), "{}").0)
            .collect();
        assert!(codes[..5].iter().all(|c| *c == 400), "{codes:?}");
        assert!(codes[5..].contains(&429), "{codes:?}");
        std::thread::sleep(Duration::from_millis(1100));
        assert_eq!(put_raw(&base, Some(ADMIN_TOKEN), body).0, 204);
    }

    #[test]
    fn ac8_an_unreadable_base_is_409_and_the_overlay_is_unchanged() {
        let fx = Fx::new("put-ac8");
        let base_path = fx.base("", "");
        let before = "[room]\nenabled = false\n";
        fx.overlay(before);
        let loaded = Config::load_with_overlay(&base_path, false).unwrap();
        let (_p, base) = start(loaded, 200);
        let g = generation(&base);
        let overlay = r#"{"room":{"enabled":true}}"#;
        let good = std::fs::read_to_string(&base_path).unwrap();
        // TOML として壊れている
        std::fs::write(&base_path, "[panel\n").unwrap();
        let (code, v) = put_overlay(&base, &g, overlay);
        assert_eq!(code, 409, "{v}");
        assert!(
            v["error"] == "設定ファイルが読めない(詳細は journal)",
            "TOML のエラー(本文の抜粋を含む)は出さない: {v}"
        );
        assert_eq!(overlay_bytes(&fx).unwrap(), before.as_bytes());
        // 検証に通らない
        std::fs::write(
            &base_path,
            format!("{good}\n[ui]\nstart_screen = \"agents\"\n"),
        )
        .unwrap();
        let (code, v) = put_overlay(&base, &g, overlay);
        assert_eq!(code, 409, "{v}");
        assert!(
            v["error"] == "設定ファイルが読めない(詳細は journal)",
            "検証のエラーも詳細は出さない: {v}"
        );
        // 無くなった
        std::fs::remove_file(&base_path).unwrap();
        assert_eq!(put_overlay(&base, &g, overlay).0, 409);
        assert_eq!(overlay_bytes(&fx).unwrap(), before.as_bytes());
        assert!(!fx.path("admin.toml.prev").exists() && no_tmp(&fx));
        // 直ると保存できる
        std::fs::write(&base_path, good).unwrap();
        assert_eq!(put_overlay(&base, &g, overlay).0, 204);
    }

    #[test]
    fn put_rereads_the_base_so_a_new_allowed_host_counts() {
        // 起動後に設定ファイルの allowed_hosts を直すと、再起動なしで保存の検査に効く
        let fx = Fx::new("put-reread");
        let base_path = fx.base("", "");
        let loaded = Config::load_with_overlay(&base_path, false).unwrap();
        let (_p, base) = start(loaded, 200);
        let url = r#"{"agents":{"url":"http://192.0.2.77:3773"}}"#;
        assert_eq!(put_overlay(&base, "none", url).0, 400);
        let text = std::fs::read_to_string(&base_path).unwrap();
        std::fs::write(
            &base_path,
            text.replace(
                "allowed_hosts = [\"t3.example.test\"]",
                "allowed_hosts = [\"192.0.2.77:3773\"]",
            ),
        )
        .unwrap();
        assert_eq!(put_overlay(&base, "none", url).0, 204);
        // 設定ファイルに書いた agents.url と同じ接続先も通る(文面から取り直す)
        let text = std::fs::read_to_string(&base_path).unwrap();
        std::fs::write(
            &base_path,
            format!("{text}\n[agents]\nurl = \"http://192.0.2.30:3773\"\n"),
        )
        .unwrap();
        let g = generation(&base);
        assert_eq!(
            put_overlay(&base, &g, r#"{"agents":{"url":"http://192.0.2.30:3773"}}"#).0,
            204
        );
    }

    #[test]
    fn ac9_null_cancels_a_key_and_all_null_removes_the_file() {
        let fx = Fx::new("put-ac9");
        let base_path = fx.base("", &format!("[aircraft]\nenabled = true\nurl = \"{A}\"\n"));
        let old = "[aircraft]\nenabled = false\nurl = \"http://192.0.2.51/x.json\"\n[room]\nenabled = false\n";
        fx.overlay(old);
        let loaded = Config::load_with_overlay(&base_path, false).unwrap();
        assert!(!loaded.effective.aircraft.enabled);
        let (_p, base) = start(loaded, 200);
        let g = generation(&base);
        // aircraft.enabled だけ null(url と room は、この本文に無いので消える)
        let (code, v) = put_overlay(
            &base,
            &g,
            r#"{"aircraft":{"enabled":null,"url":"http://192.0.2.51/x.json"}}"#,
        );
        assert_eq!(code, 204, "{v}");
        let text = std::fs::read_to_string(fx.path("admin.toml")).unwrap();
        assert!(
            !text.contains("enabled") && !text.contains("room"),
            "{text}"
        );
        assert!(text.contains("http://192.0.2.51/x.json"), "{text}");
        let o: Overlay = toml::from_str(&text).unwrap();
        assert_eq!(o.aircraft.enabled, None);
        let v = overview(&base);
        let it = item(&v, "aircraft.enabled");
        assert_eq!(
            (&it["overlay"], &it["next"], &it["file"]),
            (&Value::Null, &json!(true), &json!(true))
        );
        assert_eq!(it["effective"], false);
        assert_eq!(v["overlay"]["pending_restart"], true);
        assert_eq!(
            std::fs::read_to_string(fx.path("admin.toml.prev")).unwrap(),
            old
        );
        // 全部 null → admin.toml が消えて .prev が残る
        let g = generation(&base);
        let before = std::fs::read(fx.path("admin.toml")).unwrap();
        let (code, v) = put_overlay(
            &base,
            &g,
            r#"{"aircraft":{"enabled":null,"url":null},"room":{"enabled":null},"agents":{"url":null}}"#,
        );
        assert_eq!(code, 204, "{v}");
        assert!(!fx.path("admin.toml").exists());
        assert_eq!(std::fs::read(fx.path("admin.toml.prev")).unwrap(), before);
        assert!(no_tmp(&fx));
        let v = overview(&base);
        assert_eq!(v["overlay"]["exists"], false);
        assert_eq!(v["overlay"]["generation"], "none");
        assert_eq!(item(&v, "aircraft.url")["overlay"], Value::Null);
        assert_eq!(item(&v, "aircraft.url")["next"], A);
        // 何も無いところへ空を保存しても 204(世代は none)
        assert_eq!(put_overlay(&base, "none", "{}").0, 204);
        assert!(!fx.path("admin.toml").exists());
    }

    #[test]
    fn ac20_a_stale_generation_is_409() {
        let fx = Fx::new("put-ac20");
        let base_path = fx.base("", "");
        fx.overlay("[room]\nenabled = false\n");
        let loaded = Config::load_with_overlay(&base_path, false).unwrap();
        let (_p, base) = start(loaded, 200);
        let g_old = generation(&base);
        // 別のタブや SSH が上書きファイルを書き換えた
        let direct = "[cube]\nenabled = false\n";
        fx.overlay(direct);
        let (code, v) = put_overlay(&base, &g_old, r#"{"room":{"enabled":true}}"#);
        assert_eq!(code, 409, "{v}");
        assert_eq!(
            v["error"],
            "上書きファイルが変わっている。読み直してから保存する"
        );
        assert_eq!(overlay_bytes(&fx).unwrap(), direct.as_bytes());
        assert!(!fx.path("admin.toml.prev").exists());
        // 読み直した世代なら保存できる
        let g_new = generation(&base);
        assert_ne!(g_new, g_old);
        assert_eq!(g_new, overlay_generation(direct.as_bytes()));
        let (code, _) = put_overlay(&base, &g_new, r#"{"room":{"enabled":true}}"#);
        assert_eq!(code, 204);
        // 同じ世代でもう一度は 409(保存で世代が変わった)
        let (code, _) = put_overlay(&base, &g_new, r#"{"room":{"enabled":false}}"#);
        assert_eq!(code, 409);
        // 上書きファイルが消えた(世代は none)後に、前の世代で保存はできない
        std::fs::remove_file(fx.path("admin.toml")).unwrap();
        assert_eq!(put_overlay(&base, &g_new, "{}").0, 409);
        assert_eq!(
            put_overlay(&base, "none", r#"{"room":{"enabled":true}}"#).0,
            204
        );
        // 「none」を持ったまま、他で作られたファイルを上書きはしない
        std::fs::remove_file(fx.path("admin.toml")).unwrap();
        fx.overlay(direct);
        assert_eq!(
            put_overlay(&base, "none", r#"{"room":{"enabled":true}}"#).0,
            409
        );
        assert_eq!(overlay_bytes(&fx).unwrap(), direct.as_bytes());
    }

    #[test]
    fn a_saved_overlay_shows_in_the_overview_and_the_next_boot() {
        let fx = Fx::new("put-overview");
        let base_path = fx.base("", &format!("[aircraft]\nurl = \"{A}\"\n"));
        let loaded = Config::load_with_overlay(&base_path, false).unwrap();
        let default_room = loaded.effective.room.enabled;
        let (_p, base) = start(loaded, 200);
        let v = overview(&base);
        assert_eq!(v["overlay"]["generation"], "none");
        assert_eq!(v["overlay"]["pending_restart"], false);
        let saved = format!(
            r#"{{"aircraft":{{"url":"{B}","enabled":false}},"room":{{"enabled":{}}},"agents":{{"url":"https://t3.example.test"}}}}"#,
            !default_room
        );
        let (code, v) = put_overlay(&base, "none", &saved);
        assert_eq!(code, 204, "{v}");
        let bytes = overlay_bytes(&fx).unwrap();
        assert!(
            String::from_utf8_lossy(&bytes).starts_with("# miharashi の管理ページが書くファイル。")
        );
        use std::os::unix::fs::MetadataExt;
        assert_eq!(
            std::fs::metadata(fx.path("admin.toml")).unwrap().mode() & 0o777,
            0o600
        );
        let v = overview(&base);
        assert_eq!(v["overlay"]["generation"], overlay_generation(&bytes));
        assert_eq!(v["overlay"]["exists"], true);
        assert_eq!(v["overlay"]["error"], Value::Null);
        assert_eq!(v["overlay"]["pending_restart"], true, "効いている値と違う");
        let it = item(&v, "aircraft.url");
        assert_eq!(
            (&it["overlay"], &it["next"], &it["effective"], &it["file"]),
            (&json!(B), &json!(B), &json!(A), &json!(A))
        );
        let it = item(&v, "aircraft.enabled");
        assert_eq!(
            (&it["overlay"], &it["next"]),
            (&json!(false), &json!(false))
        );
        assert_eq!(item(&v, "agents.url")["next"], "https://t3.example.test");
        assert_eq!(item(&v, "home_assistant.url")["overlay"], Value::Null);
        // 次の起動が見る値も同じ
        let next = Config::load_with_overlay(&base_path, false).unwrap();
        assert_eq!(next.report.error, None);
        assert_eq!(next.effective.aircraft.url, B);
        assert!(!next.effective.aircraft.enabled);
        assert_eq!(next.effective.room.enabled, !default_room);
        assert_eq!(next.effective.agents.url, "https://t3.example.test");
        // 効いている値と同じ値を保存すると pending_restart は偽に戻る
        let g = generation(&base);
        let same = format!(r#"{{"aircraft":{{"url":"{A}"}},"room":{{"enabled":{default_room}}}}}"#);
        let (code, v) = put_overlay(&base, &g, &same);
        assert_eq!(code, 204, "{v}");
        let v = overview(&base);
        assert_eq!(v["overlay"]["pending_restart"], false);
        assert_eq!(item(&v, "aircraft.url")["overlay"], A);
        assert_eq!(item(&v, "aircraft.enabled")["overlay"], Value::Null);
        // 保存したあとの上書きは、設定ファイルとの照合に通る(read して check に掛けても無視されない)
        assert_eq!(
            Config::load_with_overlay(&base_path, false)
                .unwrap()
                .report
                .error,
            None
        );
    }

    #[test]
    fn saving_clears_a_boot_failed_overlay_so_restart_works() {
        let fx = Fx::new("put-bootfailed");
        let base_path = fx.base("", &format!("[aircraft]\nurl = \"{A}\"\n"));
        let overlay = format!("[aircraft]\nurl = \"{B}\"\n");
        fx.overlay(&overlay);
        let generation_at_boot = overlay_generation(overlay.as_bytes());
        std::fs::write(
            config::boot_marker_path(&fx.path("admin.toml")),
            format!(r#"{{"pid":4000000000,"generation":"{generation_at_boot}"}}"#),
        )
        .unwrap();
        let loaded = Config::load_with_overlay(&base_path, true).unwrap();
        assert_eq!(loaded.report.error_kind, Some(OverlayErrorKind::BootFailed));
        let (p, base) = start(loaded, 200);
        assert_eq!(overview(&base)["overlay"]["error_kind"], "boot_failed");
        assert_eq!(
            call("POST", &base, "/api/v1/admin/restart", Some(ADMIN_TOKEN)).0,
            409
        );
        // 保存すると世代が変わり、理由が消えて再起動できる
        let (code, v) = put_overlay(
            &base,
            &generation_at_boot,
            &format!(r#"{{"aircraft":{{"url":"{A}"}}}}"#),
        );
        assert_eq!(code, 204, "{v}");
        let v = overview(&base);
        assert_ne!(v["overlay"]["generation"], generation_at_boot);
        assert_eq!(v["overlay"]["error_kind"], Value::Null);
        assert_eq!(v["overlay"]["error"], Value::Null);
        assert_eq!(v["restart"]["allowed"], true);
        assert_eq!(
            call("POST", &base, "/api/v1/admin/restart", Some(ADMIN_TOKEN)).0,
            202
        );
        assert_eq!(recv(&p), Some(PanelInput::Restart));
    }

    #[test]
    fn a_failed_write_is_500_and_leaves_the_old_overlay() {
        let fx = Fx::new("put-500");
        let base_path = fx.base("", "");
        let before = "[room]\nenabled = false\n";
        fx.overlay(before);
        let loaded = Config::load_with_overlay(&base_path, false).unwrap();
        let (_p, base) = start(loaded, 200);
        let g = generation(&base);
        // 上書きファイルが読めない(ディレクトリになっている)と、世代が取れず 500
        let moved = fx.path("admin.toml.moved");
        std::fs::rename(fx.path("admin.toml"), &moved).unwrap();
        std::fs::create_dir(fx.path("admin.toml")).unwrap();
        let (code, v) = put_overlay(&base, &g, r#"{"room":{"enabled":true}}"#);
        assert_eq!(code, 500, "{v}");
        assert!(
            v["error"]
                .as_str()
                .unwrap()
                .contains("上書きファイルを読めない")
        );
        std::fs::remove_dir(fx.path("admin.toml")).unwrap();
        std::fs::rename(&moved, fx.path("admin.toml")).unwrap();
        // ディレクトリに書けない(root では効かないので飛ばす)と、tmp を作れず 500。前の内容のまま
        if crate::agents::effective_uid() != 0 {
            std::fs::set_permissions(&fx.dir, std::fs::Permissions::from_mode(0o500)).unwrap();
            let (code, v) = put_overlay(&base, &g, r#"{"room":{"enabled":true}}"#);
            std::fs::set_permissions(&fx.dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(code, 500, "{v}");
            assert!(
                v["error"].as_str().unwrap().starts_with("保存できない: "),
                "{v}"
            );
            assert_eq!(overlay_bytes(&fx).unwrap(), before.as_bytes());
            assert!(!fx.path("admin.toml.prev").exists() && no_tmp(&fx));
        }
    }

    #[test]
    fn expanded_items_save_reload_and_cancel_cleanly() {
        let fx = Fx::new("expanded-save");
        let base_path = fx.base("", "");
        let loaded = Config::load_with_overlay(&base_path, false).unwrap();
        let (_p, base) = start(loaded, 200);
        let g = generation(&base);
        let body = r#"{
            "room": {
                "enabled": true,
                "forecast_area": "130010",
                "history_hours": 12,
                "tiles": [
                    {"label": "リビング温度", "entity": "sensor.living_temp", "second": "sensor.living_hum", "warn": 28, "alert": 32, "trend_hours": 3}
                ]
            },
            "rotation": {
                "enabled": true,
                "pause_after_input_secs": 180,
                "steps": [
                    {"screen": "photo", "secs": 300, "skip_if_empty": false},
                    {"screen": "room", "secs": 60, "skip_if_empty": true}
                ]
            },
            "daidai": {"enabled": false, "video_max_fps": 15},
            "printer": {"enabled": false, "poll_secs": 10, "stale_secs": 30},
            "ui": {"start_screen": "room", "refresh_minutes": 10, "refresh_screens": ["status", "aircraft"]},
            "alerts": {"quake": true, "disaster": false, "disaster_radius_km": 40, "show_minutes": 3},
            "screen_power": {"idle_minutes": 15, "override_decay_minutes": 10},
            "power": {"price_per_kwh": 31.5},
            "cube": {"layout": "third", "fps": 20},
            "vrm": {"screens": ["photo"], "region": "right", "fps": 24}
        }"#;
        let (code, v) = put_overlay(&base, &g, body);
        assert_eq!(code, 204, "{v}");
        let ov = overview(&base);
        assert_eq!(ov["overlay"]["pending_restart"], true);
        assert_eq!(
            item(&ov, "room.tiles")["next"][0]["entity"],
            "sensor.living_temp"
        );
        assert_eq!(item(&ov, "room.tiles")["overlay"][0]["warn"], 28.0);
        assert_eq!(
            item(&ov, "rotation.steps")["next"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(item(&ov, "power.price_per_kwh")["next"], 31.5);
        assert_eq!(
            item(&ov, "ui.refresh_screens")["next"],
            json!(["status", "aircraft"])
        );
        // 取り消し(null)で一部だけ戻す
        let g2 = ov["overlay"]["generation"].as_str().unwrap();
        let (code, v) = put_overlay(
            &base,
            g2,
            r#"{"room":{"tiles":null},"rotation":{"steps":null}}"#,
        );
        assert_eq!(code, 204, "{v}");
        assert!(!fx.path("admin.toml").exists());
        let ov2 = overview(&base);
        assert_eq!(item(&ov2, "room.tiles")["overlay"], Value::Null);
        assert_eq!(item(&ov2, "room.tiles")["next"], json!([]));
    }

    #[test]
    fn ha_sensors_filters_isolates_and_does_not_block() {
        let fx = Fx::new("ha-sensors");
        fx.token("ha.token", "ha-secret-token-0123456789", 0o600);
        let d = fx.dir.display();

        // モック HA サーバー(1 回だけ返す)
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let ha_addr = listener.local_addr().unwrap();
        let ha_handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            assert!(req.starts_with("GET /api/states "), "{req}");
            assert!(
                req.to_ascii_lowercase()
                    .contains("authorization: bearer ha-secret-token-0123456789"),
                "{req}"
            );
            let payload = json!([
                {"entity_id": "person.alice", "state": "home", "attributes": {"latitude": 35.0, "longitude": 139.0}},
                {"entity_id": "lock.front_door", "state": "locked", "attributes": {"friendly_name": "玄関鍵"}},
                {"entity_id": "input_select.mode", "state": "auto", "attributes": {"options": ["auto"]}},
                {"entity_id": "sensor.invalid/path", "state": "1", "attributes": {}},
                {"entity_id": "sensor.status_text", "state": "MySecretWiFi", "attributes": {"friendly_name": "テキスト"}},
                {"entity_id": "sensor.offline_temp", "state": "Unavailable", "attributes": {"friendly_name": "オフライン"}},
                {"entity_id": "sensor.living_humidity", "state": "48", "attributes": {"friendly_name": "湿度", "unit_of_measurement": "%", "device_class": "humidity"}},
                {"entity_id": "sensor.living_temp", "state": "22.5", "attributes": {"friendly_name": "温度\u{202E}", "unit_of_measurement": "°C", "device_class": "temperature", "extra_secret": "do-not-expose"}}
            ])
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        });

        let text = format!(
            "[panel]\nenabled = true\nlisten = \"127.0.0.1:8790\"\ntoken_file = \"{d}/panel.token\"\n\
             [admin]\nenabled = true\ntoken_file = \"{d}/admin.token\"\noverlay_file = \"{d}/admin.toml\"\n\
             [home_assistant]\nurl = \"http://{ha_addr}\"\ntoken_file = \"{d}/ha.token\"\n"
        );
        let base_path = fx.path("config.toml");
        std::fs::write(&base_path, text).unwrap();
        let loaded = Config::load_with_overlay(&base_path, false).unwrap();
        let (_p, base) = start(loaded, 200);

        // 認証分離
        assert_eq!(get(&base, "/api/v1/admin/ha/sensors", None).0, 401);
        assert_eq!(
            get(&base, "/api/v1/admin/ha/sensors", Some(PANEL_TOKEN)).0,
            401
        );

        let (code, v) = get(&base, "/api/v1/admin/ha/sensors", Some(ADMIN_TOKEN));
        ha_handle.join().unwrap();
        assert_eq!(code, 200, "{v}");
        assert_eq!(v["configured"], true);
        assert_eq!(v["total"], 4);
        assert_eq!(v["truncated"], false);
        let sensors = v["sensors"].as_array().unwrap();
        let ids: Vec<&str> = sensors
            .iter()
            .map(|s| s["entity_id"].as_str().unwrap())
            .collect();
        // numeric + device_class 優先順(temperature -> humidity -> 非数値は名前順)
        assert_eq!(
            ids,
            [
                "sensor.living_temp",
                "sensor.living_humidity",
                "sensor.offline_temp",
                "sensor.status_text"
            ]
        );
        // 余分な属性や制御文字が落ち、非数値の任意 state は伏せられる(unavailable のみ保持)
        assert_eq!(sensors[0]["friendly_name"], "温度");
        assert!(sensors[0].get("extra_secret").is_none());
        assert_eq!(sensors[0]["numeric"], true);
        assert_eq!(sensors[2]["numeric"], false);
        assert_eq!(sensors[2]["state"], "unavailable");
        assert_eq!(sensors[3]["numeric"], false);
        assert_eq!(sensors[3]["state"], Value::Null);
        let raw_json = v.to_string();
        assert!(!raw_json.contains("ha-secret-token"));
        assert!(!raw_json.contains("person.alice"));
        assert!(!raw_json.contains("do-not-expose"));
        assert!(!raw_json.contains("MySecretWiFi"));
    }

    #[test]
    fn ha_sensors_unconfigured_redirect_busy_and_nonblocking() {
        // 1. 未設定
        let fx = Fx::new("ha-unconf");
        let base_path = fx.path("config.toml");
        std::fs::write(
            &base_path,
            format!(
                "[panel]\nenabled = true\nlisten = \"127.0.0.1:8790\"\ntoken_file = \"{d}/panel.token\"\n\
                 [admin]\nenabled = true\ntoken_file = \"{d}/admin.token\"\noverlay_file = \"{d}/admin.toml\"\n",
                d = fx.dir.display()
            ),
        )
        .unwrap();
        let loaded = Config::load_with_overlay(&base_path, false).unwrap();
        let (_p, base) = start(loaded, 200);
        let (code, v) = get(&base, "/api/v1/admin/ha/sensors", Some(ADMIN_TOKEN));
        assert_eq!(code, 200, "{v}");
        assert_eq!(v, json!({"configured": false, "sensors": []}));

        // 2. 302 リダイレクトは追わない
        let fx2 = Fx::new("ha-redir");
        fx2.token("ha.token", "ha-secret-token-0123456789", 0o600);
        let redir_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let redir_addr = redir_listener.local_addr().unwrap();
        let redir_thread = std::thread::spawn(move || {
            let (mut s, _) = redir_listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let _ = s.write_all(
                b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        });
        let base_path2 = fx2.path("config.toml");
        std::fs::write(
            &base_path2,
            format!(
                "[panel]\nenabled = true\nlisten = \"127.0.0.1:8790\"\ntoken_file = \"{d}/panel.token\"\n\
                 [admin]\nenabled = true\ntoken_file = \"{d}/admin.token\"\noverlay_file = \"{d}/admin.toml\"\n\
                 [home_assistant]\nurl = \"http://{redir_addr}\"\ntoken_file = \"{d}/ha.token\"\n",
                d = fx2.dir.display()
            ),
        )
        .unwrap();
        let loaded2 = Config::load_with_overlay(&base_path2, false).unwrap();
        let (_p2, base2) = start(loaded2, 200);
        let (code, v) = get(&base2, "/api/v1/admin/ha/sensors", Some(ADMIN_TOKEN));
        redir_thread.join().unwrap();
        assert_eq!(code, 502, "{v}");
        assert!(v["error"].as_str().unwrap().contains("リダイレクト"));

        // 3. 遅い HA でも panel の input と overview を塞がず、同時 2 本目は 429
        let fx3 = Fx::new("ha-slow");
        fx3.token("ha.token", "ha-secret-token-0123456789", 0o600);
        let slow_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let slow_addr = slow_listener.local_addr().unwrap();
        let (release_tx, release_rx) = channel();
        let slow_thread = std::thread::spawn(move || {
            let (mut s, _) = slow_listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let _ = release_rx.recv_timeout(Duration::from_secs(3));
            let _ = s.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n[]",
            );
        });
        let base_path3 = fx3.path("config.toml");
        std::fs::write(
            &base_path3,
            format!(
                "[panel]\nenabled = true\nlisten = \"127.0.0.1:8790\"\ntoken_file = \"{d}/panel.token\"\n\
                 [admin]\nenabled = true\ntoken_file = \"{d}/admin.token\"\noverlay_file = \"{d}/admin.toml\"\n\
                 [home_assistant]\nurl = \"http://{slow_addr}\"\ntoken_file = \"{d}/ha.token\"\n",
                d = fx3.dir.display()
            ),
        )
        .unwrap();
        let loaded3 = Config::load_with_overlay(&base_path3, false).unwrap();
        let (p3, base3) = start(loaded3, 200);
        let b1 = base3.clone();
        let first =
            std::thread::spawn(move || get(&b1, "/api/v1/admin/ha/sensors", Some(ADMIN_TOKEN)));
        std::thread::sleep(Duration::from_millis(120));
        // 2 本目はすぐ 429
        let (code2, _) = get(&base3, "/api/v1/admin/ha/sensors", Some(ADMIN_TOKEN));
        assert_eq!(code2, 429);
        // overview と panel input は塞がれない
        let t0 = Instant::now();
        assert_eq!(
            get(&base3, "/api/v1/admin/overview", Some(ADMIN_TOKEN)).0,
            200
        );
        panel_input_is_not_blocked(&p3, &base3, t0);
        let _ = release_tx.send(());
        assert_eq!(first.join().unwrap().0, 200);
        slow_thread.join().unwrap();
    }

    #[test]
    fn overview_refreshes_file_values_and_context_after_base_edit() {
        let fx = Fx::new("m2-base-edit");
        let base_path = fx.base("", "[aircraft]\npoll_secs = 5\n");
        let loaded = Config::load_with_overlay(&base_path, false).unwrap();
        let (_p, base) = start(loaded, 200);
        let v1 = overview(&base);
        assert_eq!(item(&v1, "aircraft.poll_secs")["file"], 5);
        assert_eq!(item(&v1, "aircraft.poll_secs")["effective"], 5);
        assert_eq!(v1["context"]["printer_host_configured"], false);
        assert_eq!(v1["context"]["vrm_model_configured"], false);

        // 起動後に設定ファイルを SSH などで変更する
        fx.base(
            "",
            "[aircraft]\npoll_secs = 10\n[printer]\nhost = \"192.0.2.40\"\n[vrm]\nmodel = \"/tmp/model.vrm\"\n",
        );
        let v2 = overview(&base);
        assert_eq!(item(&v2, "aircraft.poll_secs")["file"], 10);
        assert_eq!(item(&v2, "aircraft.poll_secs")["next"], 10);
        assert_eq!(item(&v2, "aircraft.poll_secs")["effective"], 5);
        assert_eq!(v2["overlay"]["pending_restart"], true);
        assert_eq!(v2["context"]["printer_host_configured"], true);
        assert_eq!(v2["context"]["vrm_model_configured"], true);
    }

    #[test]
    fn put_rejects_u64_max_and_upper_bounds_with_400() {
        let fx = Fx::new("s6-bounds");
        let base_path = fx.base("", "");
        let loaded = Config::load_with_overlay(&base_path, false).unwrap();
        let (_p, base) = start(loaded, 200);
        let g = generation(&base);
        for overlay in [
            r#"{"screen_power":{"idle_minutes":18446744073709551615}}"#,
            r#"{"geoframe":{"photo_interval_secs":18446744073709551615}}"#,
            r#"{"geoframe":{"photo_interval_secs":86401}}"#,
            r#"{"room":{"poll_secs":3601}}"#,
            r#"{"alerts":{"show_minutes":1441}}"#,
            r#"{"rotation":{"pause_after_input_secs":86401}}"#,
            r#"{"ui":{"refresh_minutes":1441}}"#,
        ] {
            let (code, v) = put_overlay(&base, &g, overlay);
            assert_eq!(code, 400, "{overlay}: {v}");
        }
        assert!(overlay_bytes(&fx).is_none());
    }

    #[test]
    fn ha_sensors_truncates_at_500_and_handles_bad_responses() {
        fn serve_once(status_line: &str, body: String) -> SocketAddr {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let line = status_line.to_string();
            std::thread::spawn(move || {
                if let Ok((mut s, _)) = listener.accept() {
                    let mut buf = [0u8; 1024];
                    let _ = s.read(&mut buf);
                    let resp = format!(
                        "{line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes());
                }
            });
            addr
        }

        let fx = Fx::new("ha-trunc");
        fx.token("ha.token", "ha-secret-token-0123456789", 0o600);
        let d = fx.dir.display();

        let many: Vec<Value> = (0..505)
            .map(|i| {
                json!({
                    "entity_id": format!("sensor.s_{i:04}"),
                    "state": format!("{i}"),
                    "attributes": {"friendly_name": format!("S{i:04}")},
                })
            })
            .collect();
        let addr_many = serve_once("HTTP/1.1 200 OK", json!(many).to_string());
        let base_path = fx.path("config.toml");
        std::fs::write(
            &base_path,
            format!(
                "[panel]\nenabled = true\nlisten = \"127.0.0.1:8790\"\ntoken_file = \"{d}/panel.token\"\n\
                 [admin]\nenabled = true\ntoken_file = \"{d}/admin.token\"\noverlay_file = \"{d}/admin.toml\"\n\
                 [home_assistant]\nurl = \"http://{addr_many}\"\ntoken_file = \"{d}/ha.token\"\n"
            ),
        )
        .unwrap();
        let loaded = Config::load_with_overlay(&base_path, false).unwrap();
        let (_p, base) = start(loaded, 200);
        let (code, v) = get(&base, "/api/v1/admin/ha/sensors", Some(ADMIN_TOKEN));
        assert_eq!(code, 200, "{v}");
        assert_eq!(v["total"], 505);
        assert_eq!(v["truncated"], true);
        assert_eq!(v["sensors"].as_array().unwrap().len(), 500);

        let addr_bad_json = serve_once("HTTP/1.1 200 OK", "not-json".into());
        let mut loaded_bad = Config::load_with_overlay(&base_path, false).unwrap();
        loaded_bad.effective.home_assistant.url = format!("http://{addr_bad_json}");
        let (_p2, base2) = start(loaded_bad, 200);
        let (code, v) = get(&base2, "/api/v1/admin/ha/sensors", Some(ADMIN_TOKEN));
        assert_eq!(code, 502, "{v}");
        assert!(v["error"].as_str().unwrap().contains("JSON"));

        let addr_500 = serve_once("HTTP/1.1 500 Internal Server Error", "secret error".into());
        let mut loaded_500 = Config::load_with_overlay(&base_path, false).unwrap();
        loaded_500.effective.home_assistant.url = format!("http://{addr_500}");
        let (_p3, base3) = start(loaded_500, 200);
        let (code, v) = get(&base3, "/api/v1/admin/ha/sensors", Some(ADMIN_TOKEN));
        assert_eq!(code, 502, "{v}");
        assert!(v["error"].as_str().unwrap().contains("HTTP 500"));
        assert!(!v.to_string().contains("secret error"));
    }
}
