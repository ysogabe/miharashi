//! ローカル LLM の画面(`llm`)。`llm-manager` の状態を見るだけで、操作は無い(4/6 の巡回とメニューだけ)。
//! 表示する内容(`LlmView`)を毎周期作り、変わったときだけ描き直す。
use crate::llm::{
    Activity, Doing, Freshness, LlmData, LlmSnapshot, Metric, ResidentStatus, Service, SvcState,
};
use crate::screen::{RenderContext, Screen, ScreenId, World};
use chrono::{DateTime, Local};
use miharashi_render::llm::{self, Graph, Hero, Lit, LlmRow, LlmView, Tone};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct LlmScreen {
    visible: bool,
    current: Option<LlmView>,
    drawn: Option<LlmView>,
    empty: bool,
}

impl LlmScreen {
    pub fn new() -> Self {
        Self {
            empty: true,
            ..Self::default()
        }
    }
}

/// 常駐の並び順と用途の名前。知らない id はそのまま後ろに出す。
const PURPOSES: [(&str, &str); 4] = [
    ("speech", "音声"),
    ("vl", "画像"),
    ("decision", "判定"),
    ("embed", "埋め込み"),
];

fn order(id: &str) -> usize {
    PURPOSES
        .iter()
        .position(|(k, _)| *k == id)
        .unwrap_or(PURPOSES.len())
}

fn latency(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else {
        format!("{:.1} 秒", ms as f64 / 1000.0)
    }
}

/// 推論の確認(ホストの `llm-probe`)が書く理由を、画面に入る短い日本語にする。知らないものはそのまま出す。
fn problem(text: &str) -> String {
    if text.starts_with("runs without the GPU") {
        "GPU 未使用".into()
    } else if text.starts_with("no answer") {
        "応答なし".into()
    } else if text == "wrong answer" {
        "誤った答え".into()
    } else {
        text.into()
    }
}

/// 終わったあと、弱い色を残す時間。短い応答も目に入り、続けて使われても点滅しない。
const RECENT: Duration = Duration::from_secs(3);
/// 1 秒ごとの取得のあいだに終わった処理も「処理中」に見せる時間。
const JUST_NOW: Duration = Duration::from_millis(1200);

/// 「12 秒前」。1 分からは分単位。
fn ago(what: &str, age: Option<Duration>) -> String {
    match age {
        None => "まだ動きはありません".into(),
        Some(a) if a < RECENT => format!("{what} たった今"),
        Some(a) => format!("{what} {}", age_text(a)),
    }
}

fn graph(a: &Activity) -> Graph {
    let unit = match a.metric {
        Some(Metric::TokensPerSec) => "トークン/秒",
        Some(Metric::GpuPct) => "GPU %",
        Some(Metric::CpuPct) => "CPU %",
        None => "",
    };
    // 縦軸は 100 を基本に、超えたときだけ段階的に広げる(毎秒伸び縮みさせない)
    let peak = a.history.iter().flatten().fold(0.0f32, |m, v| m.max(*v));
    let mut max = 100.0f32;
    while max < peak {
        max *= 2.0;
    }
    Graph {
        bars: a
            .history
            .iter()
            .copied()
            .zip(a.active.iter().copied())
            .collect(),
        max,
        unit: unit.into(),
    }
}

/// 動いているオンデマンドのモデル。
fn hero(d: &LlmData, id: &str, a: Option<&Activity>) -> Hero {
    let service = d.on_demand.iter().find(|s| s.id == id);
    let recent = a.and_then(|a| a.last_active).is_some_and(|t| t < RECENT);
    let (state, lit, tone) = match (service.map(|s| s.state), a) {
        (Some(SvcState::Starting), _) => ("起動中", Lit::Off, Tone::Warn),
        (_, None) => ("起動済み", Lit::Off, Tone::Ok),
        (_, Some(a)) => match (a.doing, a.thinking) {
            (Doing::Reading, _) => ("入力を読んでいます", Lit::Responding, Tone::Ok),
            (Doing::Generating, Some(true)) => ("考え中", Lit::Responding, Tone::Ok),
            (Doing::Generating, Some(false)) => ("応答中", Lit::Responding, Tone::Ok),
            (Doing::Generating, None) => ("生成中", Lit::Responding, Tone::Ok),
            (Doing::Processing, _) => ("処理中", Lit::Busy, Tone::Busy),
            (Doing::Unloaded, _) => ("未ロード", Lit::Off, Tone::Dim),
            // 使用率からの推定では、応答したとまでは言えない
            _ if recent && !a.is_reported() => ("処理しました", Lit::Recent, Tone::Busy),
            _ if recent => ("応答しました", Lit::Recent, Tone::Ok),
            _ => ("待機中", Lit::Off, Tone::Idle),
        },
    };
    let note = match a {
        None => "応答しているかは分かりません".into(),
        Some(a) if a.queued > 0 => format!("待ち {} 件", a.queued),
        Some(a) if a.is_responding() || a.doing == Doing::Processing => String::new(),
        Some(a) if a.is_reported() => ago("最後の応答", a.last_active),
        Some(a) => ago("最後の動き", a.last_active),
    };
    Hero {
        name: id.into(),
        state: state.into(),
        tone,
        lit,
        speed: a
            .filter(|a| a.is_responding())
            .and_then(|a| a.tok_s)
            .map(|v| format!("{v:.0}")),
        note,
        graph: a.map(graph),
    }
}

