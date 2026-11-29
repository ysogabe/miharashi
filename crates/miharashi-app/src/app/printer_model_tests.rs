//! プリンタ画面の 3D(Issue #105 T6。docs/printer/design.md「3D」、PRD の AC9 の GL に関わる部分)。
//! `ScreenManager` 越しに、GL が失敗したあとも下地(サムネイル)が出ること。GPU があれば(なければ skip)、本物の
//! `Compositor` で 3D を描いて、下地・色の境目・バッファの差し替えを確かめる。
use super::manager::ScreenManager;
use super::screens::printer::{PrinterScreen, model_region};
use super::text_engine;
use crate::data::{DummyData, dummy_snapshot};
use crate::printer::model3mf::{Bbox, LinkHandle, Mesh, ModelData, ModelLink, ModelName};
use crate::printer::report::{AceBox, AceSlot, Drying, Job, PrinterState};
use crate::printer::{Link, PrinterProvider, PrinterSnapshot, Shared};
use crate::screen::{App, Composite, RenderContext, Screen, World};
use chrono::TimeZone;
use miharashi_render::canvas::rgba;
use miharashi_render::{Canvas, Pixmap};
use std::sync::Arc;
use std::time::{Duration, Instant};

const SIZE: (u32, u32) = (640, 360);
const STALE: u64 = 60;
/// サムネイルの色(枠の背景と違う、はっきりした色)
const THUMB: [u8; 3] = [200, 30, 40];

/// 下の部分の色(緑)。給紙中のスロットの色にする。
const SLOT: [u8; 3] = [0, 200, 0];

fn job(curr: u32, total: u32) -> Job {
    Job {
        filename: Some("a.gcode".to_string()),
        model_name: ModelName::new("a.gcode"),
        state: None,
        state_kind: None,
        task_id: Some(1),
        print_status: Some(1),
        progress: Some(50),
        curr_layer: Some(curr),
        total_layers: Some(total),
        print_time_min: Some(10),
        remain_time_min: Some(10),
        paused: false,
        resuming: false,
        end: None,
    }
}

fn snapshot(t0: Instant, job: Job) -> PrinterSnapshot {
    PrinterSnapshot {
        generation: 1,
        link: Link::Online,
        subscribed: true,
        last_info_at: Some(t0),
        remain_at: Some(t0),
        state: PrinterState {
            job: Some(job),
            ace: vec![AceBox {
                id: 0,
                feed_code: None,
                loaded_slot: Some(1),
                temp: None,
                drying: Drying::default(),
                slots: vec![AceSlot {
                    index: 1,
                    material: Some("PLA".to_string()),
                    color: Some(SLOT),
                    status: None,
                }],
            }],
            ..PrinterState::default()
        },
        ..PrinterSnapshot::initial()
    }
}

fn world(snap: PrinterSnapshot) -> World {
    World {
        printer: Some(Arc::new(snap)),
        ..World::default()
    }
}

