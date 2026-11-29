//! プリンタ画面のカメラ(Issue #105 T7。docs/printer/design.md「画面」「カメラ」、PRD の AC10・AC11)。
//! 画面の `observe` / `tick` / `render` と、共有値(`CameraShared`)だけを使う。映像の元は無い(フレームは試験が
//! `CameraShared::push` で置く)。
use super::*;
use crate::printer::report::{
    ErrorContext, ErrorSource, Job, JobEnd, PrinterError, PrinterState, ReportKind,
};
use crate::screen::assert_key_labels_match_actions;
use chrono::TimeZone;
use miharashi_render::{Canvas, TextEngine};
use std::time::SystemTime;

const STALE: u64 = 60;
/// 映像の色(背景・枠・カードと違う、はっきりした色)
const GREEN: [u8; 4] = [10, 200, 30, 255];

fn wall() -> chrono::DateTime<chrono::Local> {
    chrono::Local
        .with_ymd_and_hms(2026, 1, 1, 12, 0, 0)
        .single()
        .unwrap_or_else(chrono::Local::now)
}

fn job(end: Option<JobEnd>) -> Job {
    Job {
        filename: Some("a.gcode".to_string()),
        model_name: ModelName::new("a.gcode"),
        state: None,
        state_kind: None,
        task_id: Some(1),
        print_status: Some(1),
        progress: Some(42),
        curr_layer: Some(10),
        total_layers: Some(100),
        print_time_min: Some(30),
        remain_time_min: Some(90),
        paused: false,
        resuming: false,
        end,
    }
}

/// 印刷中(`Online`)。`present` は `camera_present`。
fn printing(now: Instant, present: bool) -> PrinterSnapshot {
    PrinterSnapshot {
        generation: 1,
        link: Link::Online,
        subscribed: true,
        last_info_at: Some(now),
        remain_at: Some(now),
        camera_present: present,
        state: PrinterState {
            job: Some(job(None)),
            ..PrinterState::default()
        },
        ..PrinterSnapshot::initial()
    }
}

fn world(s: PrinterSnapshot) -> World {
    World {
        printer: Some(Arc::new(s)),
        wall: Some(wall()),
        ..World::default()
    }
}

fn frame(color: [u8; 4]) -> Arc<Pixmap> {
    let mut p = Pixmap::new(32, 18).expect("小さな画像");
    for px in p.data_mut().chunks_mut(4) {
        px.copy_from_slice(&color);
    }
    Arc::new(p)
}

/// カメラの共有値つきの、見えている画面。
fn screen(now: Instant) -> (PrinterScreen, CameraShared) {
    let shared = CameraShared::new();
    let mut s = PrinterScreen::new(STALE).with_camera(shared.clone());
    s.on_enter(now);
    s.set_presentation(true, false, true, now);
    (s, shared)
}

/// 本番の 1 周期と同じ順(`ScreenManager::tick`): `observe` のあとに `tick`。
fn cycle(s: &mut PrinterScreen, w: &World, now: Instant) -> bool {
    s.observe(w, now);
    s.tick(w, now)
}

fn px(c: &Canvas, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * c.width() + x) * 4) as usize;
    c.pixmap.data()[i..i + 4].try_into().expect("4 バイト")
}

fn draw(s: &mut PrinterScreen, w: &World, size: (u32, u32)) -> Canvas {
    let mut c = Canvas::new(size.0, size.1);
    let mut t = TextEngine::new("Noto Sans CJK JP");
    let mut ctx = RenderContext {
        canvas: &mut c,
        text: &mut t,
        world: w,
        covered: false,
        force_overlay: false,
    };
    s.render(&mut ctx);
    c
}

fn frame_center(size: (u32, u32)) -> (u32, u32) {
    let (x, y, w, h) = layout(size.0, size.1).framed().frame;
    ((x + w / 2.0) as u32, (y + h / 2.0) as u32)
}

