//! ローカル LLM の状態(本体ホストの `llm-manager` の `GET /status`)の取得と読み取り。読むだけで、操作はしない。
//!
//! 取得は専用のスレッド(`start`)。短いタイムアウトと本文の大きさの上限をつけ、描画の実行ループは止めない。
//! 最後に読めた値を残し、古さで 3 状態に分ける: 新しい / 古い(値と経過時間を出し続ける)/ 取れない
//! (一度も読めていない・長く読めていない)。
//!
//! 読み取りは `serde_json::Value` から項目ごとに拾う。知らない項目・知らない状態が増えても全体は読める
//! (`llm-manager` の型は `deny_unknown_fields` だが、こちらは表示するだけなので寛容にする)。
//! `probe`(実際の推論を試した結果)は任意で、無い・形が違うときは無いものとして扱う。
use crate::config::ConfigLlm;
use crate::screen::{Provider, World};
use chrono::{DateTime, FixedOffset, Utc};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 応答の大きさの上限。
pub const MAX_BODY_BYTES: u64 = 256 * 1024;
/// 1 回の取得の時間の上限。
const TIMEOUT: Duration = Duration::from_secs(3);
/// 取り込むサービス・推論の結果の上限。
const MAX_ITEMS: usize = 32;
const MAX_NAME_CHARS: usize = 64;
/// 「取れない」にするまでの最短の時間。
const GONE_MIN: Duration = Duration::from_secs(300);
/// 常駐が戻るのを待つ時間。ふつうは 10 秒ほどで戻る。
const RESTORE_LIMIT: Duration = Duration::from_secs(180);

/// `services[].state`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SvcState {
    Running,
    Starting,
    Stopping,
    Stopped,
    Failed,
    /// `unknown` と、こちらが知らない値
    Unknown,
}

impl SvcState {
    fn parse(s: &str) -> Self {
        match s {
            "running" => Self::Running,
            "starting" => Self::Starting,
            "stopping" => Self::Stopping,
            "stopped" => Self::Stopped,
            "failed" => Self::Failed,
            _ => Self::Unknown,
        }
    }
}

/// 推論を試した結果の `state`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeState {
    Ok,
    Paused,
    Slow,
    Failed,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeResult {
    pub id: String,
    pub state: ProbeState,
    pub problem: Option<String>,
    /// "gpu" / "cpu"
    pub device: Option<String>,
    pub ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    pub generated_at: Option<DateTime<FixedOffset>>,
    pub results: Vec<ProbeResult>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Gpu {
    pub vram_used_mib: Option<u64>,
    pub vram_total_mib: Option<u64>,
    pub util_pct: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    pub id: String,
    pub state: SvcState,
    pub models: Vec<String>,
}

/// `/status` の 1 回分。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmData {
    pub gpu: Option<Gpu>,
    pub residents: Vec<Service>,
    pub on_demand: Vec<Service>,
    pub active_profile: Option<String>,
    pub lease_count: u64,
    pub lease_paused: Vec<String>,
    /// lease が 0 になって、常駐を戻すのを待っている
    pub restore_pending: bool,
    /// 戻す予定の時刻を `RESTORE_LIMIT` より過ぎた(`llm-manager` は戻るまで `paused` に残してやり直す)
    pub restore_overdue: bool,
    pub lease_owners: Vec<String>,
    pub probe: Option<Probe>,
    /// 受け取った時点ですでに経っていた時間(`generated_at` が古い = `llm-manager` の収集が止まっている)
    pub initial_age: Duration,
}

/// 常駐 1 つの見え方。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResidentStatus {
    Running,
    Starting,
    Stopping,
    /// lease・オンデマンドのモデルのために止めてある(予定どおり。異常ではない)
    Paused,
    Stopped,
    Failed,
    /// 動いているが、推論の確認が遅い
    Slow,
    /// 動いているが、推論の確認が失敗した
    ProbeFailed,
    Unknown,
}

impl ResidentStatus {
    pub fn is_fault(self) -> bool {
        matches!(
            self,
            Self::Stopped | Self::Failed | Self::Slow | Self::ProbeFailed
        )
    }
}