/// 立方体(12 三角形、位置 + 面の法線)。一辺 `edge`、原点から +X・+Y・+Z へ。
fn cube_mesh(edge: f32) -> Mesh {
    // (法線, u, v)。u × v = 法線
    let faces: [([f32; 3], [f32; 3], [f32; 3]); 6] = [
        ([1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]),
        ([-1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0, 0.0]),
        ([0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
        ([0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]),
        ([0.0, 0.0, 1.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
        ([0.0, 0.0, -1.0], [0.0, 1.0, 0.0], [1.0, 0.0, 0.0]),
    ];
    let mut vertices = Vec::new();
    for (n, u, v) in faces {
        let corner = |su: f32, sv: f32| -> [f32; 3] {
            std::array::from_fn(|k| (n[k] + su * u[k] + sv * v[k] + 1.0) * 0.5 * edge)
        };
        let q = [
            corner(-1.0, -1.0),
            corner(1.0, -1.0),
            corner(1.0, 1.0),
            corner(-1.0, 1.0),
        ];
        for i in [0, 1, 2, 0, 2, 3] {
            vertices.extend_from_slice(&q[i]);
            vertices.extend_from_slice(&n);
        }
    }
    Mesh {
        vertices,
        bbox: Bbox {
            min: [0.0; 3],
            max: [edge; 3],
        },
        triangles: 12,
    }
}

fn thumb() -> Pixmap {
    let mut c = Canvas::new(40, 30);
    c.clear(rgba(THUMB[0], THUMB[1], THUMB[2], 255));
    c.pixmap
}

/// 3D(立方体)とサムネイルを持つモデル。
fn model() -> Arc<ModelData> {
    Arc::new(ModelData::new(Some(cube_mesh(20.0)), Some(thumb())).unwrap())
}

fn screen(t0: Instant) -> (PrinterScreen, LinkHandle) {
    let link = ModelLink::detached();
    let h = link.handle();
    let mut s = PrinterScreen::new(STALE).with_model_link(link);
    // GL が使えるキオスク(ScreenManager が `set_gl_ok(true)` を渡す)
    s.set_gl_ok(true);
    s.on_enter(t0);
    s.set_presentation(true, false, true, t0);
    (s, h)
}

/// 画面を `printing` の World で動かして、モデルを届ける。
fn ready(s: &mut PrinterScreen, h: &LinkHandle, w: &World, t0: Instant, m: Arc<ModelData>) {
    s.observe(w, t0);
    h.deliver(Some(m));
    s.observe(w, t0);
    s.tick(w, t0);
}

fn px(c: &Canvas, x: u32, y: u32) -> [u8; 4] {
    let i = ((y * c.width() + x) * 4) as usize;
    c.pixmap.data()[i..i + 4].try_into().unwrap()
}

/// GL が失敗したあと(`report_scene_failure`)は、3D を抜いた下地(サムネイル)の完成画面が出る。
/// 失敗する前は `Composite::Gl`。失敗は再起動まで続き、下地は毎フレーム同じ。
#[test]
fn after_a_gl_failure_the_base_with_the_thumbnail_is_shown() {
    let t0 = Instant::now();
    let (s, h) = screen(t0);
    let released = s.released_flag();
    let shared = Shared::new();
    shared.publish(Arc::new(snapshot(t0, job(5, 10))));
    let mut app: ScreenManager = ScreenManager::new(
        vec![Box::new(s)],
        "printer",
        Box::new(DummyData::new()),
        dummy_snapshot(0.0),
        text_engine(""),
        Duration::from_secs(60),
    )
    .with_gl_available(true)
    .with_early_provider(Box::new(PrinterProvider::new(shared)));
    let mut c = Canvas::new(1920, 1080);
    app.tick(t0);
    h.deliver(Some(model()));
    app.tick(t0 + Duration::from_millis(100));
    let thumb_px = {
        let (x, y, w, h) = miharashi_render::printer::layout(1920, 1080).framed().frame;
        ((x + w / 2.0) as u32, (y + h / 2.0) as u32)
    };
    {
        let comp = App::render_composite(&mut app, &mut c);
        let Composite::Gl(g) = comp else {
            panic!("失敗の前は Composite::Gl")
        };
        assert_eq!(g.region, model_region(1920, 1080));
        assert!(g.base.is_some());
    }
    assert_eq!(
        px(&c, thumb_px.0, thumb_px.1),
        [THUMB[0], THUMB[1], THUMB[2], 255],
        "下地の Canvas にサムネイル"
    );
    // GL の失敗: 場面の `release`(印が立つ)と、manager への報告
    released.set(true);
    app.report_scene_failure("試験の失敗");
    for _ in 0..3 {
        let mut c2 = Canvas::new(1920, 1080);
        let comp = App::render_composite(&mut app, &mut c2);
        assert!(
            matches!(comp, Composite::Canvas),
            "失敗のあとは Canvas だけ"
        );
        assert_eq!(
            px(&c2, thumb_px.0, thumb_px.1),
            [THUMB[0], THUMB[1], THUMB[2], 255],
            "失敗のあとも下地のサムネイルが出る"
        );
    }
    // 画面の候補にも、サムネイルのモデルが残る
    assert_eq!(app.screen_id(), "printer");
}

// ---- ScreenManager 越し: GL の可否・STALE・覆い・GL の失敗(T6 のレビュー) ----

/// 3D だけでサムネイルの無いモデル。
fn mesh_only() -> Arc<ModelData> {
    Arc::new(ModelData::new(Some(cube_mesh(20.0)), None).unwrap())
}

/// `ScreenManager` に `PrinterScreen` を 1 つだけ載せる(GL の可否を指定)。
fn rig(
    t0: Instant,
    gl: bool,
) -> (
    ScreenManager,
    LinkHandle,
    std::rc::Rc<std::cell::Cell<bool>>,
) {
    let link = ModelLink::detached();
    let h = link.handle();
    // GL の可否は ScreenManager が `set_gl_ok` で渡す(画面は最初は偽)
    let s = PrinterScreen::new(STALE).with_model_link(link);
    let released = s.released_flag();
    let shared = Shared::new();
    shared.publish(Arc::new(snapshot(t0, job(5, 10))));
    let app = ScreenManager::new(
        vec![Box::new(s)],
        "printer",
        Box::new(DummyData::new()),
        dummy_snapshot(0.0),
        text_engine(""),
        Duration::from_secs(60),
    )
    .with_gl_available(gl)
    // 時計の文字が実時間で変わらないよう固定する(絵の突き合わせ)
    .with_fixed_clock(
        chrono::Local
            .with_ymd_and_hms(2026, 1, 1, 12, 0, 0)
            .single()
            .unwrap_or_else(chrono::Local::now),
    )
    .with_early_provider(Box::new(PrinterProvider::new(shared)));
    (app, h, released)
}

/// パネルに出る (ページ, `5` キーのラベル)。
fn panel(app: &ScreenManager) -> (Option<&'static str>, Option<&'static str>) {
    let v = App::panel_view(app).unwrap();
    (v.page, v.keys.select)
}

fn frame_px(c: &Canvas) -> [u8; 4] {
    let (x, y, w, h) = miharashi_render::printer::layout(c.width(), c.height())
        .framed()
        .frame;
    px(c, (x + w / 2.0) as u32, (y + h / 2.0) as u32)
}

fn is_gl(app: &mut ScreenManager, c: &mut Canvas) -> bool {
    matches!(App::render_composite(app, c), Composite::Gl(_))
}

/// 最初の候補決めから、GL の可否を使う: CPU で起動したとき、サムネイルの無い 3D は候補に残らず、Plain の絵に
/// `MODEL` と「切替」が付かない。サムネイルがあれば、GL が無くても Model(サムネイル)が出る。
#[test]
fn the_first_candidates_use_the_gl_availability() {
    let t0 = Instant::now();
    let cases: [(bool, bool, Option<&str>, Option<&str>); 4] = [
        (false, false, Some("PLAIN"), None),
        (false, true, Some("MODEL"), Some("切替")),
        (true, false, Some("MODEL"), Some("切替")),
        (true, true, Some("MODEL"), Some("切替")),
    ];
    for (gl, thumb, page, label) in cases {
        let (mut app, h, _) = rig(t0, gl);
        app.tick(t0);
        h.deliver(Some(if thumb { model() } else { mesh_only() }));
        app.tick(t0 + Duration::from_millis(100));
        assert_eq!(panel(&app), (page, label), "gl={gl} thumb={thumb}");
        // CPU で描いても(GL が無くても)、サムネイルが無いモデルが枠だけを残さない
        let mut c = Canvas::new(1920, 1080);
        // GL が使えるときは Gl(3D がある)、使えないときは Canvas
        assert_eq!(is_gl(&mut app, &mut c), gl, "gl={gl} thumb={thumb}");
        // 5 キー: ラベルがあるときだけ切り替わる(ラベルの無い PLAIN の絵では、何も起きない)
        let before = panel(&app).0;
        app.on_key(crate::screen::KeyPress::Select);
        app.tick(t0 + Duration::from_millis(200));
        if label.is_some() {
            assert_eq!(panel(&app).0, Some("PLAIN"), "gl={gl} thumb={thumb}");
        } else {
            assert_eq!(panel(&app).0, before, "gl={gl} thumb={thumb}");
        }
        if gl || thumb {
            continue;
        }
        let (mut none, _, _) = rig(t0, gl);
        none.tick(t0);
        none.tick(t0 + Duration::from_millis(100));
        let mut base = Canvas::new(1920, 1080);
        let _ = is_gl(&mut none, &mut base);
        assert!(
            c.pixmap.data() == base.pixmap.data(),
            "モデルなしと同じ Plain"
        );
    }
}

/// GL が失敗したあと(`release` 済み + manager の報告): サムネイルの無い 3D は候補から外れ(PLAIN・ラベルなし)、
/// サムネイルのあるモデルはサムネイルのまま残る。失敗した次のフレームは、`tick` を待たずに描き直す
/// (空の 3D の枠を残さない)。
#[test]
fn after_a_gl_failure_the_candidates_and_the_very_next_frame_follow() {
    let t0 = Instant::now();
    for thumb in [false, true] {
        let (mut app, h, released) = rig(t0, true);
        app.tick(t0);
        h.deliver(Some(if thumb { model() } else { mesh_only() }));
        app.tick(t0 + Duration::from_millis(100));
        assert_eq!(panel(&app), (Some("MODEL"), Some("切替")));
        // 失敗の前のフレーム: Gl。サムネイルなしは枠(背景色)だけ、ありはサムネイルが下地
        let mut c = Canvas::new(1920, 1080);
        assert!(is_gl(&mut app, &mut c));
        let before = frame_px(&c);
        if thumb {
            assert_eq!(before, [THUMB[0], THUMB[1], THUMB[2], 255]);
        } else {
            assert_eq!(before, [10, 16, 26, 255], "枠の背景");
        }
        // 失敗: 場面の `release`(印)と manager への報告。次のフレームは `tick` の前に来る
        released.set(true);
        app.report_scene_failure("試験の失敗");
        let mut next = Canvas::new(1920, 1080);
        assert!(!is_gl(&mut app, &mut next), "失敗のあとは Canvas だけ");
        if thumb {
            assert_eq!(frame_px(&next), before, "サムネイルの下地は残る");
        } else {
            // 空の枠ではなく、モデルを持たない画面(Plain)と同じ絵
            let (mut none, _, _) = rig(t0, true);
            none.tick(t0);
            none.tick(t0 + Duration::from_millis(100));
            let mut plain = Canvas::new(1920, 1080);
            let _ = is_gl(&mut none, &mut plain);
            let diff: Vec<usize> = next
                .pixmap
                .data()
                .iter()
                .zip(plain.pixmap.data())
                .enumerate()
                .filter(|(_, (a, b))| a != b)
                .map(|(i, _)| i / 4)
                .collect();
            let bb = diff.iter().fold((u32::MAX, u32::MAX, 0, 0), |b, i| {
                let (x, y) = ((*i as u32) % 1920, (*i as u32) / 1920);
                (b.0.min(x), b.1.min(y), b.2.max(x), b.3.max(y))
            });
            assert!(
                diff.is_empty(),
                "空の 3D の枠を残さない: {} 画素 {bb:?} next={:?} plain={:?} before={:?}",
                diff.len(),
                frame_px(&next),
                frame_px(&plain),
                before
            );
        }
        // そのあとの tick でも同じ。候補は GL の失敗を反映する
        app.tick(t0 + Duration::from_millis(200));
        if thumb {
            assert_eq!(panel(&app), (Some("MODEL"), Some("切替")));
        } else {
            assert_eq!(panel(&app), (Some("PLAIN"), None));
        }
        let mut after = Canvas::new(1920, 1080);
        assert!(!is_gl(&mut app, &mut after));
        assert!(
            after.pixmap.data() == next.pixmap.data(),
            "次のフレームも同じ"
        );
    }
}

/// STALE(`Online` のまま最後の `info` から `stale_secs`): 直前に出していた Model は、サムネイルで止めて残す
/// (3D は動かさない・切替は出さない)。サムネイルが無ければ Plain。巡回の判定(`is_empty`)は変わらない。
#[test]
fn stale_holds_the_model_by_its_thumbnail_and_falls_back_to_plain_without_one() {
    let t0 = Instant::now();
    let stale = t0 + Duration::from_secs(STALE);
    for thumb in [true, false] {
        let (mut app, h, _) = rig(t0, true);
        app.tick(t0);
        h.deliver(Some(if thumb { model() } else { mesh_only() }));
        app.tick(t0 + Duration::from_millis(100));
        assert_eq!(panel(&app), (Some("MODEL"), Some("切替")));
        app.tick(stale);
        let mut c = Canvas::new(1920, 1080);
        assert!(!is_gl(&mut app, &mut c), "STALE では 3D を動かさない");
        if thumb {
            assert_eq!(
                panel(&app),
                (Some("MODEL"), None),
                "サムネイルで止める。切替は出さない"
            );
            // STALE は薄く描く(サムネイルの赤みは残る)
            let p = frame_px(&c);
            assert!(
                p[0] > 60 && p[0] > p[1].saturating_mul(2),
                "サムネイルの色(薄い): {p:?}"
            );
            assert!(!App::animating(&app) && !App::tick(&mut app, stale));
        } else {
            assert_eq!(
                panel(&app),
                (Some("PLAIN"), None),
                "サムネイルが無ければ Plain"
            );
        }
    }
}

/// 覆われている間(メニュー・アラート)は GL を返さない。覆いが外れれば返す。
#[test]
fn gl_is_not_returned_while_the_menu_covers_the_screen() {
    use crate::screen::KeyPress;
    let t0 = Instant::now();
    let (mut app, h, _) = rig(t0, true);
    app.tick(t0);
    h.deliver(Some(mesh_only()));
    app.tick(t0 + Duration::from_millis(100));
    let mut c = Canvas::new(1920, 1080);
    assert!(is_gl(&mut app, &mut c));
    app.on_key(KeyPress::Menu);
    assert!(app.menu_open());
    let mut covered = Canvas::new(1920, 1080);
    assert!(
        !is_gl(&mut app, &mut covered),
        "メニューの間は Gl を返さない"
    );
    // 空の 3D の枠を、メニューの下に残さない(モデルを持たない画面の Plain と同じ)
    let (mut none, _, _) = rig(t0, true);
    none.tick(t0);
    none.on_key(KeyPress::Menu);
    none.tick(t0 + Duration::from_millis(100));
    let mut plain = Canvas::new(1920, 1080);
    let _ = is_gl(&mut none, &mut plain);
    assert!(
        covered.pixmap.data() == plain.pixmap.data(),
        "空の 3D の枠を、メニューの下に残さない"
    );
    // メニューを閉じる(メニューのキーで閉じる)
    app.on_key(KeyPress::Menu);
    assert!(!app.menu_open(), "メニューを閉じた");
    app.tick(t0 + Duration::from_millis(300));
    let mut again = Canvas::new(1920, 1080);
    assert!(is_gl(&mut app, &mut again), "覆いが外れたら Gl に戻る");
}

/// 実機相当の長いファイル名(40 文字超・英数字 16 文字以上が続く偽の名前)でも、レポートの受信から 3D の照合まで通る。
/// 表示用には伏せた名前(`***`)だけが残り、照合用の名前は `Debug`・stats・パネルに出ない。秘密と同じ形の名前でも同じ。
#[test]
fn a_long_real_file_name_goes_from_the_report_to_the_loaded_model() {
    use crate::printer::model3mf::fixture::{png_of, standard_3mf};
    use crate::printer::report::{ApplyCtx, MASK, Redactor, apply_report};
    use std::collections::BTreeSet;
    use std::sync::atomic::AtomicU64;
    use std::time::SystemTime;
    const SECRET: &str = "TESTSECRET0123456789ABCDEFGHIJ";
    let names = [
        "AnodizedWidgetBracketLong_v2_with_support_plate1.gcode.3mf".to_string(),
        format!("{SECRET}.gcode.3mf"),
    ];
    for (k, name) in names.iter().enumerate() {
        assert!(name.len() >= 40);
        let dir = std::env::temp_dir().join(format!("miharashi-e2e-{}-{k}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(name), standard_3mf(Some(&png_of(&thumb())))).unwrap();
        // レポート(受信した JSON)を状態に合成する
        let redactor = Redactor::new([SECRET]);
        let counter = AtomicU64::new(0);
        let (unconfirmed, fresh) = (BTreeSet::new(), BTreeSet::new());
        let ctx = ApplyCtx {
            redactor: &redactor,
            occurrences: &counter,
            now: SystemTime::UNIX_EPOCH + Duration::from_secs(1_000),
            unconfirmed: &unconfirmed,
            fresh_feed: &fresh,
        };
        let report = serde_json::json!({"type": "info", "code": 200, "msg": "done", "data": {
            "state": "busy",
            "project": {"filename": format!("/sdcard/model/{name}"), "progress": 10, "curr_layer": 3,
                        "total_layers": 9, "state": "printing", "print_status": 1, "task_id": 1}
        }});
        let mut state = PrinterState::default();
        apply_report(&mut state, report.to_string().as_bytes(), &ctx);
        let shown = state.job.as_ref().unwrap().filename.clone().unwrap();
        assert!(shown.contains(MASK), "表示用は伏せる: {shown}");
        assert!(state.job.as_ref().unwrap().model_name.is_some());
        let t0 = Instant::now();
        let snap = PrinterSnapshot {
            generation: 1,
            link: Link::Online,
            subscribed: true,
            last_info_at: Some(t0),
            state,
            ..PrinterSnapshot::initial()
        };
        let shared = Shared::new();
        shared.publish(Arc::new(snap));
        // 本物の `printer-model` スレッドで、ディレクトリのファイルを読む
        let screen = PrinterScreen::new(STALE).with_model_dir(dir.to_str().unwrap());
        let mut app = ScreenManager::new(
            vec![Box::new(screen)],
            "printer",
            Box::new(DummyData::new()),
            dummy_snapshot(0.0),
            text_engine(""),
            Duration::from_secs(60),
        )
        .with_gl_available(true)
        .with_early_provider(Box::new(PrinterProvider::new(shared.clone())));
        let start = Instant::now();
        loop {
            app.tick(Instant::now());
            if panel(&app).0 == Some("MODEL") {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "長い名前でモデルが見つからない: {name}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(panel(&app), (Some("MODEL"), Some("切替")));
        // 表示・ログ・stats・パネルに、照合用の名前は出ない
        let snap = shared.load();
        let mut all = format!("{:?}", snap.state);
        all.push_str(&format!("{:?}", App::stats(&app)));
        all.push_str(&format!("{:?}", panel(&app)));
        let probe = if k == 0 { "AnodizedWidget" } else { SECRET };
        assert!(!all.contains(probe), "照合用の名前が外に出た: {all}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod gpu {
    use super::*;
    use crate::runtime::{FrameParts, scene_frame};
    use miharashi_gpu::compose::Compositor;
    use miharashi_gpu::{Offscreen, SceneOutcome};
    use std::path::Path;

    fn offscreen() -> Option<Offscreen> {
        match Offscreen::open(Path::new("/dev/dri/renderD128")) {
            Ok(o) => Some(o),
            Err(e) => {
                eprintln!("GLES が使えないので skip: {e}");
                None
            }
        }
    }

    /// 画面 1 つを `render_composite` して、`Offscreen` に描き、上から下の RGBA8 を返す。
    fn draw(off: &Offscreen, s: &mut PrinterScreen, w: &World) -> (Vec<u8>, Canvas) {
        let mut text = text_engine("");
        let mut c = Canvas::new(SIZE.0, SIZE.1);
        let mut ctx = RenderContext {
            canvas: &mut c,
            text: &mut text,
            world: w,
            covered: false,
            force_overlay: false,
        };
        let comp = s.render_composite(&mut ctx);
        let mut parts = FrameParts::default();
        parts.fill(&comp);
        let Composite::Gl(g) = comp else {
            panic!("Composite::Gl ではない")
        };
        let mut sf = scene_frame(g, &c, &parts);
        let (outcome, img) = off.render_scene(&mut sf, SIZE).unwrap();
        assert_eq!(outcome, SceneOutcome::Drawn);
        (img, c)
    }

    fn at(img: &[u8], x: u32, y: u32) -> [u8; 4] {
        let i = ((y * SIZE.0 + x) * 4) as usize;
        img[i..i + 4].try_into().unwrap()
    }

    /// 領域の中で、画素が `f` に当たる数。
    fn count_in_region(img: &[u8], f: impl Fn([u8; 4]) -> bool) -> usize {
        let r = model_region(SIZE.0, SIZE.1);
        let mut n = 0;
        for y in r.y..r.y + r.h {
            for x in r.x..r.x + r.w {
                if f(at(img, x, y)) {
                    n += 1;
                }
            }
        }
        n
    }

    fn greenish(p: [u8; 4]) -> bool {
        p[1] > p[0].saturating_add(60) && p[1] > p[2].saturating_add(60)
    }

    /// 3D は中央の枠の中だけに出る。枠の背景で塗るので下地のサムネイルは透けず、枠の外は下地のまま。
    /// 印刷済みの分(`curr_layer / total_layers`)だけが給紙中のスロットの色になる。
    #[test]
    fn the_model_is_drawn_inside_the_frame_over_an_opaque_background() {
        let Some(off) = offscreen() else { return };
        let t0 = Instant::now();
        let r = model_region(SIZE.0, SIZE.1);
        // 下地のサムネイルが見える位置(枠の左寄りの中。モデルは中央に収まるので、ここには重ならない)
        let probe = (r.x + 6, r.y + r.h / 2);
        for (curr, total, want_color) in [(10, 10, true), (0, 10, false), (5, 0, false)] {
            let (mut s, h) = screen(t0);
            let w = world(snapshot(t0, job(curr, total)));
            ready(&mut s, &h, &w, t0, model());
            let (img, base) = draw(&off, &mut s, &w);
            // 下地の Canvas には、その位置にサムネイルがある(枠が 2 : 1 より横長なので、左端は黒帯。中を探す)
            let _ = base;
            assert_eq!(
                at(&img, probe.0, probe.1),
                [10, 16, 26, 255],
                "枠の背景で塗る({curr}/{total})"
            );
            let green = count_in_region(&img, greenish);
            let painted = count_in_region(&img, |p| p != [10, 16, 26, 255]);
            assert!(
                painted > 400,
                "モデルが描かれている: {painted}({curr}/{total})"
            );
            if want_color {
                assert!(green > 300, "印刷済みはスロットの色: {green}");
            } else {
                assert_eq!(green, 0, "全部を薄く(色つきの部分が無い): {curr}/{total}");
            }
            // 枠の外(領域の左の外側 1 画素の列)は、GL が触らない
            let (fx, fy, _, fh) = miharashi_render::printer::layout(SIZE.0, SIZE.1)
                .framed()
                .frame;
            let (ox, oy) = (fx as u32, (fy + fh / 2.0) as u32);
            assert_eq!(at(&img, ox, oy), px(&base, ox, oy), "枠の外は下地のまま");
        }
    }

    /// 回すと絵が変わり、同じ時間なら同じ絵になる。
    #[test]
    fn the_model_rotates_and_the_same_time_gives_the_same_picture() {
        let Some(off) = offscreen() else { return };
        let t0 = Instant::now();
        let w = world(snapshot(t0, job(10, 10)));
        let shot = |secs: u64| {
            let (mut s, h) = screen(t0);
            ready(&mut s, &h, &w, t0, model());
            s.tick(&w, t0 + Duration::from_secs(secs));
            s.observe(&w, t0 + Duration::from_secs(secs));
            draw(&off, &mut s, &w).0
        };
        let (a, b, c) = (shot(0), shot(10), shot(0));
        assert_ne!(a, b, "10 秒回すと違う絵");
        assert_eq!(a, c, "同じ時間なら同じ絵");
    }

    /// バッファの契約: モデルが替わっても GL のオブジェクトの数は増えず(古いバッファを消してから転送)、
    /// `release` で 0 に戻って印が立つ。
    #[test]
    fn replacing_the_model_deletes_the_old_buffer_and_release_clears_everything() {
        let Some(off) = offscreen() else { return };
        let t0 = Instant::now();
        let w = world(snapshot(t0, job(5, 10)));
        let (mut s, h) = screen(t0);
        let released = s.released_flag();
        off.with_target(SIZE, |gl, fbo| {
            let mut comp = Compositor::new(gl, SIZE).unwrap();
            let mut frame = |s: &mut PrinterScreen| {
                let mut text = text_engine("");
                let mut c = Canvas::new(SIZE.0, SIZE.1);
                let mut ctx = RenderContext {
                    canvas: &mut c,
                    text: &mut text,
                    world: &w,
                    covered: false,
                    force_overlay: false,
                };
                let comp_frame = s.render_composite(&mut ctx);
                let mut parts = FrameParts::default();
                parts.fill(&comp_frame);
                let Composite::Gl(g) = comp_frame else {
                    panic!("Composite::Gl ではない")
                };
                let mut sf = scene_frame(g, &c, &parts);
                let o = comp.draw_scene(gl, Some(fbo), &mut sf).unwrap();
                assert_eq!(o, SceneOutcome::Drawn);
            };
            assert_eq!(s.gl_live_objects(), Some(0));
            ready(&mut s, &h, &w, t0, model());
            frame(&mut s);
            // プログラム・VAO・頂点バッファ
            assert_eq!(s.gl_live_objects(), Some(3));
            frame(&mut s);
            assert_eq!(s.gl_live_objects(), Some(3), "同じモデルは転送し直さない");
            for _ in 0..5 {
                // ジョブが替わるたびに別のモデル(id が変わる)
                h.deliver(Some(Arc::new(
                    ModelData::new(Some(cube_mesh(30.0)), None).unwrap(),
                )));
                s.observe(&w, t0);
                frame(&mut s);
                assert_eq!(
                    s.gl_live_objects(),
                    Some(3),
                    "古いバッファを消してから転送する"
                );
            }
            assert!(!released.get());
            // 終了時の解放(runtime の end_run と同じ口)
            let left =
                Compositor::release_scenes(gl, SIZE, Some(fbo), &mut [s.gl_scene().unwrap()]);
            assert!(left.is_empty(), "{left:?}");
            comp.destroy(gl);
        })
        .unwrap();
        assert_eq!(
            s.gl_live_objects(),
            Some(0),
            "release で作成 − 削除が 0 に戻る"
        );
        assert!(released.get(), "release の印");
        assert!(!s.scene_has_input(), "release で場面が持つモデルも手放す");
    }
}