/// 候補 `Camera`: `camera = "auto"` で `video` 付き(共有値がある)・`camera_present`・印刷中・30 秒の失敗の待ちでない。
/// どれかが欠けると、`Plain` のまま(`5` キーのラベルも付かない)。
#[test]
fn the_camera_is_a_candidate_only_when_every_condition_holds() {
    let t0 = Instant::now();
    // 共有値が無い(`camera = "off"`・`video` の無いビルド): カメラありと報告されても候補に出ない
    let mut plain = PrinterScreen::new(STALE);
    plain.on_enter(t0);
    plain.set_presentation(true, false, true, t0);
    cycle(&mut plain, &world(printing(t0, true)), t0);
    assert_eq!(plain.page(), Some("PLAIN"));
    assert_eq!(plain.key_labels().select, None);
    // カメラなし
    let (mut s, shared) = screen(t0);
    cycle(&mut s, &world(printing(t0, false)), t0);
    assert_eq!(s.page(), Some("PLAIN"));
    assert!(!shared.want(t0));
    // 印刷中でない(待機中)
    let mut idle = printing(t0, true);
    idle.state.job = None;
    let (mut s, shared) = screen(t0);
    cycle(&mut s, &world(idle), t0);
    assert_eq!(s.page(), Some("PLAIN"));
    assert!(!shared.want(t0));
    // 全部そろう
    let (mut s, shared) = screen(t0);
    cycle(&mut s, &world(printing(t0, true)), t0);
    assert_eq!(s.page(), Some("CAMERA"));
    assert_eq!(s.key_labels().select, Some("切替"));
    assert!(shared.want(t0), "映像を見せるので希望は on");
    assert_key_labels_match_actions(&mut s, t0);
}

/// 映像の失敗(30 秒の待ち)の間は候補から外れ、元の表示(`Plain`)に戻り、希望も下りる。明けたら戻る。
#[test]
fn a_failure_removes_the_camera_for_30_seconds_then_it_comes_back() {
    let t0 = Instant::now();
    let w = world(printing(t0, true));
    let (mut s, shared) = screen(t0);
    cycle(&mut s, &w, t0);
    assert_eq!(s.page(), Some("CAMERA"));
    shared.open_session(1);
    assert!(shared.push(1, frame(GREEN)));
    cycle(&mut s, &w, t0);
    assert!(s.camera_frame.is_some());
    // 失敗(worker が置く)
    let t1 = t0 + Duration::from_secs(1);
    shared.set_failed_until(t1 + Duration::from_secs(30));
    cycle(&mut s, &w, t1);
    assert_eq!(s.page(), Some("PLAIN"), "元の表示に戻る");
    assert!(s.camera_frame.is_none(), "最後のフレームも持たない");
    assert!(!shared.want(t1), "希望は下りる");
    assert!(!s.animating());
    let t_end = t1 + Duration::from_secs(30);
    cycle(&mut s, &w, t_end - Duration::from_millis(1));
    assert_eq!(s.page(), Some("PLAIN"));
    cycle(&mut s, &w, t_end);
    assert_eq!(s.page(), Some("CAMERA"), "30 秒たったら候補に戻る");
}

/// 希望は、見えていて点灯中で覆われていないときだけ on。条件が崩れたら、次の周期を待たずに(`set_presentation` の
/// 時点で)off。画面を離れても(`on_leave`)off。
#[test]
fn the_want_follows_visibility_the_display_and_covering() {
    let t0 = Instant::now();
    let w = world(printing(t0, true));
    let (mut s, shared) = screen(t0);
    cycle(&mut s, &w, t0);
    assert!(shared.want(t0));
    // 覆われる(アラート・メニュー)
    s.set_presentation(true, true, true, t0);
    assert!(!shared.want(t0), "覆われた: すぐ off");
    s.set_presentation(true, false, true, t0);
    cycle(&mut s, &w, t0);
    assert!(shared.want(t0), "覆いが取れたら on");
    // 消灯
    s.set_presentation(true, false, false, t0);
    assert!(!shared.want(t0), "消灯: すぐ off");
    s.set_presentation(true, false, true, t0);
    cycle(&mut s, &w, t0);
    assert!(shared.want(t0));
    // 見えなくなる
    s.set_presentation(false, false, true, t0);
    assert!(!shared.want(t0), "見えない: すぐ off");
    s.set_presentation(true, false, true, t0);
    cycle(&mut s, &w, t0);
    assert!(shared.want(t0));
    // 画面を離れる
    s.on_leave(t0);
    assert!(!shared.want(t0), "離れた: すぐ off");
    // 画面が周期に呼ばれなくなっても、3 秒更新が無ければ off とみなされる
    s.on_enter(t0);
    s.set_presentation(true, false, true, t0);
    cycle(&mut s, &w, t0);
    assert!(shared.want(t0 + Duration::from_millis(2999)));
    assert!(!shared.want(t0 + Duration::from_secs(3)));
}