fn row(d: &LlmData, s: &Service, a: Option<&Activity>) -> LlmRow {
    use ResidentStatus as R;
    let status = d.resident_status(s);
    let (state, tone) = match status {
        R::Running => ("稼働中", Tone::Ok),
        R::Starting => ("起動中", Tone::Warn),
        R::Stopping => ("停止処理中", Tone::Warn),
        R::Paused => ("一時停止中", Tone::Paused),
        R::Stopped => ("停止", Tone::Crit),
        R::Failed => ("異常", Tone::Crit),
        R::Slow => ("低速", Tone::Warn),
        R::ProbeFailed => ("応答失敗", Tone::Crit),
        R::Unknown => ("不明", Tone::Warn),
    };
    let model = match s.models.as_slice() {
        [] => "--".to_string(),
        [one] => one.clone(),
        [first, rest @ ..] => format!("{first} ほか {}", rest.len()),
    };
    // 推論の結果は、動いている(と思われる)常駐だけ出す。止まっているものの古い時間は出さない
    let probe = d
        .probe_result(&s.id)
        .filter(|_| matches!(status, R::Running | R::Slow | R::ProbeFailed | R::Unknown));
    let (latency, latency_tone) = match (status, probe) {
        (R::ProbeFailed, Some(p)) => (
            p.problem.as_deref().map_or("失敗".into(), problem),
            Tone::Crit,
        ),
        (_, Some(p)) => (
            p.ms.map_or("--".into(), latency),
            if status == R::Slow {
                Tone::Warn
            } else {
                Tone::Ok
            },
        ),
        _ => ("--".into(), Tone::Dim),
    };
    // 活動は、異常が無く動いているものだけに重ねる(異常を色で隠さない)
    let a = a.filter(|_| status == R::Running);
    let (state, tone, lit) = match a.map(|a| (a.doing, a.last_active)) {
        Some((Doing::Reading | Doing::Generating, _)) => ("応答中", Tone::Ok, Lit::Responding),
        Some((Doing::Processing, _)) => ("処理中", Tone::Busy, Lit::Busy),
        Some((_, Some(t))) if t < JUST_NOW => ("処理中", Tone::Busy, Lit::Busy),
        Some((_, Some(t))) if t < RECENT => ("処理しました", Tone::Busy, Lit::Recent),
        Some((Doing::Unloaded, _)) => ("未ロード", Tone::Dim, Lit::Off),
        Some(_) => ("待機中", Tone::Idle, Lit::Off),
        None => (state, tone, Lit::Off),
    };
    LlmRow {
        state: state.into(),
        tone,
        lit,
        quiet: status == R::Paused,
        note: a
            .map(|a| ago("最後の動き", a.last_active))
            .unwrap_or_default(),
        graph: a.map(graph),
        purpose: PURPOSES
            .iter()
            .find(|(k, _)| *k == s.id)
            .map_or_else(|| s.id.clone(), |(_, v)| (*v).into()),
        model,
        latency,
        latency_tone,
        device: probe
            .and_then(|p| p.device.as_deref())
            .map(str::to_uppercase)
            .unwrap_or_default(),
    }
}

fn age_text(age: Duration) -> String {
    let s = age.as_secs();
    if s < 60 {
        format!("{s} 秒前")
    } else if s < 3600 {
        format!("{} 分前", s / 60)
    } else {
        format!("{} 時間前", s / 3600)
    }
}

