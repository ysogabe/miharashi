//! ローカル LLM の画面(`llm`)。`llm-manager` の状態を見るだけで、操作は無い(4/6 の巡回とメニューだけ)。
//! 表示する内容(`LlmView`)を毎周期作り、変わったときだけ描き直す。
use crate::llm::{Freshness, LlmData, LlmSnapshot, ResidentStatus, Service};
use crate::screen::{RenderContext, Screen, ScreenId, World};
use chrono::{DateTime, Local};
use miharashi_render::llm::{self, LlmRow, LlmView, Tone};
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

fn row(d: &LlmData, s: &Service) -> LlmRow {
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
    LlmRow {
        state: state.into(),
        tone,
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
    v.rows = residents.into_iter().map(|s| row(data, s)).collect();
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
        (Some(id), _) => (
            "オンデマンド".into(),
            id.to_string(),
            if data.any_paused() {
                "常駐は一時停止中".into()
            } else {
                "実行中".into()
            },
        ),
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
    use crate::llm::{parse_status, sample};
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
        }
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
        assert_eq!(v.use_main, "strata-swift-iq2_xs");

        let v = view_of(&snap(sample::fault(), 60, now), now, &Local::now());
        assert_eq!(v.rows[0].state, "異常");
        assert_eq!(v.rows[1].state, "低速");
        assert_eq!(v.rows[3].latency, "GPU 未使用");
        assert!(v.stale.unwrap().contains("1 分前"));

        let v = view_of(&LlmSnapshot::default(), now, &Local::now());
        assert!(v.unavailable.is_some() && v.rows.is_empty());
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
        assert_key_labels_match_actions(&mut s, now);
    }
}
