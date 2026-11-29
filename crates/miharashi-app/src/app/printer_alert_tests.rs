//! 3D プリンタのアラート(Issue #105 T5。docs/printer/design.md「エラーとアラート」、PRD の AC8)。
//! `ScreenManager` 越しに、PRD の AC8 の各場面を確かめる。描画は CPU の `render` と GPU の `top`
//! (`render_composite` の最上段の重ね絵)の両方で、見えるアラートが同じこと。
//!
//! 時刻は周期ごとに進める(`H::advance` は 10 秒刻みで、worker が `info` を受け続けている状態を作る)。
//! 抑えの規則は互いに隠し合うので、規則ごとに、ほかの規則が当たらない時刻にしてある。
use super::manager::ScreenManager;
use super::printer_alerts::OccState;
use super::text_engine;
use crate::data::{DummyData, dummy_snapshot};
use crate::printer::report::{
    ApplyCtx, ErrorContext, ErrorSource, Outcome, PrinterError, PrinterState, Redactor, ReportKind,
    apply_report,
};
use crate::printer::view::{Clock, FILAMENT_RUNOUT_GUIDE, alert_view, view_of};
use crate::printer::{Link, LinkError, PrinterProvider, PrinterSnapshot, Shared};
use crate::scene_check::{BASE_COLOR, Base, CheckScreen, Probe};
use crate::screen::{App, Composite, GlScene, KeyPress, RenderContext, Screen, ScreenId, Top};
use miharashi_render::alert::{self, AlertView};
use miharashi_render::canvas::rgba;
use miharashi_render::printer::{CenterView, Phase, PrinterAlertKind};
use miharashi_render::{Canvas, TextEngine};
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant, SystemTime};

const SIZE: (u32, u32) = (480, 270);
const STALE_SECS: u64 = 60;

const INFO: ErrorSource = ErrorSource::Report(ReportKind::Info);
const TEMP: ErrorSource = ErrorSource::Report(ReportKind::Tempature);
const BOX: ErrorSource = ErrorSource::Report(ReportKind::MultiColorBox);
const PRINT: ErrorSource = ErrorSource::Report(ReportKind::Print);
const ACE: ErrorSource = ErrorSource::AceFeed;
const JOB: ErrorSource = ErrorSource::JobFailed;

/// `CheckScreen`(GPU の `Composite::Gl` を返す画面)を包み、画面へ届いた `covered` を記録する。
struct Spy {
    inner: CheckScreen,
    covered: Rc<RefCell<Vec<bool>>>,
}