impl LlmData {
    pub fn probe_result(&self, id: &str) -> Option<&ProbeResult> {
        self.probe.as_ref()?.results.iter().find(|r| r.id == id)
    }

    /// lease が止めている常駐か。猶予中(戻す前)は `stopped` のものだけ(戻すのに失敗した `failed` は異常)。
    fn is_paused(&self, s: &Service) -> bool {
        self.lease_paused.contains(&s.id)
            && match s.state {
                SvcState::Stopped => {
                    self.lease_count > 0 || (self.restore_pending && !self.restore_overdue)
                }
                SvcState::Failed | SvcState::Stopping => self.lease_count > 0,
                _ => false,
            }
    }

    pub fn resident_status(&self, s: &Service) -> ResidentStatus {
        if self.is_paused(s) {
            return ResidentStatus::Paused;
        }
        match s.state {
            SvcState::Stopped => ResidentStatus::Stopped,
            SvcState::Failed => ResidentStatus::Failed,
            // 起動を繰り返しているだけで、戻れていない
            SvcState::Starting | SvcState::Stopping
                if self.restore_overdue && self.lease_paused.contains(&s.id) =>
            {
                ResidentStatus::Failed
            }
            SvcState::Starting => ResidentStatus::Starting,
            SvcState::Stopping => ResidentStatus::Stopping,
            state => match (state, self.probe_result(&s.id).map(|r| r.state)) {
                (_, Some(ProbeState::Failed)) => ResidentStatus::ProbeFailed,
                (_, Some(ProbeState::Slow)) => ResidentStatus::Slow,
                (SvcState::Running, _) => ResidentStatus::Running,
                _ => ResidentStatus::Unknown,
            },
        }
    }

    /// 今動いているオンデマンドのモデル。
    pub fn active_on_demand(&self) -> Option<&str> {
        self.active_profile.as_deref().or_else(|| {
            self.on_demand
                .iter()
                .find(|s| matches!(s.state, SvcState::Running | SvcState::Starting))
                .map(|s| s.id.as_str())
        })
    }

    /// 異常のある id(常駐と、動いているオンデマンドの推論の確認)。
    pub fn faults(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .residents
            .iter()
            .filter(|s| self.resident_status(s).is_fault())
            .map(|s| s.id.clone())
            .collect();
        if let Some(id) = self.active_on_demand()
            && self
                .probe_result(id)
                .is_some_and(|r| matches!(r.state, ProbeState::Slow | ProbeState::Failed))
            && !out.iter().any(|f| f == id)
        {
            out.push(id.to_string());
        }
        out
    }

    pub fn any_paused(&self) -> bool {
        self.residents.iter().any(|s| self.is_paused(s))
    }
}

/// 表示する文字列: 制御文字を空白にして長さを切る。
fn clean(s: &str) -> String {
    let flat: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    flat.trim().chars().take(MAX_NAME_CHARS).collect()
}

fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(clean)
        .filter(|s| !s.is_empty())
}

fn list<'a>(v: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    v.get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(MAX_ITEMS)
}

fn rfc3339(v: &Value, key: &str) -> Option<DateTime<FixedOffset>> {
    DateTime::parse_from_rfc3339(v.get(key)?.as_str()?).ok()
}

fn parse_probe(v: &Value) -> Option<Probe> {
    if v.get("schema").and_then(Value::as_u64) != Some(1) {
        return None;
    }
    v.get("results")?.as_array()?;
    let results = list(v, "results")
        .filter_map(|r| {
            Some(ProbeResult {
                id: text(r, "id")?,
                state: match r.get("state").and_then(Value::as_str) {
                    Some("ok") => ProbeState::Ok,
                    Some("paused") => ProbeState::Paused,
                    Some("slow") => ProbeState::Slow,
                    Some("failed") => ProbeState::Failed,
                    _ => ProbeState::Unknown,
                },
                problem: text(r, "problem"),
                device: text(r, "device"),
                ms: r
                    .get("ms")
                    .and_then(Value::as_f64)
                    .filter(|m| m.is_finite() && *m >= 0.0)
                    .map(|m| m.round() as u64),
            })
        })
        .collect();
    Some(Probe {
        generated_at: rfc3339(v, "generated_at"),
        results,
    })
}