/// 印刷が終わる・STALE・切断になると、映像は要らない(希望 off・候補から外れる)。
#[test]
fn leaving_the_printing_state_drops_the_camera_and_the_want() {
    let t0 = Instant::now();
    let (mut s, shared) = screen(t0);
    cycle(&mut s, &world(printing(t0, true)), t0);
    assert!(shared.want(t0));
    // ジョブが終わった
    let mut done = printing(t0, true);
    done.state.job = Some(job(Some(JobEnd::Finished)));
    cycle(&mut s, &world(done), t0);
    assert_eq!(s.page(), Some("PLAIN"));
    assert!(!shared.want(t0));
    // STALE
    let (mut s, shared) = screen(t0);
    cycle(&mut s, &world(printing(t0, true)), t0);
    let late = t0 + Duration::from_secs(STALE);
    cycle(&mut s, &world(printing(t0, true)), late);
    assert_eq!(s.page(), Some("PLAIN"), "STALE ではカメラは止める");
    assert!(!shared.want(late));
    // 切断
    let (mut s, shared) = screen(t0);
    cycle(&mut s, &world(printing(t0, true)), t0);
    let mut off = printing(t0, true);
    off.link = Link::Offline {
        since: t0,
        reason: crate::printer::LinkError::Unreachable,
    };
    cycle(&mut s, &world(off), t0);
    assert_eq!(s.page(), Some("PLAIN"));
    assert!(!shared.want(t0));
}

/// 最初の 1 枚が届くまでは枠に「カメラに接続しています」、届いたら映像。映像が止まれば(フレームが無くなれば)
/// また「接続しています」。
#[test]
fn the_frame_shows_the_connecting_message_until_the_first_picture_arrives() {
    let t0 = Instant::now();
    let w = world(printing(t0, true));
    let (mut s, shared) = screen(t0);
    cycle(&mut s, &w, t0);
    assert_eq!(
        s.center_view(),
        CenterView::Framed(FrameView {
            label: "カメラ".to_string(),
            content: FrameContent::Message("カメラに接続しています".to_string()),
        })
    );
    shared.open_session(1);
    let f = frame(GREEN);
    assert!(shared.push(1, f.clone()));
    cycle(&mut s, &w, t0);
    match s.center_view() {
        CenterView::Framed(v) => {
            assert_eq!(v.label, "カメラ");
            assert_eq!(v.content, FrameContent::Image(f));
        }
        other => panic!("映像の枠のはず: {other:?}"),
    }
    // worker が映像を止めた(フレームを捨てた)
    shared.open_session(0);
    cycle(&mut s, &w, t0);
    assert!(matches!(
        s.center_view(),
        CenterView::Framed(FrameView {
            content: FrameContent::Message(_),
            ..
        })
    ));
}

/// 新しいフレームは 1 秒を待たずに描き直しを求め、流れている間は 5 fps で動かし続ける(毎周期描く)。
/// 流れていない間(最初の 1 枚を待つ間・映像が止まったあと)は、動かし続けない(実行ループが空回りしない)。
#[test]
fn streaming_redraws_at_five_fps_and_waiting_does_not_spin() {
    let t0 = Instant::now();
    let w = world(printing(t0, true));
    let (mut s, shared) = screen(t0);
    s.observe(&w, t0);
    assert!(s.tick(&w, t0), "最初の絵");
    // まだ 1 枚も無い: 動かし続けない。変化が無ければ描き直しを求めない
    assert!(!s.animating());
    assert!(!cycle(&mut s, &w, t0 + Duration::from_millis(100)));
    assert_eq!(s.frame_interval(), Some(Duration::from_millis(200)));
    // 1 枚届く: すぐ描き直し(1 秒を待たない)
    shared.open_session(1);
    shared.push(1, frame(GREEN));
    assert!(cycle(&mut s, &w, t0 + Duration::from_millis(200)));
    assert!(s.animating(), "流れている間は動かし続ける");
    // 流れている間は、新しい 1 枚が無い周期でも描く(間隔の上限は frame_interval。描かないと空回りする)
    assert!(cycle(&mut s, &w, t0 + Duration::from_millis(300)));
    assert!(cycle(&mut s, &w, t0 + Duration::from_millis(400)));
    // 覆われると動かさない
    s.set_presentation(true, true, true, t0 + Duration::from_millis(500));
    assert!(!s.animating());
    s.set_presentation(true, false, true, t0 + Duration::from_millis(600));
    cycle(&mut s, &w, t0 + Duration::from_millis(600));
    assert!(s.animating());
    // 映像が止まる
    shared.open_session(0);
    cycle(&mut s, &w, t0 + Duration::from_millis(700));
    assert!(!s.animating());
}