/// 最新値と時刻から、画面に出す内容を作る。
pub fn view_of(snap: &LlmSnapshot, now: Instant, wall: &DateTime<Local>) -> LlmView {
    let mut v = LlmView {
        date: wall.format("%Y/%m/%d").to_string(),
        time: wall.format("%H:%M").to_string(),
        ..LlmView::default()
    };
    let freshness = snap.freshness(now);
    let data = match (&snap.data, freshness) {
        (Some(d), Freshness::Fresh | Freshness::Stale(_)) => d,
        _ => {
            v.unavailable = Some(match snap.age(now) {
                Some(age) => format!("最後に取得できたのは {}", age_text(age)),
                None => "llm-manager からまだ一度も取得できていません".into(),
            });
            return v;
        }
    };
    if let Freshness::Stale(age) = freshness {
        v.stale = Some(format!("更新が止まっています({}の値)", age_text(age)));
    }
    let mut residents: Vec<&Service> = data.residents.iter().collect();
    residents.sort_by_key(|s| order(&s.id));
    // 値が古いときは、活動だけ新しくても重ねない(止まったものを動いているように見せない)
    let activity = |id: &str| {
        snap.activity_of(id, now)
            .filter(|_| freshness == Freshness::Fresh)
    };
    v.rows = residents
        .into_iter()
        .map(|s| row(data, s, activity(&s.id)))
        .collect();
    v.hero = data
        .active_on_demand()
        .map(|id| hero(data, id, activity(id)));
    if v.hero.is_some() {
        // 小さく並べる常駐にグラフは描かない。持たせると、見た目が同じでも毎秒描き直す
        v.rows.iter_mut().for_each(|r| r.graph = None);
    }
    if let Some(g) = &data.gpu {
        v.vram_used_mib = g.vram_used_mib;
        v.vram_total_mib = g.vram_total_mib;
        v.util_pct = g.util_pct;
    }
    let owner = data
        .lease_owners
        .first()
        .map(|o| match data.lease_owners.len() - 1 {
            0 => o.clone(),
            n => format!("{o} ほか {n}"),
        });
    (v.use_title, v.use_main, v.use_sub) = match (data.active_on_demand(), owner) {
        // モデルの名前と状態は、左の大きなカードに出す
        (Some(_), _) if data.any_paused() => (
            "常駐モデル".into(),
            "一時停止中".into(),
            "使い終わると自動で戻ります".into(),
        ),
        (Some(_), _) => ("常駐モデル".into(), "稼働中".into(), String::new()),
        (None, Some(o)) => ("GPU を使用中".into(), o, "専有中".into()),
        (None, None) if data.any_paused() => (
            "オンデマンド".into(),
            "なし".into(),
            "常駐の再開を待っています".into(),
        ),
        (None, None) => ("オンデマンド".into(), "なし".into(), String::new()),
    };
    v.probe_time =
        data.probe
            .as_ref()
            .and_then(|p| p.generated_at)
            .map_or("未実施".into(), |t| {
                let t = t.with_timezone(&wall.timezone());
                if t.date_naive() == wall.date_naive() {
                    t.format("%H:%M").to_string()
                } else {
                    t.format("%m/%d %H:%M").to_string()
                }
            });
    v
}

impl Screen for LlmScreen {
    fn id(&self) -> ScreenId {
        "llm"
    }