/// `/status` の JSON を読む。`services` の配列が無ければ失敗(別のものが答えている)。
/// `now` は受け取った時刻(`generated_at` からの経過を求める)。
pub fn parse_status(body: &str, now: DateTime<Utc>) -> Result<LlmData, String> {
    let root: Value =
        serde_json::from_str(body).map_err(|e| format!("JSON として読めない: {e}"))?;
    if !root.get("services").is_some_and(Value::is_array) {
        return Err("services の配列が無い".into());
    }
    let mut residents = Vec::new();
    let mut on_demand = Vec::new();
    for s in list(&root, "services") {
        let Some(id) = text(s, "id") else { continue };
        let service = Service {
            id,
            state: SvcState::parse(s.get("state").and_then(Value::as_str).unwrap_or("")),
            models: list(s, "models").filter_map(|m| text(m, "name")).collect(),
        };
        match s.get("role").and_then(Value::as_str) {
            Some("resident") => residents.push(service),
            Some("on-demand") => on_demand.push(service),
            _ => {}
        }
    }
    let gpu = root.get("gpu").filter(|g| g.is_object()).map(|g| Gpu {
        vram_used_mib: g.get("vram_used_mib").and_then(Value::as_u64),
        vram_total_mib: g.get("vram_total_mib").and_then(Value::as_u64),
        util_pct: g.get("util_pct").and_then(Value::as_u64),
    });
    let lease = root.get("lease").cloned().unwrap_or(Value::Null);
    let lease_count = lease.get("count").and_then(Value::as_u64).unwrap_or(0);
    Ok(LlmData {
        gpu,
        residents,
        on_demand,
        active_profile: text(&root, "active_profile"),
        lease_count,
        lease_paused: list(&lease, "paused")
            .filter_map(Value::as_str)
            .map(clean)
            .collect(),
        restore_pending: lease.get("restore_at").is_some_and(Value::is_string),
        restore_overdue: lease_count == 0
            && rfc3339(&lease, "restore_at")
                .and_then(|t| (now - t.with_timezone(&Utc)).to_std().ok())
                .is_some_and(|late| late > RESTORE_LIMIT),
        lease_owners: list(&lease, "holders")
            .filter_map(|h| text(h, "owner"))
            .collect(),
        probe: root.get("probe").and_then(parse_probe),
        initial_age: rfc3339(&root, "generated_at")
            .and_then(|t| (now - t.with_timezone(&Utc)).to_std().ok())
            .unwrap_or_default(),
    })
}

/// 値の新しさ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freshness {
    Fresh,
    /// 最後に読めた値が古い(中身は経過時間)
    Stale(Duration),
    Unavailable,
}

/// 画面とパネルが読む最新値。`World::llm` に写される。
#[derive(Debug, Clone, Default)]
pub struct LlmSnapshot {
    pub data: Option<Arc<LlmData>>,
    pub received: Option<Instant>,
    pub poll: Duration,
}

impl LlmSnapshot {
    /// 3 回分の取得(と 1 回の時間切れ)より古ければ「古い」。
    fn stale_after(&self) -> Duration {
        self.poll * 3 + TIMEOUT
    }

    fn gone_after(&self) -> Duration {
        (self.poll * 20).max(GONE_MIN)
    }

    pub fn age(&self, now: Instant) -> Option<Duration> {
        Some(now.saturating_duration_since(self.received?) + self.data.as_ref()?.initial_age)
    }

    pub fn freshness(&self, now: Instant) -> Freshness {
        match self.age(now) {
            None => Freshness::Unavailable,
            Some(a) if a > self.gone_after() => Freshness::Unavailable,
            Some(a) if a > self.stale_after() => Freshness::Stale(a),
            Some(_) => Freshness::Fresh,
        }
    }

    /// 操作パネルの `llm` ブロック(docs/panel/DESIGN.md)。経過秒のように毎回変わる値は入れない。
    pub fn panel_block(&self, now: Instant) -> Value {
        let freshness = self.freshness(now);
        let data = match (&self.data, freshness) {
            (Some(d), Freshness::Fresh | Freshness::Stale(_)) => d,
            _ => {
                return json!({"state": "unavailable", "active": null, "paused": false, "faults": []});
            }
        };
        let faults = data.faults();
        let unknown = data
            .residents
            .iter()
            .any(|s| data.resident_status(s) == ResidentStatus::Unknown);
        let ok = freshness == Freshness::Fresh && faults.is_empty() && !unknown;
        json!({
            "state": if ok { "ok" } else { "warn" },
            "active": data.active_on_demand(),
            "paused": data.any_paused(),
            "faults": faults,
        })
    }
}