/// 3D(`Model`)を出しているときの間隔は今のまま(10 fps)。カメラは 5 fps。
#[test]
fn the_frame_interval_is_200_ms_for_the_camera_and_100_ms_otherwise() {
    let t0 = Instant::now();
    let (mut s, _shared) = screen(t0);
    let w = world(printing(t0, true));
    cycle(&mut s, &w, t0);
    assert_eq!(s.page(), Some("CAMERA"));
    assert_eq!(s.frame_interval(), Some(Duration::from_millis(200)));
    // `5` キーで Plain に切り替える
    assert_eq!(s.handle_action(ScreenAction::Select, t0), Outcome::Consumed);
    assert_eq!(s.page(), Some("PLAIN"));
    assert_eq!(s.frame_interval(), Some(Duration::from_millis(100)));
}

/// `5` キー: 手で Plain を選んだら、映像は止まり(希望 off・フレームを持たない)、そのジョブの間は戻らない。
/// もう一度押すと、カメラに戻る。
#[test]
fn the_five_key_moves_between_the_camera_and_plain_and_releases_the_stream() {
    let t0 = Instant::now();
    let w = world(printing(t0, true));
    let (mut s, shared) = screen(t0);
    cycle(&mut s, &w, t0);
    shared.open_session(1);
    shared.push(1, frame(GREEN));
    cycle(&mut s, &w, t0);
    assert!(s.camera_frame.is_some());
    assert_eq!(s.handle_action(ScreenAction::Select, t0), Outcome::Consumed);
    cycle(&mut s, &w, t0);
    assert_eq!(s.page(), Some("PLAIN"));
    assert!(!shared.want(t0), "Plain を見ている間は映像を要らない");
    assert!(s.camera_frame.is_none());
    cycle(&mut s, &w, t0 + Duration::from_secs(5));
    assert_eq!(s.page(), Some("PLAIN"), "手の選択は、そのジョブの間守る");
    assert_eq!(s.handle_action(ScreenAction::Select, t0), Outcome::Consumed);
    cycle(&mut s, &w, t0 + Duration::from_secs(5));
    assert_eq!(s.page(), Some("CAMERA"));
    assert!(shared.want(t0 + Duration::from_secs(5)));
}

/// 映像は下地に描く: Canvas の枠の中身が映像の色になり(CPU の経路・GPU の経路の下地とも)、エラーのカードを開くと
/// カードが映像の上になる。
#[test]
fn the_picture_is_drawn_into_the_base_and_the_error_card_stays_on_top() {
    let t0 = Instant::now();
    let size = (1920, 1080);
    let (cx, cy) = frame_center(size);
    let mut snap = printing(t0, true);
    let w = world(snap.clone());
    let (mut s, shared) = screen(t0);
    cycle(&mut s, &w, t0);
    // 映像の前: 枠は暗い背景(映像の色ではない)
    assert_ne!(px(&draw(&mut s, &w, size), cx, cy), GREEN);
    shared.open_session(1);
    shared.push(1, frame(GREEN));
    assert!(cycle(&mut s, &w, t0));
    assert_eq!(px(&draw(&mut s, &w, size), cx, cy), GREEN, "映像が枠に出る");
    // エラーのカード(確かめられたエラー): カードの領域は映像の上に描かれる
    snap.generation = 2;
    snap.state.errors = vec![PrinterError {
        source: ErrorSource::Report(ReportKind::Info),
        code: 5,
        msg: "boom".to_string(),
        occurrence: 1,
        opened_at: SystemTime::from(wall()),
        at_open: ErrorContext::default(),
    }];
    let w2 = world(snap);
    assert!(cycle(&mut s, &w2, t0 + Duration::from_millis(100)));
    let c = draw(&mut s, &w2, size);
    let (x, y, cw, ch) = layout(size.0, size.1).card();
    let inside = px(&c, (x + cw / 2.0) as u32, (y + ch / 2.0) as u32);
    assert_ne!(inside, GREEN, "カードの上には映像が出ない");
}

/// どちらの解像度でも、映像の枠は描ける(落ちない)。大きな映像(1280×720)も枠に収まる。
#[test]
fn a_large_picture_fits_the_frame_at_both_resolutions() {
    let t0 = Instant::now();
    for size in [(2560, 1080), (1920, 1080)] {
        let w = world(printing(t0, true));
        let (mut s, shared) = screen(t0);
        cycle(&mut s, &w, t0);
        let mut big = Pixmap::new(1280, 720).expect("大きな画像");
        for p in big.data_mut().chunks_mut(4) {
            p.copy_from_slice(&GREEN);
        }
        shared.open_session(1);
        shared.push(1, Arc::new(big));
        cycle(&mut s, &w, t0);
        let c = draw(&mut s, &w, size);
        let (cx, cy) = frame_center(size);
        assert_eq!(px(&c, cx, cy), GREEN, "{size:?}");
    }
}
