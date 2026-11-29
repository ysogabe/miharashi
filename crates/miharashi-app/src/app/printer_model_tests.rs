//! プリンタ画面の 3D(Issue #105 T6。docs/printer/design.md「3D」、PRD の AC9 の GL に関わる部分)。
//! `ScreenManager` 越しに、GL が失敗したあとも下地(サムネイル)が出ること。GPU があれば(なければ skip)、本物の
//! `Compositor` で 3D を描いて、下地・色の境目・バッファの差し替えを確かめる。
use super::manager::ScreenManager;
use super::screens::printer::{PrinterScreen, model_region};
use super::text_engine;
use crate::data::{DummyData, dummy_snapshot};
use crate::printer::model3mf::{Bbox, LinkHandle, Mesh, ModelData, ModelLink};
use crate::printer::report::{AceBox, AceSlot, Drying, Job, PrinterState};
use crate::printer::{Link, PrinterProvider, PrinterSnapshot, Shared};
use crate::screen::{App, Composite, RenderContext, Screen, World};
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
    }
}