type Waker = Arc<dyn Fn() + Send + Sync>;

/// 取得のスレッドと、画面・操作パネルで共有する置き場。
pub struct LlmBoard {
    snap: Mutex<LlmSnapshot>,
    waker: Mutex<Option<Waker>>,
}

impl LlmBoard {
    pub fn new(poll: Duration) -> Self {
        Self {
            snap: Mutex::new(LlmSnapshot {
                poll,
                ..LlmSnapshot::default()
            }),
            waker: Mutex::new(None),
        }
    }

    pub fn snapshot(&self) -> LlmSnapshot {
        self.snap.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn put(&self, data: LlmData, now: Instant) {
        let mut g = self.snap.lock().unwrap_or_else(|e| e.into_inner());
        g.data = Some(Arc::new(data));
        g.received = Some(now);
    }

    pub fn panel_block(&self, now: Instant) -> Value {
        self.snapshot().panel_block(now)
    }

    /// パネルのブロックが変わったときに呼ぶもの(SSE へ送らせる)。
    pub fn set_waker(&self, waker: Waker) {
        *self.waker.lock().unwrap_or_else(|e| e.into_inner()) = Some(waker);
    }

    fn wake(&self) {
        let w = self.waker.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(w) = w {
            w();
        }
    }
}

/// HTTP の取得。環境のプロキシは使わない(loopback だけ)。リダイレクトは追わない。
fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .max_redirects(0)
        .http_status_as_error(false)
        .proxy(None)
        .build()
        .into()
}

fn fetch(agent: &ureq::Agent, url: &str) -> Result<LlmData, String> {
    let mut res = agent.get(url).call().map_err(|e| e.to_string())?;
    let status = res.status().as_u16();
    if status != 200 {
        return Err(format!("HTTP {status}"));
    }
    let body = res
        .body_mut()
        .with_config()
        .limit(MAX_BODY_BYTES)
        .read_to_string()
        .map_err(|e| e.to_string())?;
    parse_status(&body, Utc::now())
}

/// 取得を始める。無効なら None。
pub fn start(cfg: &ConfigLlm) -> Option<Arc<LlmBoard>> {
    if !cfg.enabled {
        return None;
    }
    let poll = Duration::from_secs(cfg.poll_secs.max(1));
    let board = Arc::new(LlmBoard::new(poll));
    let out = board.clone();
    let url = cfg.url.clone();
    let spawned = std::thread::Builder::new()
        .name("llm".into())
        .spawn(move || {
            let agent = http_agent();
            let mut last_error: Option<String> = None;
            let mut last_block: Option<Value> = None;
            loop {
                let error = match fetch(&agent, &url) {
                    Ok(data) => {
                        out.put(data, Instant::now());
                        None
                    }
                    Err(e) => Some(e),
                };
                // 理由が変わったときだけ書く
                if error != last_error {
                    match &error {
                        Some(why) => eprintln!("llm: 状態を取得できない(再試行を続ける): {why}"),
                        None => eprintln!("llm: 状態を取得できた"),
                    }
                    last_error = error;
                }
                // 取得できない間も、「古い」「取れない」への移り変わりはここで知らせる
                let block = out.panel_block(Instant::now());
                if last_block.as_ref() != Some(&block) {
                    last_block = Some(block);
                    out.wake();
                }
                std::thread::sleep(poll);
            }
        });
    if let Err(e) = spawned {
        eprintln!("llm: スレッドを起動できない: {e}");
        return None;
    }
    Some(board)
}

/// 最新値を毎周期 `World::llm` に写す。ブロックしない。
pub struct LlmProvider {
    board: Arc<LlmBoard>,
}

impl LlmProvider {
    pub fn new(board: Arc<LlmBoard>) -> Self {
        Self { board }
    }
}