impl Screen for Spy {
    fn id(&self) -> ScreenId {
        self.inner.id()
    }
    fn title(&self) -> &'static str {
        self.inner.title()
    }
    fn set_presentation(&mut self, visible: bool, covered: bool, display_on: bool, now: Instant) {
        self.covered.borrow_mut().push(covered);
        self.inner
            .set_presentation(visible, covered, display_on, now);
    }
    fn render(&mut self, ctx: &mut RenderContext<'_>) {
        self.inner.render(ctx)
    }
    fn render_composite(&mut self, ctx: &mut RenderContext<'_>) -> Composite<'_> {
        self.inner.render_composite(ctx)
    }
    fn invalidate(&mut self) {
        self.inner.invalidate()
    }
    fn gl_scene(&mut self) -> Option<&mut dyn GlScene> {
        self.inner.gl_scene()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// 最後の `info` が周期ごとに新しくなる(worker が受け続けている)
    Live,
    /// 受信が止まっている(`Online` のまま、最後の `info` が古くなる)
    Stale,
    /// 切断
    Offline,
}

/// 最上段の重ね絵(GPU)。`Keep` は前回のまま。
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum TopKind {
    Off,
    Keep,
    Upload,
}

struct H {
    mgr: ScreenManager,
    shared: Shared,
    tx: Sender<AlertView>,
    t0: Instant,
    secs: u64,
    generation: u64,
    last_info: u64,
    mode: Mode,
    /// スナップショットの切断の通し番号(`PrinterSnapshot::disconnects`)。worker が切断を公開するたびに進む
    disconnects: u64,
    state: PrinterState,
    unconfirmed: BTreeSet<u64>,
    covered: Rc<RefCell<Vec<bool>>>,
    last_top: Option<Vec<u8>>,
    text: TextEngine,
}

impl H {
    fn new(alert_len_secs: u64) -> Self {
        Self::build(alert_len_secs, None)
    }

    /// 焼き付き対策(`cover` 画面を `every` ごとに演出)つき。
    fn with_refresh(alert_len_secs: u64, every: Duration) -> Self {
        Self::build(alert_len_secs, Some(every))
    }

    fn build(alert_len_secs: u64, refresh: Option<Duration>) -> Self {
        let covered: Rc<RefCell<Vec<bool>>> = Default::default();
        let (tx, rx) = std::sync::mpsc::channel();
        let shared = Shared::new();
        let mgr = ScreenManager::new(
            vec![Box::new(Spy {
                inner: CheckScreen::new("cover", false, Base::Canvas, Rc::new(Probe::default())),
                covered: covered.clone(),
            })],
            "cover",
            Box::new(DummyData::new()),
            dummy_snapshot(0.0),
            text_engine(""),
            Duration::from_secs(alert_len_secs),
        )
        .with_gl_available(true)
        .with_alerts(Some(rx))
        .with_early_provider(Box::new(PrinterProvider::new(shared.clone())))
        .with_printer_alerts(STALE_SECS);
        let mgr = match refresh {
            Some(every) => mgr.with_refresh(every, vec!["cover".to_string()]),
            None => mgr,
        };
        let mut h = Self {
            mgr,
            shared,
            tx,
            t0: Instant::now(),
            secs: 0,
            generation: 0,
            last_info: 0,
            mode: Mode::Live,
            disconnects: 0,
            state: PrinterState::default(),
            unconfirmed: BTreeSet::new(),
            covered,
            last_top: None,
            text: text_engine(""),
        };
        h.tick_at(0);
        h
    }

    fn now(&self) -> Instant {
        self.t0 + Duration::from_secs(self.secs)
    }

    /// `secs` 秒の時点で、プリンタの状態を公開して 1 周期回す。
    fn tick_at(&mut self, secs: u64) -> bool {
        self.secs = secs;
        if self.mode == Mode::Live {
            self.last_info = secs;
        }
        self.generation += 1;
        let link = if self.mode == Mode::Offline {
            Link::Offline {
                since: self.t0,
                reason: LinkError::Timeout,
            }
        } else {
            Link::Online
        };
        self.shared.publish(Arc::new(PrinterSnapshot {
            generation: self.generation,
            link,
            disconnects: self.disconnects,
            subscribed: true,
            last_info_at: Some(self.t0 + Duration::from_secs(self.last_info)),
            state: self.state.clone(),
            unconfirmed: self.unconfirmed.clone(),
            ..PrinterSnapshot::initial()
        }));
        let now = self.now();
        self.mgr.tick(now)
    }

    /// 10 秒刻みで `secs` 秒進める(毎回公開して周期を回す)。
    fn advance(&mut self, secs: u64) {
        let end = self.secs + secs;
        while self.secs < end {
            self.tick_at((self.secs + 10).min(end));
        }
    }

    fn open(&mut self, occurrence: u64, source: ErrorSource, code: i64, msg: &str) {
        self.state.errors.push(PrinterError {
            source,
            code,
            msg: msg.to_string(),
            occurrence,
            opened_at: SystemTime::UNIX_EPOCH + Duration::from_secs(12 * 3600),
            at_open: ErrorContext {
                filename: Some("example-part.gcode.3mf".to_string()),
                progress: Some(42),
                layer: Some(123),
                total_layers: Some(456),
                nozzle: Some(215),
                bed: Some(60),
            },
        });
    }

    fn close(&mut self, occurrence: u64) {
        self.state.errors.retain(|e| e.occurrence != occurrence);
    }

    fn error(&self, occurrence: u64) -> PrinterError {
        self.state
            .errors
            .iter()
            .find(|e| e.occurrence == occurrence)
            .cloned()
            .expect("開いている発生")
    }

    /// 見えるはずの全画面のプリンタのアラート(テストが独立に作る)。
    fn printer_view(&self, occurrence: u64) -> AlertView {
        AlertView::Printer(alert_view(&self.error(occurrence), true))
    }

    fn quake(&self) -> AlertView {
        AlertView::Quake(crate::quake::demo_view())
    }

    fn visible(&self) -> Option<AlertView> {
        self.mgr.visible_alert().cloned()
    }

    fn state_of(&self, occurrence: u64) -> Option<OccState> {
        self.mgr
            .printer_alerts()
            .and_then(|p| p.state_of(occurrence))
    }

    fn showing(&self) -> Option<u64> {
        self.mgr.printer_alerts().and_then(|p| p.showing())
    }

    fn shown_len(&self) -> usize {
        self.mgr.printer_alerts().map_or(0, |p| p.shown_len())
    }

    fn is_covered(&self) -> bool {
        *self.covered.borrow().last().expect("周期を回した")
    }

    fn send_quake(&self) {
        self.tx.send(self.quake()).unwrap();
    }

    fn key(&mut self) -> bool {
        self.mgr.on_key(KeyPress::Select)
    }

    /// CPU の完成画面(`render`)。
    fn cpu(&mut self) -> Vec<u8> {
        let mut c = Canvas::new(SIZE.0, SIZE.1);
        self.mgr.render(&mut c);
        c.pixmap.data().to_vec()
    }

    /// 期待する CPU の画面: 画面の下地の上に、そのアラート(無ければ下地だけ)。
    fn expect_cpu(&mut self, alert: Option<&AlertView>) -> Vec<u8> {
        let mut c = Canvas::new(SIZE.0, SIZE.1);
        c.clear(rgba(BASE_COLOR[0], BASE_COLOR[1], BASE_COLOR[2], 255));
        if let Some(a) = alert {
            alert::overlay(&mut c, &mut self.text, a);
        }
        c.pixmap.data().to_vec()
    }

    /// GPU の最上段の重ね絵(`Keep` は前回の絵のまま)。戻り値は種類と、いま重なっている絵。
    fn gpu(&mut self) -> (TopKind, Option<Vec<u8>>) {
        let mut c = Canvas::new(SIZE.0, SIZE.1);
        let (kind, up) = match self.mgr.render_composite(&mut c) {
            Composite::Gl(g) => match g.top {
                Top::Off => (TopKind::Off, None),
                Top::Keep => (TopKind::Keep, None),
                Top::Upload(p) => (TopKind::Upload, Some(p.data().to_vec())),
            },
            _ => panic!("Gl を返す画面"),
        };
        match kind {
            TopKind::Off => self.last_top = None,
            TopKind::Upload => self.last_top = up,
            TopKind::Keep => {}
        }
        (kind, self.last_top.clone())
    }

    /// CPU の画面の縁を除いた内側が、「下地 + そのアラート」と同じ(焼き付き対策の下地は数 px ずれるので縁は見ない)。
    fn assert_cpu_inner(&mut self, want: &AlertView, msg: &str) {
        let cpu = self.cpu();
        let want_cpu = self.expect_cpu(Some(want));
        let margin = 40usize;
        let (w, hh) = (SIZE.0 as usize, SIZE.1 as usize);
        for y in margin..hh - margin {
            let row = |d: &[u8]| d[(y * w + margin) * 4..(y * w + w - margin) * 4].to_vec();
            assert!(row(&cpu) == row(&want_cpu), "{msg} y={y}");
        }
    }

    /// 期待する GPU の重ね絵: 透明の層に、そのアラートだけ。
    fn expect_top(&mut self, alert: &AlertView) -> Vec<u8> {
        let mut c = Canvas::new(SIZE.0, SIZE.1);
        c.clear(rgba(0, 0, 0, 0));
        alert::overlay(&mut c, &mut self.text, alert);
        c.pixmap.data().to_vec()
    }

    /// CPU と GPU の両方で、見えるアラートが `want`(無ければ何も重ならない)と同じ。
    /// `changed` なら、GPU の重ね絵は作り直されている(`Upload`)。
    fn assert_frames(&mut self, want: Option<&AlertView>, changed: bool) {
        assert_eq!(self.visible().as_ref(), want, "visible_alert");
        let cpu = self.cpu();
        let want_cpu = self.expect_cpu(want);
        assert!(cpu == want_cpu, "CPU の画面が期待と違う");
        let (kind, top) = self.gpu();
        match want {
            Some(a) => {
                if changed {
                    assert_eq!(kind, TopKind::Upload, "替わったら重ね絵を作り直す");
                }
                let want_top = self.expect_top(a);
                assert!(
                    top.as_deref() == Some(&want_top[..]),
                    "GPU の重ね絵が期待と違う"
                );
            }
            None => assert_eq!(kind, TopKind::Off, "アラートが無ければ重ね絵は出ない"),
        }
    }
}

// ---- AC8: 出る・優先 ----

/// プリンタのアラートはほかの画面の上に出る。アラートが出た周期のうちに、画面へ `covered = true` が届く。
/// CPU と GPU で同じ。プリンタのアラートだけでは `wants_screen()` は true にならない。
#[test]
fn a_printer_alert_appears_over_the_screen_in_the_same_tick_on_cpu_and_gpu() {
    let mut h = H::new(30 * 60);
    h.assert_frames(None, false);
    assert!(!h.is_covered());
    h.open(1, TEMP, 12011, "ノズルの温度が上がりません");
    h.tick_at(10);
    let want = h.printer_view(1);
    assert!(
        h.is_covered(),
        "出た周期のうちに画面へ covered = true が届く"
    );
    h.assert_frames(Some(&want), true);
    assert!(
        !App::wants_screen(&h.mgr),
        "プリンタのアラートだけでは画面を点けない"
    );
    assert!(!h.mgr.alert_active());
    // 重ね絵は、描き直さない間は Keep
    let (kind, _) = h.gpu();
    assert_eq!(kind, TopKind::Keep);
    // 操作パネルのキーは「閉じる」
    let keys = App::panel_view(&h.mgr).expect("view").keys;
    for k in [
        keys.prev,
        keys.next,
        keys.select,
        keys.up,
        keys.down,
        keys.menu,
    ] {
        assert_eq!(k, Some("閉じる"));
    }
}

/// 地震・災害のアラート中はプリンタのアラートで上書きしない(`Pending` のまま)。地震が閉じたあと、
/// まだ出していないエラーが続いていれば出る。
#[test]
fn a_quake_is_never_overwritten_by_a_printer_alert() {
    let mut h = H::new(30 * 60);
    h.send_quake();
    h.tick_at(10);
    let quake = h.quake();
    h.assert_frames(Some(&quake), true);
    h.open(1, TEMP, 12011, "エラー");
    h.tick_at(20);
    assert_eq!(h.visible().as_ref(), Some(&quake));
    assert_eq!(h.state_of(1), Some(OccState::Pending), "出さずに待つ");
    h.assert_frames(Some(&quake), false);
    assert!(App::wants_screen(&h.mgr), "地震は消灯中でも画面を点ける");
    // 地震をキーで閉じる → プリンタのアラートが見える
    assert!(h.key());
    h.tick_at(30);
    let want = h.printer_view(1);
    h.assert_frames(Some(&want), true);
    assert_eq!(
        h.state_of(1),
        Some(OccState::Showing {
            since: h.t0 + Duration::from_secs(30)
        })
    );
    assert!(!App::wants_screen(&h.mgr));
}

/// プリンタのアラート中に地震 → 地震。地震が閉じたら、期限内でエラーが続くときだけプリンタに戻る。
#[test]
fn a_quake_takes_over_a_showing_printer_alert_and_hands_it_back_within_the_deadline() {
    // 期限内: キーで地震を閉じるとプリンタに戻る(キーは見えている地震だけを閉じる)
    let mut h = H::new(30 * 60);
    h.open(1, TEMP, 12011, "エラー");
    h.tick_at(10);
    let printer = h.printer_view(1);
    h.assert_frames(Some(&printer), true);
    h.send_quake();
    h.tick_at(20);
    let quake = h.quake();
    h.assert_frames(Some(&quake), true);
    assert_eq!(h.showing(), Some(1), "地震が来てもプリンタの枠は消さない");
    assert!(h.key(), "最初のキーは見えている地震を閉じる");
    assert_eq!(
        h.state_of(1),
        Some(OccState::Showing {
            since: h.t0 + Duration::from_secs(10)
        })
    );
    h.tick_at(30);
    h.assert_frames(Some(&printer), true);
    assert!(h.key());
    h.tick_at(40);
    h.assert_frames(None, true);

    // 期限切れ: 地震が長く続いて、閉じるころにはプリンタの期限が過ぎている
    let mut h = H::new(120);
    h.open(1, TEMP, 12011, "エラー");
    h.tick_at(10);
    h.send_quake();
    h.tick_at(20);
    let quake = h.quake();
    assert_eq!(h.visible().as_ref(), Some(&quake));
    h.advance(100);
    // プリンタは 10 秒 + 120 秒で期限(130)。地震は 20 秒 + 120 秒で期限(140)
    assert_eq!(h.secs, 120);
    assert_eq!(h.visible().as_ref(), Some(&quake));
    h.advance(30);
    assert_eq!(h.secs, 150);
    assert_eq!(
        h.visible(),
        None,
        "地震が閉じたとき、プリンタの期限は過ぎている"
    );
    assert_eq!(h.state_of(1), Some(OccState::Dismissed));
    h.assert_frames(None, false);
}

// ---- AC8: 消灯 ----

/// 消灯中は出さず、点灯で出す。消灯中に解消したものは出さない。
#[test]
fn nothing_starts_while_the_display_is_off_and_it_appears_when_it_turns_on() {
    let mut h = H::new(30 * 60);
    let now = h.now();
    h.mgr.set_display_on(false, now);
    h.open(1, TEMP, 12011, "エラー");
    h.advance(60);
    assert_eq!(h.visible(), None);
    assert_eq!(h.state_of(1), Some(OccState::Pending));
    assert!(
        !App::wants_screen(&h.mgr),
        "プリンタのアラートでモニターは点けない"
    );
    let now = h.now();
    h.mgr.set_display_on(true, now);
    h.tick_at(h.secs + 10);
    let want = h.printer_view(1);
    h.assert_frames(Some(&want), true);

    // 消灯中に解消したものは出さない(捨てる)
    let mut h = H::new(30 * 60);
    let now = h.now();
    h.mgr.set_display_on(false, now);
    h.open(1, TEMP, 12011, "エラー");
    h.advance(30);
    h.close(1);
    h.advance(30);
    assert_eq!(h.state_of(1), None, "閉じた発生は捨てる");
    let now = h.now();
    h.mgr.set_display_on(true, now);
    h.advance(60);
    assert_eq!(h.visible(), None);
    assert_eq!(h.shown_len(), 0, "1 回も出していない");
}

// ---- AC8: 繰り返さない ----

/// 同じエラーが続く間は 1 回だけ。閉じてから 5 分以上たっても、同じ発生は出ない。
#[test]
fn the_same_occurrence_is_shown_once_even_hours_after_it_was_closed() {
    let mut h = H::new(30 * 60);
    h.open(1, TEMP, 12011, "エラー");
    h.tick_at(10);
    assert!(h.visible().is_some());
    assert!(h.key());
    h.tick_at(20);
    assert_eq!(h.visible(), None);
    assert_eq!(h.state_of(1), Some(OccState::Dismissed));
    // 続いている間、10 分・1 時間・2 時間たっても出ない
    for i in 0..720 {
        h.advance(10);
        assert_eq!(h.visible(), None, "{} 秒", h.secs);
        if i == 180 {
            assert_eq!(
                h.shown_len(),
                1,
                "出したのは 1 回(30 分後。1 時間たつと回数の記録も消える)"
            );
        }
    }
    assert_eq!(h.state_of(1), Some(OccState::Dismissed));
}

/// 同じ(元・コード)が、前の発生の終わりから 5 分以内に起き直したら出さず、その発生は抑える期間が明けても出ない。
/// ほかの規則(同じ元は 5 分に 1 回・全体)が当たらないよう、最初の発生は 10 分続けてから終える。
#[test]
fn a_restart_within_five_minutes_of_the_previous_end_is_suppressed_for_good() {
    let mut h = H::new(30 * 60);
    h.open(1, TEMP, 12011, "エラー");
    h.tick_at(10);
    assert!(h.visible().is_some());
    assert!(h.key());
    // 出したのは 10 秒、終わるのは 600 秒(出してから 5 分以上あとで終わる)
    h.advance(590);
    h.close(1);
    h.tick_at(610);
    assert_eq!(h.state_of(1), None);
    assert_eq!(h.mgr.printer_alerts().map(|p| p.ends_len()), Some(1));
    // 終わりから 2 分後に同じ元・コードが起き直す
    h.advance(110);
    h.open(2, TEMP, 12011, "エラー");
    h.tick_at(h.secs + 10);
    assert_eq!(h.visible(), None);
    assert_eq!(h.state_of(2), Some(OccState::Suppressed));
    // 抑える期間(終わりから 5 分)が明けても、その発生は出ない
    h.advance(900);
    assert_eq!(h.visible(), None);
    assert_eq!(h.state_of(2), Some(OccState::Suppressed));
    assert_eq!(h.shown_len(), 1, "抑えた発生は出した回数に数えない");

    // 境目: 終わりから 4 分半なら抑える、5 分半なら出る
    let mut h = H::new(30 * 60);
    h.open(1, TEMP, 12011, "エラー");
    h.tick_at(10);
    assert!(h.key());
    h.advance(590);
    h.close(1);
    h.tick_at(600);
    h.advance(270);
    h.open(2, TEMP, 12011, "エラー");
    h.tick_at(h.secs + 10);
    assert_eq!(
        h.state_of(2),
        Some(OccState::Suppressed),
        "終わりから 4 分半"
    );
    h.close(2);
    h.tick_at(h.secs + 10);
    // 発生 2 の終わりから 5 分半たってから起き直す(出した時刻からも 5 分以上たっている)
    h.advance(330);
    h.open(3, TEMP, 12011, "エラー");
    h.tick_at(h.secs + 10);
    assert_eq!(
        h.state_of(3),
        Some(OccState::Showing { since: h.now() }),
        "終わりから 5 分半"
    );
    let want = h.printer_view(3);
    h.assert_frames(Some(&want), true);
}

/// 同じ元は 5 分に 1 回(コードが変わり続ける場合の歯止め)。コードを変えて、前の発生の終わりの規則を避ける。
#[test]
fn the_same_source_is_shown_at_most_once_per_five_minutes() {
    let mut h = H::new(30 * 60);
    h.open(1, PRINT, 100, "エラー");
    h.tick_at(10);
    assert!(h.visible().is_some());
    assert!(h.key());
    h.advance(50);
    h.close(1);
    // 同じ元でコードが違う(元・コードの規則は当たらない)発生が、出してから 2 分後に開く
    h.advance(60);
    h.open(2, PRINT, 2_001, "別のエラー");
    h.tick_at(h.secs + 10);
    assert_eq!(h.visible(), None);
    assert_eq!(
        h.state_of(2),
        Some(OccState::Suppressed),
        "同じ元は 5 分に 1 回"
    );
    // 別の元なら出る(同じ周期でも)
    h.open(3, INFO, 7, "別の元");
    h.tick_at(h.secs + 10);
    assert_eq!(h.showing(), Some(3));
    assert!(h.key());
    h.close(2);
    h.close(3);
    // 最初に出してから 5 分以上たてば、同じ元の別のコードも出る
    h.advance(300);
    h.open(4, PRINT, 3_001, "さらに別のエラー");
    h.tick_at(h.secs + 10);
    assert_eq!(h.showing(), Some(4));
}

/// 全体で 1 時間に 6 回まで。元は 6 種類しかないので、7 回目は最初の元をコードを変えて使う。
#[test]
fn at_most_six_full_screen_alerts_per_hour_overall() {
    let mut h = H::new(30 * 60);
    let sources = [INFO, TEMP, BOX, PRINT, ACE, JOB];
    for (i, source) in sources.iter().enumerate() {
        h.open(i as u64 + 1, *source, 10 + i as i64, "エラー");
        h.tick_at(h.secs + 10);
        assert_eq!(h.showing(), Some(i as u64 + 1), "{} 回目", i + 1);
        assert!(h.key());
        h.advance(50);
    }
    assert_eq!(h.shown_len(), 6);
    // 7 回目: 最初の元(INFO)を、出してから 5 分以上あとに、別のコードで
    h.advance(300);
    h.open(7, INFO, 99, "7 回目");
    h.tick_at(h.secs + 10);
    assert_eq!(h.visible(), None);
    assert_eq!(
        h.state_of(7),
        Some(OccState::Suppressed),
        "1 時間に 6 回まで"
    );
    assert_eq!(h.shown_len(), 6);
    // 最初の回から 1 時間たてば、数え直される
    h.close(7);
    h.advance(3600);
    h.open(8, INFO, 98, "1 時間後");
    h.tick_at(h.secs + 10);
    assert_eq!(h.showing(), Some(8));
    assert!(h.shown_len() <= 6);
}

/// 終わりの記録は最大 32 件で、5 分で捨てる。
#[test]
fn the_end_records_are_capped_at_32_and_dropped_after_five_minutes() {
    let mut h = H::new(30 * 60);
    for i in 0..40u64 {
        h.open(i + 1, INFO, 1000 + i as i64, "エラー");
        h.tick_at(h.secs + 1);
        h.close(i + 1);
        h.tick_at(h.secs + 1);
    }
    assert_eq!(h.mgr.printer_alerts().map(|p| p.ends_len()), Some(32));
    h.advance(301);
    assert_eq!(h.mgr.printer_alerts().map(|p| p.ends_len()), Some(0));
}

// ---- AC8: 閉じる ----

/// 期限・キー・操作パネルからの画面の選択で閉じる。閉じた発生は、続いていても出し直さない。
#[test]
fn it_closes_by_deadline_key_and_the_panel_screen_selection() {
    // 期限(`alerts.show_minutes`)は、表示を始めてから(10 秒に始まって 120 秒)
    let mut h = H::new(120);
    h.open(1, TEMP, 12011, "エラー");
    h.tick_at(10);
    assert!(h.visible().is_some());
    h.advance(110);
    assert_eq!(h.secs, 120);
    assert!(h.visible().is_some(), "期限の前");
    h.advance(10);
    assert_eq!(h.visible(), None, "期限で閉じる");
    assert_eq!(h.state_of(1), Some(OccState::Dismissed));
    assert!(!h.is_covered());
    h.advance(900);
    assert_eq!(h.visible(), None, "続いていても出し直さない");

    // キー
    let mut h = H::new(30 * 60);
    h.open(1, TEMP, 12011, "エラー");
    h.tick_at(10);
    assert!(h.key());
    assert_eq!(h.visible(), None);
    assert_eq!(h.state_of(1), Some(OccState::Dismissed));
    h.advance(60);
    assert_eq!(h.visible(), None);

    // 操作パネルからの画面の選択(地震・災害に隠れていても、プリンタの枠も閉じる)
    let mut h = H::new(30 * 60);
    h.open(1, TEMP, 12011, "エラー");
    h.tick_at(10);
    assert!(h.visible().is_some());
    assert!(h.mgr.show_screen("cover"));
    assert_eq!(h.visible(), None);
    assert_eq!(h.state_of(1), Some(OccState::Dismissed));
    h.advance(60);
    assert_eq!(h.visible(), None);
    let mut h = H::new(30 * 60);
    h.open(1, TEMP, 12011, "エラー");
    h.tick_at(10);
    h.send_quake();
    h.tick_at(20);
    assert!(h.mgr.show_screen("cover"));
    assert_eq!(h.visible(), None, "地震も、隠れていたプリンタの枠も閉じる");
    h.advance(30);
    assert_eq!(h.visible(), None);
}

/// 見えるアラートが替わった周期は、描き直しを求め、GPU の重ね絵を作り直す(時計の周期の更新に頼らない)。
#[test]
fn a_change_of_the_visible_alert_alone_asks_for_a_redraw_and_a_new_overlay() {
    let mut h = H::new(30 * 60);
    let (kind, _) = h.gpu();
    assert_eq!(kind, TopKind::Off);
    // 同じ時刻の周期(時計の更新は起きない)
    assert!(!h.tick_at(0), "何も変わらなければ描き直さない");
    h.open(1, TEMP, 12011, "エラー");
    assert!(h.tick_at(0), "見えるアラートが替わった");
    let (kind, _) = h.gpu();
    assert_eq!(kind, TopKind::Upload);
    assert!(!h.tick_at(0));
    h.close(1);
    assert!(h.tick_at(0), "消えた");
    let (kind, _) = h.gpu();
    assert_eq!(kind, TopKind::Off);
}

/// 表示中のエラーが解消したら消える。まだ出していない別のエラーが続けば、そちらが出る。複数のエラーが同時に
/// 開いたときは新しいほうを出す。
#[test]
fn a_resolved_alert_goes_away_and_the_newest_pending_one_takes_its_place() {
    let mut h = H::new(30 * 60);
    // 同時に 2 つ開く: 新しい(発生番号が大きい)ほうを先に出す
    h.open(1, INFO, 5, "古いエラー");
    h.open(2, PRINT, 6, "新しいエラー");
    h.tick_at(10);
    assert_eq!(h.showing(), Some(2));
    let want = h.printer_view(2);
    h.assert_frames(Some(&want), true);
    assert_eq!(h.state_of(1), Some(OccState::Pending));
    // 表示中のエラーが解消 → 消えて、残りの Pending が出る
    h.close(2);
    h.tick_at(20);
    assert_eq!(h.showing(), Some(1));
    let want = h.printer_view(1);
    h.assert_frames(Some(&want), true);
    // それも解消したら消える
    h.close(1);
    h.tick_at(30);
    h.assert_frames(None, true);
    assert!(!h.is_covered());

    // 表示中に別のエラーが開いても、表示中のものは替えない。解消したら次が出る
    let mut h = H::new(30 * 60);
    h.open(1, INFO, 5, "最初");
    h.tick_at(10);
    assert_eq!(h.showing(), Some(1));
    h.open(2, TEMP, 6, "あとから");
    h.tick_at(20);
    assert_eq!(h.showing(), Some(1));
    assert_eq!(h.state_of(2), Some(OccState::Pending));
    h.close(1);
    h.tick_at(30);
    assert_eq!(
        h.showing(),
        Some(2),
        "先に開いた別のエラーが解消したあとでも、出していないものは出る"
    );
}

// ---- AC8: 切断 ----

/// 切断したら全画面のアラートは消え、つながり直して確かめられたら続きとして扱う(同じ発生番号のまま。一度全画面に
/// 描いたものは出し直さず、期限も延ばさない。回数も 2 度数えない)。閉じたもの・抑えたものも出ない。
#[test]
fn a_disconnect_clears_the_alert_and_the_same_occurrence_continues_without_reshowing() {
    let mut h = H::new(30 * 60);
    h.open(1, TEMP, 12011, "エラー");
    h.open(2, INFO, 7, "閉じるほう");
    h.tick_at(10);
    assert_eq!(h.showing(), Some(2));
    assert!(h.key());
    h.tick_at(20);
    assert_eq!(h.showing(), Some(1));
    let want = h.printer_view(1);
    h.assert_frames(Some(&want), true);
    assert_eq!(h.shown_len(), 2);
    // 切断
    h.mode = Mode::Offline;
    h.tick_at(30);
    assert_eq!(h.visible(), None, "切断したら全画面のアラートは消える");
    assert_eq!(
        h.state_of(1),
        Some(OccState::Dismissed),
        "一度描いたものは同じ番号のまま持ち、全画面には戻さない"
    );
    assert_eq!(h.state_of(2), Some(OccState::Dismissed));
    assert!(!h.is_covered());
    h.assert_frames(None, true);
    h.advance(600);
    assert_eq!(
        h.visible(),
        None,
        "切れている間は確かめられないので出さない"
    );
    // つなぎ直したが、まだ確かめられていない(未確認)
    h.mode = Mode::Live;
    h.unconfirmed = [1, 2].into_iter().collect();
    h.tick_at(h.secs + 10);
    assert_eq!(h.visible(), None);
    // 確かめられた → 同じ発生番号の続き。全画面は出し直さない(画面の中のカードだけ)
    h.unconfirmed.clear();
    h.tick_at(h.secs + 10);
    assert_eq!(h.visible(), None, "つなぎ直して確かめられても出し直さない");
    assert!(!h.is_covered());
    h.assert_frames(None, false);
    assert_eq!(h.state_of(1), Some(OccState::Dismissed));
    assert_eq!(h.state_of(2), Some(OccState::Dismissed));
    assert_eq!(h.shown_len(), 2, "出し直しを 2 度数えない");
    // 何分たっても出ない(期限も延びない)。続きのエラーが解消すれば覚えを捨てる
    h.advance(3600);
    assert_eq!(h.visible(), None);
    h.close(1);
    h.tick_at(h.secs + 10);
    assert_eq!(h.state_of(1), None);
}

/// 一度も全画面に描いていない発生(地震・災害に隠れていた)は、切断のあと確かめられたら出せる。
#[test]
fn an_occurrence_that_was_never_drawn_is_shown_after_reconnecting() {
    let mut h = H::new(30 * 60);
    h.open(1, TEMP, 12011, "エラー");
    h.tick_at(10);
    // 地震に隠れて、描かれないうちに切断する(`Showing` のまま、枠は地震の下)
    h.send_quake();
    h.tick_at(20);
    let quake = h.quake();
    h.assert_frames(Some(&quake), true);
    assert_eq!(h.showing(), Some(1));
    h.mode = Mode::Offline;
    h.tick_at(30);
    assert_eq!(h.state_of(1), Some(OccState::Pending), "見られていない");
    assert_eq!(h.shown_len(), 0, "回数も戻す");
    // 地震を閉じ、つなぎ直して確かめられたら出る
    assert!(h.key());
    h.mode = Mode::Live;
    h.tick_at(40);
    let want = h.printer_view(1);
    h.assert_frames(Some(&want), true);
    assert_eq!(h.shown_len(), 1);
}

/// 切断のあと、つなぎ直しで確かめられなかった(閉じた)エラーは出ない。
#[test]
fn an_error_that_is_gone_after_reconnecting_never_comes_back() {
    let mut h = H::new(30 * 60);
    h.open(1, TEMP, 12011, "エラー");
    h.tick_at(10);
    assert!(h.visible().is_some());
    h.mode = Mode::Offline;
    h.advance(30);
    assert_eq!(h.visible(), None);
    h.mode = Mode::Live;
    h.close(1);
    h.advance(30);
    assert_eq!(h.visible(), None);
    assert_eq!(h.state_of(1), None);
}

/// STALE(`Online` のまま `info` が途絶えた): 見えているものは残し、新しくは出さない。
#[test]
fn stale_keeps_the_visible_alert_and_starts_nothing_new() {
    let mut h = H::new(30 * 60);
    h.open(1, TEMP, 12011, "エラー");
    h.tick_at(10);
    let want = h.printer_view(1);
    h.assert_frames(Some(&want), true);
    h.mode = Mode::Stale;
    h.advance(120);
    assert_eq!(
        h.visible().as_ref(),
        Some(&want),
        "STALE でも見えているものは残す"
    );
    h.open(2, PRINT, 9, "STALE の間に開いた");
    h.advance(60);
    assert_eq!(h.visible().as_ref(), Some(&want));
    assert_eq!(
        h.state_of(2),
        Some(OccState::Pending),
        "STALE の間も新しい発生は見つけて覚える(出すのは鮮度が戻ってから)"
    );
    assert_eq!(
        h.visible().as_ref(),
        Some(&want),
        "STALE の間は新しくは出さない"
    );
    // 受信が戻っても、表示中のものが続く。閉じたら新しいものが出る
    h.mode = Mode::Live;
    h.tick_at(h.secs + 10);
    assert_eq!(h.state_of(2), Some(OccState::Pending));
    assert_eq!(h.showing(), Some(1));
}

// ---- 上限の再判定・STALE・窓の境目 ----

/// すでに 5 回出した状態で、別々の元から同じ周期に 2 件開くと、6 回目のあと、残りは枠に入れる直前の再判定で
/// 上限に当たって抑えられる(7 回目にならない)。
#[test]
fn two_occurrences_opened_together_cannot_pass_the_hourly_limit() {
    let mut h = H::new(30 * 60);
    for (i, source) in [INFO, TEMP, BOX, PRINT, ACE].iter().enumerate() {
        h.open(i as u64 + 1, *source, 10 + i as i64, "エラー");
        h.tick_at(h.secs + 10);
        assert_eq!(h.showing(), Some(i as u64 + 1));
        assert!(h.key());
        h.advance(50);
    }
    assert_eq!(h.shown_len(), 5);
    // 同じ元の 5 分の規則を避けて、別々の元(INFO・TEMP)が同じ周期に開く。見つけた時点ではどちらも 5 回の中
    h.advance(300);
    h.open(6, INFO, 99, "6 回目になるほう");
    h.open(7, TEMP, 98, "7 回目になりかけるほう");
    h.tick_at(h.secs + 10);
    assert_eq!(h.showing(), Some(7), "新しいほうが 6 回目");
    assert_eq!(h.state_of(6), Some(OccState::Pending));
    assert!(h.key());
    h.tick_at(h.secs + 10);
    assert_eq!(h.visible(), None, "残りは上限(6 回)を超えるので出さない");
    assert_eq!(h.state_of(6), Some(OccState::Suppressed));
    assert_eq!(h.shown_len(), 6);
    h.advance(600);
    assert_eq!(h.visible(), None);
}

/// STALE の間に起き直した同じ(元・コード)は、鮮度が戻ってから判定するのではなく、初めて見た時点で抑える。
/// 終わりの記録は 5 分で消えるので、前の発生の終わりから 4 分 59 秒で起き、5 分 1 秒で `info` が戻っても出ない。
#[test]
fn a_restart_seen_during_stale_is_suppressed_when_it_is_first_seen() {
    let mut h = H::new(30 * 60);
    h.open(1, TEMP, 12011, "エラー");
    h.tick_at(10);
    assert!(h.key());
    h.advance(590);
    h.close(1);
    h.tick_at(610);
    assert_eq!(h.mgr.printer_alerts().map(|p| p.ends_len()), Some(1));
    // 受信が止まる(最後の info は 610 秒)。終わり(610)から 299 秒後に同じ元・コードが開く
    h.mode = Mode::Stale;
    h.advance(289);
    h.open(2, TEMP, 12011, "エラー");
    h.advance(10);
    assert_eq!(h.secs, 909);
    assert_eq!(h.visible(), None, "STALE の間は新しくは出さない");
    assert_eq!(
        h.state_of(2),
        Some(OccState::Suppressed),
        "初めて見た時点で抑えを判定して覚える"
    );
    // 終わりから 301 秒で info が戻る(終わりの記録はもう無い)。それでも出ない
    h.mode = Mode::Live;
    h.tick_at(911);
    assert_eq!(h.mgr.printer_alerts().map(|p| p.ends_len()), Some(0));
    assert_eq!(h.visible(), None);
    assert_eq!(h.state_of(2), Some(OccState::Suppressed));
    h.advance(600);
    assert_eq!(h.visible(), None);
    assert_eq!(h.shown_len(), 1);

    // 抑えに当たらない起き直しは、STALE の間 `Pending` で待ち、鮮度が戻ったら出る
    let mut h = H::new(30 * 60);
    h.mode = Mode::Stale;
    h.advance(120);
    h.open(1, TEMP, 12011, "エラー");
    h.advance(10);
    assert_eq!(h.visible(), None);
    assert_eq!(h.state_of(1), Some(OccState::Pending));
    h.mode = Mode::Live;
    h.tick_at(h.secs + 10);
    assert_eq!(h.showing(), Some(1));
}

/// 窓の境目ちょうど: 前の発生の終わり・同じ元の表示からの 5 分、全体の 1 時間は、ちょうどで明ける(手前は抑える)。
#[test]
fn the_five_minute_and_one_hour_windows_open_exactly_at_the_boundary() {
    // 前の発生の終わりから 5 分(同じ元・コード)
    for (gap, suppressed) in [(299, true), (300, false)] {
        let mut h = H::new(30 * 60);
        h.open(1, TEMP, 12011, "エラー");
        h.tick_at(10);
        assert!(h.key());
        h.close(1);
        h.tick_at(20);
        h.open(2, TEMP, 12011, "エラー");
        h.tick_at(20 + gap);
        let want = if suppressed {
            OccState::Suppressed
        } else {
            OccState::Showing { since: h.now() }
        };
        assert_eq!(h.state_of(2), Some(want), "終わりから {gap} 秒");
    }
    // 同じ元の表示から 5 分(コードは違う)
    for (gap, suppressed) in [(299, true), (300, false)] {
        let mut h = H::new(30 * 60);
        h.open(1, PRINT, 100, "エラー");
        h.tick_at(10);
        assert!(h.key());
        h.open(2, PRINT, 200, "別のコード");
        h.tick_at(10 + gap);
        let want = if suppressed {
            OccState::Suppressed
        } else {
            OccState::Showing { since: h.now() }
        };
        assert_eq!(h.state_of(2), Some(want), "表示から {gap} 秒");
    }
    // 全体の 1 時間(最初の表示は 10 秒。6 回を 10 秒おきに出し、7 回目を最初の表示から 1 時間の手前・ちょうどに)
    for (at, suppressed) in [(3609, true), (3610, false)] {
        let mut h = H::new(30 * 60);
        for (i, source) in [INFO, TEMP, BOX, PRINT, ACE, JOB].iter().enumerate() {
            h.open(i as u64 + 1, *source, 10 + i as i64, "エラー");
            h.tick_at(10 * (i as u64 + 1));
            assert_eq!(h.showing(), Some(i as u64 + 1));
            assert!(h.key());
        }
        assert_eq!(h.shown_len(), 6);
        h.open(7, INFO, 99, "7 回目");
        h.tick_at(at);
        let want = if suppressed {
            OccState::Suppressed
        } else {
            OccState::Showing { since: h.now() }
        };
        assert_eq!(h.state_of(7), Some(want), "最初の表示から {} 秒", at - 10);
    }
}

// ---- 描く前の消灯 ----

/// `app.tick` が点灯中として枠に入れた直後に、runtime が同じ周期で消灯することがある。一度も描かれていない枠は
/// 見られていないので、未表示の `Pending`(回数も戻す)に戻り、点灯したら改めて出る。消灯中の枠は `visible_alert`
/// から外れる。
#[test]
fn an_alert_turned_off_before_it_was_ever_drawn_returns_to_pending() {
    let mut h = H::new(30 * 60);
    h.open(1, TEMP, 12011, "エラー");
    h.tick_at(10);
    assert_eq!(h.showing(), Some(1), "tick は点灯中として枠に入れた");
    assert_eq!(h.shown_len(), 1);
    // 描く前に、runtime が消灯する
    let now = h.now();
    h.mgr.set_display_on(false, now);
    assert_eq!(h.visible(), None, "消灯中の枠は見えるアラートから外す");
    assert_eq!(h.state_of(1), Some(OccState::Pending));
    assert_eq!(h.showing(), None);
    assert_eq!(h.shown_len(), 0, "回数も戻す");
    h.advance(3600);
    assert_eq!(h.visible(), None, "消灯中は出さない(期限も進まない)");
    assert_eq!(h.state_of(1), Some(OccState::Pending));
    // 点灯したら出る(出し始めから数える)
    let now = h.now();
    h.mgr.set_display_on(true, now);
    h.tick_at(h.secs + 10);
    assert_eq!(h.state_of(1), Some(OccState::Showing { since: h.now() }));
    let want = h.printer_view(1);
    h.assert_frames(Some(&want), true);
    assert_eq!(h.shown_len(), 1);
}

/// 一度描いたあとの消灯では、枠は残る(期限は進み、点灯で同じ枠が戻る)。消灯中は `visible_alert` から外れ、
/// 見えない枠で巡回・キーのラベルが止まらない。
#[test]
fn an_alert_turned_off_after_it_was_drawn_is_kept_but_hidden_while_off() {
    let mut h = H::new(30 * 60);
    h.open(1, TEMP, 12011, "エラー");
    h.tick_at(10);
    let want = h.printer_view(1);
    h.assert_frames(Some(&want), true);
    let since = h.t0 + Duration::from_secs(10);
    let now = h.now();
    h.mgr.set_display_on(false, now);
    assert_eq!(h.visible(), None);
    assert_eq!(h.state_of(1), Some(OccState::Showing { since }));
    // 消灯中のキーのラベルは「画面を点ける」で、アラートの「閉じる」ではない
    let keys = App::panel_view(&h.mgr).expect("view").keys;
    assert_eq!(keys.select, Some("画面を点ける"));
    h.advance(120);
    assert_eq!(h.state_of(1), Some(OccState::Showing { since }));
    let now = h.now();
    h.mgr.set_display_on(true, now);
    h.tick_at(h.secs + 10);
    assert_eq!(
        h.state_of(1),
        Some(OccState::Showing { since }),
        "出し直さない"
    );
    h.assert_frames(Some(&want), true);
}

// ---- 焼き付き対策の演出 ----

/// 焼き付き対策の演出中は描画が演出に回る。プリンタの枠が見えるようになった周期で演出を打ち切り、同じ周期にアラートを
/// 描く(キーやパネルのラベルが「閉じる」になるのに、描かれていない、という状態を作らない)。地震・災害の演出中の
/// 動きは変えない。
#[test]
fn a_printer_alert_ends_the_burn_in_effect_and_is_drawn_in_the_same_tick() {
    let mut h = H::with_refresh(30 * 60, Duration::from_secs(60));
    h.tick_at(70);
    assert!(h.mgr.refreshing(), "演出が始まった");
    h.open(1, TEMP, 12011, "エラー");
    h.tick_at(71);
    assert!(
        !h.mgr.refreshing(),
        "プリンタの枠が見えるようになった周期で打ち切る"
    );
    let want = h.printer_view(1);
    assert_eq!(h.visible().as_ref(), Some(&want));
    h.assert_cpu_inner(&want, "同じ周期にアラートが描かれる(演出の絵ではない)");
    let (kind, top) = h.gpu();
    assert_eq!(kind, TopKind::Upload);
    let want_top = h.expect_top(&want);
    assert!(top.as_deref() == Some(&want_top[..]));
    assert_eq!(h.state_of(1), Some(OccState::Showing { since: h.now() }));

    // 地震・災害の演出中の動きは変えない(演出は続く。地震は演出が終わるまで描かれない、今までのまま)
    let mut h = H::with_refresh(30 * 60, Duration::from_secs(60));
    h.tick_at(70);
    assert!(h.mgr.refreshing());
    h.send_quake();
    h.tick_at(71);
    assert!(h.mgr.refreshing(), "地震では打ち切らない");
}

// ---- 切断の通し番号・点灯の最初のフレーム・描いた印 ----

/// Provider は最新のスナップショットだけを読む。周期が止まっている間(VT が無効など)に切断・つなぎ直し・確かめ直しまで
/// 進むと、次の周期の値は `Online` で確かめ済みに見える。切断の通し番号が変わったら、描いたものは `Dismissed`
/// (出し直さない)、描いていないものは `Pending` に戻す(見られていないので、確かめられたら出す)。
#[test]
fn a_disconnect_skipped_between_two_ticks_does_not_reshow_a_drawn_alert() {
    let mut h = H::new(30 * 60);
    h.open(1, TEMP, 12011, "エラー");
    h.tick_at(10);
    let want = h.printer_view(1);
    h.assert_frames(Some(&want), true);
    assert_eq!(h.shown_len(), 1);
    // 周期が止まっている間に切断・つなぎ直し・同じ発生の確かめ直しまで進み、中間の値は読まれない
    h.disconnects += 1;
    h.tick_at(h.secs + 300);
    assert_eq!(h.visible(), None, "復帰後に同じ発生を出し直さない");
    assert_eq!(h.showing(), None);
    assert_eq!(h.state_of(1), Some(OccState::Dismissed));
    assert!(!h.is_covered());
    h.assert_frames(None, true);
    assert_eq!(h.shown_len(), 1, "回数も 2 度数えない");
    h.advance(3600);
    assert_eq!(h.visible(), None);
    // 切断がなければ通し番号は変わらず、続きの枠は何も動かない
    let mut h = H::new(30 * 60);
    h.open(1, TEMP, 12011, "エラー");
    h.tick_at(10);
    let want = h.printer_view(1);
    h.assert_frames(Some(&want), true);
    h.advance(120);
    assert_eq!(h.visible().as_ref(), Some(&want));
}

/// 描かれていない枠は、切断を読み飛ばしても `Pending` に戻り、確かめられていれば出し直す(見られていない)。
#[test]
fn a_disconnect_skipped_between_two_ticks_returns_an_undrawn_alert_to_pending() {
    let mut h = H::new(30 * 60);
    h.open(1, TEMP, 12011, "エラー");
    h.tick_at(10);
    assert_eq!(h.showing(), Some(1));
    assert_eq!(h.shown_len(), 1);
    // 描かないまま、切断を読み飛ばす
    h.disconnects += 1;
    h.tick_at(20);
    assert_eq!(h.shown_len(), 1, "戻した回数を数え直して、1 回だけ");
    assert_eq!(h.state_of(1), Some(OccState::Showing { since: h.now() }));
    let want = h.printer_view(1);
    h.assert_frames(Some(&want), true);
}

/// 描いた枠を残して消灯 → 消灯中に焼き付き対策の演出が始まる → 点灯して、`tick` を挟まず描く。最初のフレームで
/// アラートが描かれ(CPU・GPU とも)、キーで「まだ描かれていない枠」を閉じることにならない。
#[test]
fn turning_the_display_on_ends_a_burn_in_effect_that_started_while_off() {
    let mut h = H::with_refresh(30 * 60, Duration::from_secs(60));
    h.open(1, TEMP, 12011, "エラー");
    h.tick_at(10);
    let want = h.printer_view(1);
    h.assert_frames(Some(&want), true);
    let now = h.now();
    h.mgr.set_display_on(false, now);
    assert_eq!(h.visible(), None);
    h.tick_at(70);
    assert!(
        h.mgr.refreshing(),
        "消灯中は見えるアラートが無く、演出が始まる"
    );
    // 点灯して、次の tick より先に描く
    let now = h.now();
    h.mgr.set_display_on(true, now);
    assert!(
        !h.mgr.refreshing(),
        "点灯で、見える枠があれば演出を打ち切る"
    );
    assert_eq!(h.visible().as_ref(), Some(&want));
    h.assert_cpu_inner(&want, "点灯の最初のフレームでアラートが描かれる");
    let (kind, top) = h.gpu();
    assert_eq!(kind, TopKind::Upload, "GPU の重ね絵も作り直す");
    let want_top = h.expect_top(&want);
    assert!(top.as_deref() == Some(&want_top[..]));
    assert_eq!(
        h.state_of(1),
        Some(OccState::Showing {
            since: h.t0 + Duration::from_secs(10)
        })
    );
}

/// 描いた印は CPU の `render` だけ・GPU の `render_composite` だけでも付く(直後の切断で、どちらも出し直さない)。
/// どちらも描かなければ付かない(`Pending` に戻る)。
#[test]
fn a_cpu_only_or_a_gpu_only_draw_marks_the_alert_as_seen() {
    for (cpu, gpu, want_state) in [
        (true, false, OccState::Dismissed),
        (false, true, OccState::Dismissed),
        (false, false, OccState::Pending),
    ] {
        let mut h = H::new(30 * 60);
        h.open(1, TEMP, 12011, "エラー");
        h.tick_at(10);
        assert_eq!(h.showing(), Some(1));
        if cpu {
            h.cpu();
        }
        if gpu {
            h.gpu();
        }
        h.mode = Mode::Offline;
        h.tick_at(20);
        assert_eq!(h.state_of(1), Some(want_state), "cpu = {cpu}, gpu = {gpu}");
    }
}

// ---- 実機の順番(POC-009 付録 B)の通し ----

/// 付録 B の順(10107 → info pause = 1 → 10401 → resume 200 → info pause = 3 → resumed 200・start → pause = 0)を
/// 通す。全画面は 10107 で 1 回出て、resume の 200 で閉じる。そのあと画面は「再開中」→「印刷中」に戻り、
/// アラートはもう出ない。
#[test]
fn the_whole_filament_runout_sequence_ends_with_resuming_then_printing() {
    let mut h = H::new(30 * 60);
    let mut w = Wire::new();
    let phase = |h: &H, w: &Wire| -> (bool, bool) {
        let snap = PrinterSnapshot {
            link: Link::Online,
            last_info_at: Some(h.now()),
            state: w.state.clone(),
            ..PrinterSnapshot::initial()
        };
        let clock = Clock {
            now: h.now(),
            wall: chrono::Local::now(),
        };
        match view_of(&snap, &clock, STALE_SECS, CenterView::Plain, false).phase {
            Phase::Printing(j) => (j.paused, j.resuming),
            other => panic!("印刷中のはず: {other:?}"),
        }
    };
    macro_rules! step {
        ($h:expr, $w:expr, $v:expr) => {{
            let a = $w.apply($v);
            $h.state = $w.state.clone();
            $h.tick_at($h.secs + 10);
            a
        }};
    }
    step!(h, w, project(0, "printing"));
    step!(h, w, print_report("start", "printing", 200, "done"));
    assert_eq!(h.visible(), None);
    assert_eq!(phase(&h, &w), (false, false));
    // 10107 → 全画面が出る
    let a = step!(
        h,
        w,
        print_report("pause", "paused", 10107, "Filament is runout")
    );
    let occurrence = a.opened[0];
    let shown = h.visible().expect("フィラメント切れ");
    h.assert_frames(Some(&shown), true);
    step!(h, w, project(1, "paused"));
    assert_eq!(phase(&h, &w), (true, false));
    // 10401: 何も動かさない
    step!(h, w, print_report("pause", "paused", 10401, "用户发起"));
    assert_eq!(h.visible().as_ref(), Some(&shown));
    assert_eq!(h.showing(), Some(occurrence));
    // 再開(resume 200)→ 全画面が閉じる
    let a = step!(h, w, print_report("resume", "resuming", 200, "done"));
    assert_eq!(a.closed, [occurrence]);
    h.assert_frames(None, true);
    assert_eq!(h.state_of(occurrence), None);
    // info pause = 3: 再開中。アラートは出ない
    step!(h, w, project(3, "paused"));
    assert_eq!(phase(&h, &w), (true, true), "再開中");
    assert_eq!(h.visible(), None);
    // resumed 200 → start → pause = 0: 印刷中
    step!(h, w, print_report("resume", "resumed", 200, "done"));
    step!(h, w, print_report("start", "printing", 200, "done"));
    assert_eq!(h.visible(), None);
    step!(h, w, project(0, "printing"));
    assert_eq!(phase(&h, &w), (false, false), "印刷中に戻る");
    assert!(w.state.errors.is_empty());
    h.advance(600);
    assert_eq!(h.visible(), None);
    assert_eq!(h.shown_len(), 1, "全画面は 1 回だけ");
}

// ---- 実機のフィラメント切れ(POC-009 付録 B) ----

/// `report.rs` の合成を通した状態(手で作ったスナップショットではない)。
struct Wire {
    state: PrinterState,
    redactor: Redactor,
    counter: AtomicU64,
}

impl Wire {
    fn new() -> Self {
        Self {
            state: PrinterState::default(),
            redactor: Redactor::new(["TESTTOKEN0123456789"]),
            counter: AtomicU64::new(0),
        }
    }

    fn apply(&mut self, v: serde_json::Value) -> crate::printer::report::Applied {
        let ctx = ApplyCtx {
            redactor: &self.redactor,
            occurrences: &self.counter,
            now: SystemTime::UNIX_EPOCH + Duration::from_secs(12 * 3600),
            unconfirmed: &BTreeSet::new(),
            fresh_feed: &BTreeSet::new(),
        };
        match apply_report(&mut self.state, v.to_string().as_bytes(), &ctx) {
            Outcome::Applied(a) => a,
            Outcome::Dropped => panic!("捨てられた"),
        }
    }
}

fn project(pause: i64, state: &str) -> serde_json::Value {
    serde_json::json!({"type": "info", "action": "report", "state": "done", "code": 200, "msg": "done",
        "data": {"printerName": "Anycubic Kobra 3", "state": "busy",
          "project": {"state": state, "print_status": 1, "filename": "example-part.gcode.3mf", "pause": pause,
                      "progress": 38, "curr_layer": 231, "total_layers": 712, "remain_time": 536, "task_id": -1},
          "temp": {"curr_hotbed_temp": 80, "curr_nozzle_temp": 239, "target_hotbed_temp": 80, "target_nozzle_temp": 240}}})
}

fn print_report(action: &str, state: &str, code: i64, msg: &str) -> serde_json::Value {
    serde_json::json!({"type": "print", "action": action, "state": state, "code": code, "msg": msg,
        "data": {"progress": 38, "curr_layer": 231, "total_layers": 712}})
}

/// 実機の電文の順番(10107 → 10401 → resume 200)で、アラートは「フィラメント切れ」の 1 回だけ出て、再開で消える。
/// 10401(`用户发起`)で閉じたり開き直したりしない。
#[test]
fn the_real_filament_runout_sequence_shows_one_alert_and_resume_closes_it() {
    let mut h = H::new(30 * 60);
    let mut w = Wire::new();
    w.apply(project(0, "printing"));
    w.apply(print_report("start", "printing", 200, "done"));
    h.state = w.state.clone();
    h.advance(30);
    assert_eq!(h.visible(), None);
    assert!(w.state.errors.is_empty());

    // 10107: フィラメント切れ
    let a = w.apply(print_report("pause", "paused", 10107, "Filament is runout"));
    assert_eq!(a.opened.len(), 1);
    let occurrence = a.opened[0];
    h.state = w.state.clone();
    h.tick_at(h.secs + 10);
    let shown = h.visible().expect("フィラメント切れのアラート");
    let AlertView::Printer(v) = &shown else {
        panic!("プリンタのアラート");
    };
    assert_eq!(v.kind, PrinterAlertKind::FilamentRunout);
    assert_eq!(v.kind.heading(), "フィラメント切れ");
    assert_eq!(v.code, 10107);
    assert_eq!(v.message, FILAMENT_RUNOUT_GUIDE);
    h.assert_frames(Some(&shown), true);

    // info の pause = 1
    w.apply(project(1, "paused"));
    h.state = w.state.clone();
    h.tick_at(h.secs + 10);
    assert_eq!(h.visible().as_ref(), Some(&shown));

    // 10401(用户发起): エラーとして開かず、10107 も閉じない・開き直さない
    let a = w.apply(print_report("pause", "paused", 10401, "用户发起"));
    assert!(
        a.opened.is_empty() && a.closed.is_empty() && a.confirmed.is_empty(),
        "{a:?}"
    );
    assert_eq!(w.state.errors.len(), 1);
    assert_eq!(w.state.errors[0].occurrence, occurrence, "発生番号は同じ");
    assert_eq!(w.state.errors[0].code, 10107, "コードは 10107 のまま");
    h.state = w.state.clone();
    h.advance(30);
    assert_eq!(
        h.visible().as_ref(),
        Some(&shown),
        "10401 のあとも同じアラートが見えたまま"
    );
    assert_eq!(h.showing(), Some(occurrence));
    assert_eq!(h.shown_len(), 1);
    // 抑えの規則で 1 回に見えているのではない: 10401 が別の発生を作っていないことを発生の数で確かめる
    assert_eq!(
        h.mgr.printer_alerts().map(|p| p.state_of(occurrence + 1)),
        Some(None)
    );

    // 再開の途中(pause = 3)でも、アラートは続く(解消の根拠は print の 200)
    w.apply(project(3, "paused"));
    h.state = w.state.clone();
    h.advance(10);
    assert_eq!(h.visible().as_ref(), Some(&shown));

    // 再開: print resume の 200 で 10107 が閉じる → アラートが消える
    let a = w.apply(print_report("resume", "resuming", 200, "done"));
    assert_eq!(a.closed, [occurrence]);
    assert!(w.state.errors.is_empty());
    h.state = w.state.clone();
    h.tick_at(h.secs + 10);
    h.assert_frames(None, true);
    assert!(!h.is_covered());
    assert_eq!(h.shown_len(), 1, "フィラメント切れは 1 回だけ出た");
}

/// 手で一時停止しただけ(10401 だけ)では、アラートもエラーも出ない。
#[test]
fn a_manual_pause_alone_raises_no_alert() {
    let mut h = H::new(30 * 60);
    let mut w = Wire::new();
    w.apply(project(0, "printing"));
    let a = w.apply(print_report("pause", "paused", 10401, "用户发起"));
    assert!(a.opened.is_empty() && a.closed.is_empty());
    w.apply(project(1, "paused"));
    assert!(w.state.errors.is_empty());
    h.state = w.state.clone();
    h.advance(60);
    assert_eq!(h.visible(), None);
    assert_eq!(h.shown_len(), 0);
}