    fn title(&self) -> &'static str {
        "LOCAL LLM"
    }

    fn on_enter(&mut self, _now: Instant) {
        self.visible = true;
        self.drawn = None;
    }

    fn on_leave(&mut self, _now: Instant) {
        self.visible = false;
    }

    fn set_presentation(
        &mut self,
        _visible: bool,
        _covered: bool,
        display_on: bool,
        _now: Instant,
    ) {
        if !display_on {
            self.drawn = None;
        }
    }

    fn observe(&mut self, world: &World, now: Instant) {
        self.empty = world.llm.freshness(now) == Freshness::Unavailable;
    }

    fn tick(&mut self, world: &World, now: Instant) -> bool {
        self.observe(world, now);
        if !self.visible {
            return false;
        }
        self.current = Some(view_of(&world.llm, now, &world.wall()));
        self.drawn != self.current
    }

    fn is_empty(&self) -> bool {
        self.empty
    }

    fn render(&mut self, ctx: &mut RenderContext<'_>) {
        let view = self
            .current
            .clone()
            .unwrap_or_else(|| view_of(&ctx.world.llm, Instant::now(), &ctx.world.wall()));
        llm::llm_screen(ctx.canvas, ctx.text, &view);
        self.drawn = Some(view);
    }

    fn invalidate(&mut self) {
        self.drawn = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{parse_activity, parse_status, sample};
    use crate::screen::assert_key_labels_match_actions;
    use std::sync::Arc;

    fn snap(v: serde_json::Value, age: u64, now: Instant) -> LlmSnapshot {
        let wall = DateTime::parse_from_rfc3339("2026-01-01T12:00:00+09:00").unwrap();
        LlmSnapshot {
            data: Some(Arc::new(
                parse_status(&v.to_string(), wall.with_timezone(&chrono::Utc)).unwrap(),
            )),
            received: now.checked_sub(Duration::from_secs(age)),
            poll: Duration::from_secs(5),
            ..LlmSnapshot::default()
        }
    }

    fn with_activity(mut s: LlmSnapshot, v: serde_json::Value, now: Instant) -> LlmSnapshot {
        s.activity = Some(Arc::new(parse_activity(&v.to_string()).unwrap()));
        s.activity_at = Some(now);
        s
    }

    #[test]
    fn view_shows_residents_in_order_with_their_purposes() {
        let now = Instant::now() + Duration::from_secs(100_000);
        let v = view_of(&snap(sample::normal(), 0, now), now, &Local::now());
        let p: Vec<&str> = v.rows.iter().map(|r| r.purpose.as_str()).collect();
        assert_eq!(p, ["音声", "画像", "判定", "埋め込み"]);
        assert_eq!(v.rows[0].model, "Irodori-TTS-v4.1-Small-MF ほか 2");
        assert_eq!(
            (v.rows[0].latency.as_str(), v.rows[0].device.as_str()),
            ("640 ms", "GPU")
        );
        assert_eq!(v.use_main, "なし");
        assert!(v.stale.is_none() && v.unavailable.is_none());

        let v = view_of(&snap(sample::on_demand(), 0, now), now, &Local::now());
        let states: Vec<&str> = v.rows.iter().map(|r| r.state.as_str()).collect();
        assert_eq!(states, ["一時停止中", "一時停止中", "稼働中", "一時停止中"]);
        assert_eq!(v.rows[0].tone, Tone::Paused);
        assert_eq!(v.use_main, "一時停止中");
        let hero = v.hero.unwrap();
        assert_eq!(
            (hero.name.as_str(), hero.state.as_str(), hero.lit),
            ("strata-swift-iq2_xs", "起動済み", Lit::Off)
        );
        assert!(
            hero.graph.is_none(),
            "活動が取れなければ、応答中とも待機中とも言わない"
        );

        let v = view_of(&snap(sample::fault(), 60, now), now, &Local::now());
        assert_eq!(v.rows[0].state, "異常");
        assert_eq!(v.rows[1].state, "低速");
        assert_eq!(v.rows[3].latency, "GPU 未使用");
        assert!(v.stale.unwrap().contains("1 分前"));

        let v = view_of(&LlmSnapshot::default(), now, &Local::now());
        assert!(v.unavailable.is_some() && v.rows.is_empty());
    }

    #[test]
    fn the_model_in_use_says_what_it_is_doing() {
        let now = Instant::now() + Duration::from_secs(100_000);
        let hero = |v: serde_json::Value, age: u64| {
            let s = with_activity(snap(sample::on_demand(), age, now), v, now);
            view_of(&s, now, &Local::now()).hero.unwrap()
        };
        let h = hero(sample::on_demand_activity(true), 0);
        assert_eq!(
            (h.state.as_str(), h.lit, h.speed.as_deref()),
            ("応答中", Lit::Responding, Some("54"))
        );
        assert_eq!(h.graph.unwrap().bars.len(), 60);
        let h = hero(sample::on_demand_activity(false), 0);
        assert_eq!(
            (h.state.as_str(), h.lit, h.speed),
            ("待機中", Lit::Off, None)
        );
        assert_eq!(h.note, "最後の応答 18 秒前");
        let with = |key: &str, value: serde_json::Value| {
            let mut v = sample::on_demand_activity(true);
            v["services"][1][key] = value;
            hero(v, 0)
        };
        assert_eq!(with("phase", "thinking".into()).state, "考え中");
        assert_eq!(with("phase", "new-word".into()).state, "生成中");
        assert_eq!(with("state", "reading".into()).state, "入力を読んでいます");
        assert_eq!(with("queued", 2.into()).note, "待ち 2 件");
        assert_eq!(with("state", "unknown".into()).state, "起動済み");
        let mut v = sample::on_demand_activity(false);
        v["services"][1]["last_active_age_ms"] = 400.into();
        let h = hero(v, 0);
        assert_eq!((h.state.as_str(), h.lit), ("応答しました", Lit::Recent));
        // 使用率からの推定(Ollama など)では「応答」と言わない
        let guess = |state: &str, last: u64| {
            let mut v = sample::on_demand_activity(false);
            v["services"][1]["metric"] = "gpu_sm_pct".into();
            v["services"][1]["state"] = state.into();
            v["services"][1]["last_active_age_ms"] = last.into();
            let h = hero(v, 0);
            (h.state, h.note)
        };
        assert_eq!(guess("processing", 0), ("処理中".into(), String::new()));
        let done = ("処理しました".into(), "最後の動き たった今".into());
        assert_eq!(guess("idle", 400), done);
        let idle = ("待機中".into(), "最後の動き 9 秒前".into());
        assert_eq!(guess("idle", 9000), idle);
        assert_eq!(
            hero(sample::on_demand_activity(true), 60).lit,
            Lit::Off,
            "本体の状態が古い"
        );
        let mut s = with_activity(
            snap(sample::on_demand(), 0, now),
            sample::on_demand_activity(true),
            now,
        );
        s.activity_at = now.checked_sub(Duration::from_secs(5));
        assert_eq!(
            view_of(&s, now, &Local::now()).hero.unwrap().state,
            "起動済み",
            "活動が古い"
        );
    }

    #[test]
    fn residents_show_processing_but_never_hide_a_fault() {
        let now = Instant::now() + Duration::from_secs(100_000);
        let s = with_activity(
            snap(sample::normal(), 0, now),
            sample::normal_activity(),
            now,
        );
        let v = view_of(&s, now, &Local::now());
        assert!(v.hero.is_none());
        let got: Vec<_> = v
            .rows
            .iter()
            .map(|r| (r.state.as_str(), r.lit, r.note.as_str()))
            .collect();
        assert_eq!(got[0], ("待機中", Lit::Off, "最後の動き 12 秒前"));
        assert_eq!(got[1], ("処理中", Lit::Busy, "最後の動き たった今"));
        assert_eq!(got[3], ("待機中", Lit::Off, "まだ動きはありません"));
        assert_eq!(
            v.rows[2].graph.as_ref().unwrap().max,
            800.0,
            "CPU は 1 コアで 100"
        );

        // 落ちた音声(0)、遅い画像(1)、推論に失敗した埋め込み(3)は、動いていても異常のまま
        let s = with_activity(
            snap(sample::fault(), 0, now),
            sample::normal_activity(),
            now,
        );
        let v = view_of(&s, now, &Local::now());
        assert_eq!(v.rows[1].state, "低速");
        assert!(
            [0, 1, 3]
                .iter()
                .all(|&i| v.rows[i].lit == Lit::Off && v.rows[i].graph.is_none())
        );
    }

    #[test]
    fn redraws_only_when_the_view_changes_and_has_no_keys() {
        let now = Instant::now() + Duration::from_secs(100_000);
        let mut s = LlmScreen::new();
        let mut w = World::default();
        s.observe(&w, now);
        assert!(s.is_empty());
        assert!(!s.tick(&w, now), "表示していない間は描き直さない");
        w.wall = Some(Local::now());
        w.llm = snap(sample::normal(), 0, now);
        s.on_enter(now);
        assert!(s.tick(&w, now));
        assert!(!s.is_empty());
        s.drawn = s.current.clone();
        assert!(!s.tick(&w, now));
        assert!(s.tick(&w, now + Duration::from_secs(60)), "古くなった");
        // 小さく並べた常駐の、描かない履歴だけが変わっても描き直さない
        let mut v = sample::on_demand_activity(false);
        w.llm = with_activity(snap(sample::on_demand(), 0, now), v.clone(), now);
        assert!(s.tick(&w, now));
        s.drawn = s.current.clone();
        v["services"][0]["history"][30] = 3.into();
        w.llm = with_activity(snap(sample::on_demand(), 0, now), v, now);
        assert!(!s.tick(&w, now));
        assert_key_labels_match_actions(&mut s, now);
    }
}