impl Provider for LlmProvider {
    fn update(&mut self, world: &mut World) {
        // 書き込み中なら前回の値のまま
        if let Ok(g) = self.board.snap.try_lock() {
            world.llm = g.clone();
        }
    }
}

/// 試験と `png` の見本に使う応答(形は `llm-manager` の `/status`。値は作ったもの)。
pub mod sample {
    use serde_json::{Value, json};

    fn service(id: &str, role: &str, state: &str, models: &[&str]) -> Value {
        let models: Vec<Value> = models
            .iter()
            .map(|n| json!({"name": n, "loaded": true}))
            .collect();
        json!({"id": id, "kind": "systemd-user", "role": role, "state": state, "detail": null,
               "models": if models.is_empty() { Value::Null } else { Value::Array(models) }, "live": null})
    }

    /// 常駐 4 つが動いている。
    pub fn normal() -> Value {
        json!({
            "schema_version": 1,
            "generated_at": "2026-01-01T12:00:00+09:00",
            "host": "sample",
            "control_enabled": true,
            "gpu": {"index": 0, "name": "Sample GPU", "vram_used_mib": 9108, "vram_total_mib": 16311,
                    "util_pct": 12, "processes": []},
            "services": [
                service("vl", "resident", "running", &["qwen3-vl-4b-q4_k_m"]),
                service("decision", "resident", "running", &["d3-lite"]),
                service("speech", "resident", "running",
                        &["Irodori-TTS-v4.1-Small-MF", "Qwen3-ASR-0.6B", "silero-vad"]),
                service("embed", "resident", "running", &["embeddinggemma-2-bf16"]),
                service("strata-swift-iq2_xs", "on-demand", "stopped", &[]),
            ],
            "active_profile": null,
            "lease": {"count": 0, "paused": [], "restore_at": null, "holders": []},
            "last_action": null,
            "probe": {"schema": 1, "generated_at": "2026-01-01T09:00:00+09:00", "results": [
                {"id": "speech", "state": "ok", "problem": null, "device": "gpu", "first_ms": 180, "ms": 640, "limit_ms": 3000},
                {"id": "vl", "state": "ok", "problem": null, "device": "gpu", "first_ms": 420, "ms": 1850, "limit_ms": 8000},
                {"id": "decision", "state": "ok", "problem": null, "device": "cpu", "first_ms": 90, "ms": 310, "limit_ms": 2000},
                {"id": "embed", "state": "ok", "problem": null, "device": "gpu", "first_ms": null, "ms": 45, "limit_ms": 1000}
            ]}
        })
    }

    /// オンデマンドのモデルが動いていて、GPU の常駐は止めてある(判定は CPU なので動き続ける)。
    pub fn on_demand() -> Value {
        let mut v = normal();
        for i in [0, 2, 3] {
            v["services"][i]["state"] = json!("stopped");
            v["services"][i]["models"] = Value::Null;
        }
        v["services"][4]["state"] = json!("running");
        v["services"][4]["models"] = json!([{"name": "swift-1.5-iq2_xs", "loaded": true}]);
        v["active_profile"] = json!("strata-swift-iq2_xs");
        v["gpu"]["vram_used_mib"] = json!(15420);
        v["gpu"]["util_pct"] = json!(96);
        v["lease"] = json!({"count": 1, "paused": ["vl", "speech", "embed"], "restore_at": null,
            "holders": [{"owner": "switch:strata-swift-iq2_xs", "pid": null, "since": "2026-01-01T11:40:00+09:00"}]});
        v
    }

    /// 常駐の 1 つが落ち、1 つは推論が遅く、1 つは推論に失敗した。
    pub fn fault() -> Value {
        let mut v = normal();
        v["services"][2]["state"] = json!("failed");
        v["services"][2]["models"] = Value::Null;
        v["probe"]["results"][1] = json!({"id": "vl", "state": "slow", "problem": "上限を超えた", "device": "cpu", "ms": 12400, "limit_ms": 8000});
        v["probe"]["results"][3] = json!({"id": "embed", "state": "failed", "problem": "runs without the GPU", "device": null, "ms": null, "limit_ms": 1000});
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-01-01T12:00:00+09:00")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn parse(v: &Value) -> LlmData {
        parse_status(&v.to_string(), now()).unwrap()
    }

    fn snap(v: &Value, age: u64, at: Instant) -> LlmSnapshot {
        LlmSnapshot {
            data: Some(Arc::new(parse(v))),
            received: at.checked_sub(Duration::from_secs(age)),
            poll: Duration::from_secs(5),
        }
    }

    fn statuses(d: &LlmData) -> Vec<ResidentStatus> {
        d.residents.iter().map(|s| d.resident_status(s)).collect()
    }

    #[test]
    fn parses_the_sample() {
        let d = parse(&sample::normal());
        assert_eq!(d.residents.len(), 4);
        assert_eq!(d.on_demand.len(), 1);
        assert_eq!(d.residents[2].models.len(), 3);
        assert_eq!(d.gpu.as_ref().unwrap().vram_total_mib, Some(16311));
        assert_eq!(
            d.probe_result("decision").unwrap().device.as_deref(),
            Some("cpu")
        );
        assert_eq!(statuses(&d), [ResidentStatus::Running; 4]);
        assert!(d.faults().is_empty() && !d.any_paused());
        assert_eq!(d.active_on_demand(), None);
    }

    #[test]
    fn probe_is_optional_and_unknown_things_do_not_break_parsing() {
        let mut v = sample::normal();
        v.as_object_mut().unwrap().remove("probe");
        assert!(parse(&v).probe.is_none());
        for bad in [
            json!(null),
            json!("x"),
            json!({"schema": 2, "results": []}),
            json!({"schema": 1}),
        ] {
            v["probe"] = bad.clone();
            assert!(parse(&v).probe.is_none(), "{bad}");
        }
        v["probe"] = json!({"schema": 1, "results": [{"state": "ok"}, {"id": "vl", "state": "new", "extra": 1}]});
        assert_eq!(parse(&v).probe.unwrap().results.len(), 1);
        v["new_field"] = json!({"a": 1});
        v["schema_version"] = json!(9);
        v["services"][0]["state"] = json!("hibernating");
        v["services"][1]["role"] = json!("new-role");
        v["gpu"] = json!(null);
        v["lease"] = json!(null);
        let d = parse(&v);
        assert_eq!(d.residents.len(), 3);
        assert_eq!(statuses(&d)[0], ResidentStatus::Unknown);
        assert!(d.gpu.is_none() && d.faults().is_empty());
        // 別のものが答えている・壊れている
        for body in ["", "{", "[]", "{}", r#"{"services":1}"#] {
            assert!(parse_status(body, now()).is_err(), "{body:?}");
        }
    }

    #[test]
    fn residents_paused_by_a_lease_are_not_faults() {
        let d = parse(&sample::on_demand());
        let (paused, running) = (ResidentStatus::Paused, ResidentStatus::Running);
        assert_eq!(statuses(&d), [paused, running, paused, paused]);
        assert!(d.faults().is_empty() && d.any_paused());
        assert_eq!(d.active_on_demand(), Some("strata-swift-iq2_xs"));
        // lease が無いのに止まっていれば異常
        let mut v = sample::on_demand();
        v["lease"] = json!({"count": 0, "paused": [], "restore_at": null, "holders": []});
        assert_eq!(parse(&v).faults(), ["vl", "speech", "embed"]);
        // 猶予中(戻す前)は予定どおり。戻すのに失敗した failed は異常
        v["lease"] = json!({"count": 0, "paused": ["vl", "speech"], "restore_at": "2026-01-01T12:01:00+09:00", "holders": []});
        v["services"][2]["state"] = json!("failed");
        let d = parse(&v);
        assert_eq!(statuses(&d)[0], ResidentStatus::Paused);
        assert_eq!(d.faults(), ["speech", "embed"]);
        // 予定から 3 分たっても戻らなければ異常(起動を繰り返しているものも)
        v["lease"]["restore_at"] = json!("2026-01-01T11:57:00+09:00");
        assert_eq!(statuses(&parse(&v))[0], ResidentStatus::Paused);
        v["lease"]["restore_at"] = json!("2026-01-01T11:56:59+09:00");
        assert_eq!(statuses(&parse(&v))[0], ResidentStatus::Stopped);
        v["services"][0]["state"] = json!("starting");
        assert_eq!(parse(&v).faults(), ["vl", "speech", "embed"]);
        // lease が止めていないもの(人が止めた)は、lease があっても異常
        let mut v = sample::on_demand();
        v["lease"]["paused"] = json!(["vl"]);
        assert_eq!(parse(&v).faults(), ["speech", "embed"]);
    }

    #[test]
    fn faults_come_from_state_and_probe() {
        let d = parse(&sample::fault());
        assert_eq!(
            statuses(&d),
            [
                ResidentStatus::Slow,
                ResidentStatus::Running,
                ResidentStatus::Failed,
                ResidentStatus::ProbeFailed
            ]
        );
        assert_eq!(d.faults(), ["vl", "speech", "embed"]);
        // 一時停止中の常駐の古い推論の失敗は数えない
        let mut v = sample::on_demand();
        v["probe"] = sample::fault()["probe"].clone();
        assert!(parse(&v).faults().is_empty());
    }

    #[test]
    fn freshness_has_three_states() {
        let at = Instant::now() + Duration::from_secs(100_000);
        let v = sample::normal();
        assert_eq!(LlmSnapshot::default().freshness(at), Freshness::Unavailable);
        assert_eq!(snap(&v, 0, at).freshness(at), Freshness::Fresh);
        assert_eq!(snap(&v, 18, at).freshness(at), Freshness::Fresh);
        assert_eq!(
            snap(&v, 19, at).freshness(at),
            Freshness::Stale(Duration::from_secs(19))
        );
        assert_eq!(snap(&v, 301, at).freshness(at), Freshness::Unavailable);
        // 応答はあるが中身が古い(収集が止まっている)
        let mut old = sample::normal();
        old["generated_at"] = json!("2026-01-01T11:59:00+09:00");
        assert_eq!(
            snap(&old, 0, at).freshness(at),
            Freshness::Stale(Duration::from_secs(60))
        );
    }

    #[test]
    fn panel_block_summarizes_the_state() {
        let at = Instant::now() + Duration::from_secs(100_000);
        let unavailable =
            json!({"state": "unavailable", "active": null, "paused": false, "faults": []});
        assert_eq!(LlmSnapshot::default().panel_block(at), unavailable);
        assert_eq!(
            snap(&sample::normal(), 400, at).panel_block(at),
            unavailable
        );
        assert_eq!(
            snap(&sample::normal(), 0, at).panel_block(at),
            json!({"state": "ok", "active": null, "paused": false, "faults": []})
        );
        assert_eq!(
            snap(&sample::normal(), 60, at).panel_block(at)["state"],
            "warn"
        );
        assert_eq!(
            snap(&sample::on_demand(), 0, at).panel_block(at),
            json!({"state": "ok", "active": "strata-swift-iq2_xs", "paused": true, "faults": []})
        );
        let b = snap(&sample::fault(), 0, at).panel_block(at);
        assert_eq!(b["state"], "warn");
        assert_eq!(b["faults"], json!(["vl", "speech", "embed"]));
    }

    #[test]
    fn disabled_does_not_start() {
        assert!(start(&ConfigLlm::default()).is_none());
    }

    /// 本物の HTTP: 200 は読み、404・リダイレクト・大きすぎる本文は失敗にする。
    #[test]
    fn fetch_reads_over_http_and_refuses_bad_responses() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}/status", server.server_addr().to_ip().unwrap());
        let body = sample::normal().to_string();
        let t = std::thread::spawn(move || {
            let big = " ".repeat(MAX_BODY_BYTES as usize + 1);
            for (code, text) in [
                (200, body.clone()),
                (404, body),
                (302, String::new()),
                (200, big),
            ] {
                let req = server.recv().unwrap();
                let _ = req.respond(tiny_http::Response::from_string(text).with_status_code(code));
            }
        });
        let agent = http_agent();
        assert_eq!(fetch(&agent, &url).unwrap().residents.len(), 4);
        assert!(fetch(&agent, &url).is_err());
        assert!(fetch(&agent, &url).is_err());
        assert!(fetch(&agent, &url).is_err());
        t.join().unwrap();
    }
}
