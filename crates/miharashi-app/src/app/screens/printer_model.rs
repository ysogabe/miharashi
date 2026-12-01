//! プリンタ画面の 3D(`PrinterModelScene`。Issue #105 T6、設計は docs/printer/design.md「3D」の「描画」「GL の資源」)。
//!
//! 読み込みのスレッドが作った頂点(位置 + 面の法線)を、中央の枠に重ねて回す。`cut_z` より下は使用中のスロットの色
//! で不透明に、上は半透明の灰色で描く(印刷済みの高さの近似: モデルの高さ × 今の層 / 全層)。
//!
//! 描き方:
//! - 層(`GlTarget`)は透明から始まるので、まず枠の背景色で不透明に塗る(下地のサムネイルが透けて、回るモデルと
//!   二重にならない。GL が失敗したときは、画面が下地のサムネイルを出す)
//! - 2 パス: (0) `cut_z` 未満を不透明で深度を書いて描く (1) `cut_z` 以上を、深度を書かずに混ぜて描く。出力は
//!   premultiplied alpha。カリングはせず、両面を陰影する(鏡像の行列や巻きの揺れに強くする)
//! - 3MF は Z が上。モデルの中心を原点に置いて Z 軸のまわりに 60 秒で 1 周させ、少し上から見る
//!
//! GL の資源の契約: `ModelData.id` が変わったら、次の `draw` で古いバッファを消してから新しいものを転送する。
//! モデルが無くなると画面が `Composite::Gl` を返さなくなり `draw` は呼ばれないので、古いバッファは次のモデルの
//! 転送の前か、`release`(終了時・GL の失敗時)で消す。`release` は、画面が知れるよう `released` に印を立てる
//! (GL が失敗したあとは、manager が画面の GL を止める)。
use super::cube::{IDENTITY, Mat4, build_program, mul, perspective, rotate_x, translate_z};
use crate::printer::model3mf::ModelData;
use crate::screen::GlScene;
use glow::HasContext;
use miharashi_glscene::{GlTarget, ObjectCount};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

/// 1 周の秒数。
pub const REVOLUTION_SECS: f64 = 60.0;
/// 枠の背景色(`render/printer.rs` の `draw_frame` と同じ)。
pub const FRAME_BG: [u8; 3] = [10, 16, 26];
/// 色が分からないときの色(使用中のスロットが無い・色が届いていない)。
pub const DEFAULT_COLOR: [u8; 3] = [214, 90, 70];

/// 縦の視野角。
const FOVY: f32 = 36.0 * std::f32::consts::PI / 180.0;
/// 上から見下ろす角度。
const TILT: f32 = 24.0 * std::f32::consts::PI / 180.0;
/// カメラから中心までの距離を決めるときの余裕(囲む球がちょうど視野に収まる距離の何倍か)。
const DISTANCE_MARGIN: f32 = 1.04;

const VS: &str = "#version 300 es
layout(location = 0) in vec3 pos;
layout(location = 1) in vec3 nrm;
uniform mat4 mvp;
uniform mat4 rot;
uniform float z0;
out vec3 v_n;
out float v_z;
void main() {
    v_n = mat3(rot) * nrm;
    v_z = pos.z - z0;
    gl_Position = mvp * vec4(pos, 1.0);
}
";
const FS: &str = "#version 300 es
precision highp float;
in vec3 v_n;
in float v_z;
uniform float cut;
uniform int pass_no;
uniform vec3 color;
out vec4 o;
void main() {
    bool below = v_z < cut;
    if ((pass_no == 0) != below) discard;
    float d = abs(dot(normalize(v_n), normalize(vec3(0.35, 0.6, 0.7))));
    float l = 0.35 + 0.65 * d;
    if (pass_no == 0) {
        o = vec4(color * l, 1.0);
    } else {
        float a = 0.22;
        o = vec4(vec3(0.78, 0.82, 0.90) * l * a, a);
    }
}
";

fn translate(x: f32, y: f32, z: f32) -> Mat4 {
    let mut m = IDENTITY;
    (m[12], m[13], m[14]) = (x, y, z);
    m
}

fn rotate_z(a: f32) -> Mat4 {
    let (s, c) = a.sin_cos();
    let mut m = IDENTITY;
    (m[0], m[1], m[4], m[5]) = (c, s, -s, c);
    m
}

/// 描くたびに画面が渡す値。
#[derive(Clone)]
pub struct SceneInput {
    pub model: Arc<ModelData>,
    /// 回転の時間 [秒](画面が `REVOLUTION_SECS` で割った余りにして渡す)
    pub secs: f32,
    /// 印刷済みの割合 0〜1。`None`(全層が分からない)なら全部を薄く描く
    pub ratio: Option<f32>,
    /// 下の部分の色(使用中のスロット)
    pub color: [u8; 3],
}

/// 回転の時間 [秒] を、1 周の中の位置にする(長時間でも f32 の精度が落ちない)。
pub fn wrap_secs(secs: f64) -> f32 {
    secs.rem_euclid(REVOLUTION_SECS) as f32
}

/// 回転の時間から、Z 軸まわりの角度 [rad]。
pub fn angle_of(secs: f32) -> f32 {
    secs / REVOLUTION_SECS as f32 * std::f32::consts::TAU
}

/// モデルの高さの中の、色を変える境目(下端からの高さ)。`ratio` が `None` か 0 なら下端(= 全部を薄く)、
/// 1 以上なら最上面までを含める(最上面も「印刷済み」にするため、わずかに上へ出す)。
pub fn cut_height(height: f32, ratio: Option<f32>) -> f32 {
    let h = height.max(0.0);
    match ratio {
        None => 0.0,
        Some(r) if r >= 1.0 => h + h.max(1.0) * 1e-3,
        Some(r) => h * r.clamp(0.0, 1.0),
    }
}

/// 変換行列(`mvp`)と、法線用の回転(`rot`)。モデルの中心を原点に置いて回し、カメラはその正面。
pub fn matrices(model: &ModelData, secs: f32, aspect: f32) -> (Mat4, Mat4) {
    let c = model.bbox.center();
    let r = model.bbox.radius().max(1e-3);
    // 囲む球がどの角度でも縦の視野に収まる距離(球に接する視錐台)
    let dist = r / (FOVY / 2.0).sin() * DISTANCE_MARGIN;
    // Z 上 → 画面の上(X まわりに -90°)、さらに TILT だけ起こして上面を見せる
    let rot = mul(
        &rotate_x(-std::f32::consts::FRAC_PI_2 + TILT),
        &rotate_z(angle_of(secs)),
    );
    let view = mul(&translate_z(-dist), &rot);
    let proj = perspective(FOVY, aspect.max(1e-3), dist * 0.1, dist * 3.0 + r * 2.0);
    let mvp = mul(&mul(&proj, &view), &translate(-c[0], -c[1], -c[2]));
    (mvp, rot)
}

/// バッファの扱いの決まり(`ModelData.id` が変わったら古いものを消してから転送する)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upload {
    /// 同じモデル: そのまま使う
    Keep,
    /// 転送する。`delete_old` が真なら、先に古いバッファを消す
    Replace { delete_old: bool },
}

pub fn upload_plan(uploaded: Option<u64>, has_buffer: bool, wanted: u64) -> Upload {
    match uploaded {
        Some(id) if id == wanted => Upload::Keep,
        _ => Upload::Replace {
            delete_old: has_buffer,
        },
    }
}

struct Locs {
    mvp: Option<glow::UniformLocation>,
    rot: Option<glow::UniformLocation>,
    z0: Option<glow::UniformLocation>,
    cut: Option<glow::UniformLocation>,
    pass_no: Option<glow::UniformLocation>,
    color: Option<glow::UniformLocation>,
}

/// 画面が持つ 3D の場面。GL のオブジェクトは最初の `draw` で作り、`release` で消す。
pub struct PrinterModelScene {
    count: Rc<ObjectCount>,
    /// `release` が呼ばれた(GL が失敗した、または終了)。画面はこれを見て 3D を出すのをやめる
    released: Rc<Cell<bool>>,
    /// `draw` が成功した回数(画面が、前に返した `Composite::Gl` が実際に描かれたかを知るため)
    draws: Rc<Cell<u64>>,
    program: Option<glow::Program>,
    locs: Option<Locs>,
    vao: Option<glow::VertexArray>,
    vbo: Option<glow::Buffer>,
    /// いま `vbo` に入っているモデルの `id`
    uploaded: Option<u64>,
    vertex_count: i32,
    input: Option<SceneInput>,
}

impl PrinterModelScene {
    pub fn new(count: Rc<ObjectCount>, released: Rc<Cell<bool>>, draws: Rc<Cell<u64>>) -> Self {
        Self {
            count,
            released,
            draws,
            program: None,
            locs: None,
            vao: None,
            vbo: None,
            uploaded: None,
            vertex_count: 0,
            input: None,
        }
    }

    /// 入力を持っているか(試験用)。
    #[cfg(test)]
    pub fn has_input(&self) -> bool {
        self.input.is_some()
    }

    /// 次の `draw` の入力。
    pub fn set_input(&mut self, input: Option<SceneInput>) {
        self.input = input;
    }

    fn ensure(&mut self, gl: &glow::Context, model: &ModelData) -> Result<glow::Program, String> {
        let program = match self.program {
            Some(p) => p,
            None => {
                let p = build_program(gl, &self.count, VS, FS)?;
                self.program = Some(p);
                self.locs = Some(unsafe {
                    Locs {
                        mvp: gl.get_uniform_location(p, "mvp"),
                        rot: gl.get_uniform_location(p, "rot"),
                        z0: gl.get_uniform_location(p, "z0"),
                        cut: gl.get_uniform_location(p, "cut"),
                        pass_no: gl.get_uniform_location(p, "pass_no"),
                        color: gl.get_uniform_location(p, "color"),
                    }
                });
                p
            }
        };
        if self.vao.is_none() {
            self.vao = Some(self.count.create_vertex_array(gl)?);
        }
        match upload_plan(self.uploaded, self.vbo.is_some(), model.id) {
            Upload::Keep => {}
            Upload::Replace { delete_old } => {
                if delete_old && let Some(old) = self.vbo.take() {
                    self.count.delete_buffer(gl, old);
                }
                self.uploaded = None;
                let vbo = self.count.create_buffer(gl)?;
                self.vbo = Some(vbo);
                let vao = self.vao.ok_or("VAO が無い")?;
                // f32 の列をそのままバイト列として渡す(f32 に隙間は無く、u8 の整列は 1)
                let bytes = unsafe {
                    std::slice::from_raw_parts(
                        model.vertices.as_ptr().cast::<u8>(),
                        std::mem::size_of_val(model.vertices.as_slice()),
                    )
                };
                unsafe {
                    gl.bind_vertex_array(Some(vao));
                    gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
                    gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, bytes, glow::STATIC_DRAW);
                    gl.enable_vertex_attrib_array(0);
                    gl.vertex_attrib_pointer_f32(0, 3, glow::FLOAT, false, 24, 0);
                    gl.enable_vertex_attrib_array(1);
                    gl.vertex_attrib_pointer_f32(1, 3, glow::FLOAT, false, 24, 12);
                    gl.bind_vertex_array(None);
                    gl.bind_buffer(glow::ARRAY_BUFFER, None);
                }
                self.vertex_count = i32::try_from(model.vertices.len() / 6).unwrap_or(0);
                self.uploaded = Some(model.id);
            }
        }
        Ok(program)
    }
}

impl GlScene for PrinterModelScene {
    fn draw(&mut self, gl: &glow::Context, target: &GlTarget) -> Result<(), String> {
        // 枠の背景で不透明に塗る(層は透明から始まる)
        unsafe {
            gl.clear_color(
                f32::from(FRAME_BG[0]) / 255.0,
                f32::from(FRAME_BG[1]) / 255.0,
                f32::from(FRAME_BG[2]) / 255.0,
                1.0,
            );
            gl.clear(glow::COLOR_BUFFER_BIT);
        }
        let Some(input) = self.input.clone() else {
            return Ok(());
        };
        let model = input.model;
        if !model.has_3d() {
            return Ok(());
        }
        let program = self.ensure(gl, &model)?;
        let (Some(vao), Some(locs)) = (self.vao, self.locs.as_ref()) else {
            return Err("GL の資源が無い".into());
        };
        let (w, h) = target.size;
        let (mvp, rot) = matrices(&model, input.secs, w as f32 / h.max(1) as f32);
        let height = model.bbox.max[2] - model.bbox.min[2];
        let cut = cut_height(height, input.ratio);
        let color = input.color.map(|c| f32::from(c) / 255.0);
        unsafe {
            gl.use_program(Some(program));
            gl.uniform_matrix_4_f32_slice(locs.mvp.as_ref(), false, &mvp);
            gl.uniform_matrix_4_f32_slice(locs.rot.as_ref(), false, &rot);
            gl.uniform_1_f32(locs.z0.as_ref(), model.bbox.min[2]);
            gl.uniform_1_f32(locs.cut.as_ref(), cut);
            gl.uniform_3_f32(locs.color.as_ref(), color[0], color[1], color[2]);
            gl.enable(glow::DEPTH_TEST);
            gl.bind_vertex_array(Some(vao));
            // (0) 下: 不透明
            gl.uniform_1_i32(locs.pass_no.as_ref(), 0);
            gl.draw_arrays(glow::TRIANGLES, 0, self.vertex_count);
            // (1) 上: 半透明(深度は書かない)
            gl.enable(glow::BLEND);
            gl.blend_func(glow::ONE, glow::ONE_MINUS_SRC_ALPHA);
            gl.depth_mask(false);
            gl.uniform_1_i32(locs.pass_no.as_ref(), 1);
            gl.draw_arrays(glow::TRIANGLES, 0, self.vertex_count);
            gl.depth_mask(true);
            gl.disable(glow::BLEND);
            gl.bind_vertex_array(None);
            gl.use_program(None);
        }
        self.draws.set(self.draws.get().wrapping_add(1));
        Ok(())
    }

    fn release(&mut self, gl: &glow::Context) {
        if let Some(p) = self.program.take() {
            self.count.delete_program(gl, p);
        }
        if let Some(v) = self.vao.take() {
            self.count.delete_vertex_array(gl, v);
        }
        if let Some(b) = self.vbo.take() {
            self.count.delete_buffer(gl, b);
        }
        self.locs = None;
        self.uploaded = None;
        self.vertex_count = 0;
        // 場面が持つモデル(最大 22 MB)も手放す。GL が外れたあとは `draw` が呼ばれない
        self.input = None;
        self.released.set(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::printer::model3mf::{Bbox, Mesh};

    fn model(min: [f32; 3], max: [f32; 3]) -> ModelData {
        ModelData::new(
            Some(Mesh {
                vertices: vec![0.0; 18],
                bbox: Bbox { min, max },
                triangles: 1,
            }),
            None,
        )
        .unwrap()
    }

    fn apply(m: &Mat4, p: [f32; 3]) -> [f32; 4] {
        std::array::from_fn(|r| m[r] * p[0] + m[4 + r] * p[1] + m[8 + r] * p[2] + m[12 + r])
    }

    /// `cut_z` = 下端 + 高さ × clamp(層 / 全層)。全層が分からなければ全部を薄く、最後の層は最上面まで色つき。
    #[test]
    fn the_cut_height_follows_the_layer_ratio() {
        assert_eq!(
            cut_height(40.0, None),
            0.0,
            "total_layers = 0 なら全部を薄く"
        );
        assert_eq!(cut_height(40.0, Some(0.0)), 0.0);
        assert_eq!(cut_height(40.0, Some(0.25)), 10.0);
        assert_eq!(cut_height(40.0, Some(-1.0)), 0.0);
        assert!(cut_height(40.0, Some(1.0)) > 40.0, "最上面まで含める");
        assert!(cut_height(40.0, Some(7.0)) > 40.0);
        assert_eq!(cut_height(-5.0, Some(0.5)), 0.0);
        // 平らなモデル(高さ 0)でも、最後の層なら色つき側に入る
        assert!(cut_height(0.0, Some(1.0)) > 0.0);
    }

    /// 回転は 1 周 60 秒で、長い時間でも 1 周の中に収まる。
    #[test]
    fn the_rotation_period_is_sixty_seconds() {
        assert_eq!(wrap_secs(0.0), 0.0);
        assert!((wrap_secs(61.5) - 1.5).abs() < 1e-5);
        assert!((wrap_secs(60.0 * 1e6 + 3.0) - 3.0).abs() < 1e-3);
        assert!((angle_of(30.0) - std::f32::consts::PI).abs() < 1e-5);
        assert!((angle_of(60.0) - std::f32::consts::TAU).abs() < 1e-5);
    }

    /// モデルの中心は画面の中央に来て、Z(上)は画面の上になる。時間が同じなら同じ行列。
    #[test]
    fn the_model_is_centred_and_z_points_up_on_screen() {
        let m = model([100.0, 50.0, 0.0], [110.0, 60.0, 10.0]);
        let (mvp, _) = matrices(&m, 0.0, 2.0);
        let c = apply(&mvp, m.bbox.center());
        assert!(c[0].abs() < 1e-4 && c[1].abs() < 1e-4, "{c:?}");
        // 中心の上(Z + 3)は、画面の上(y が大きい)へ
        let top = apply(&mvp, [105.0, 55.0, 8.0]);
        let bottom = apply(&mvp, [105.0, 55.0, 2.0]);
        assert!(top[1] / top[3] > bottom[1] / bottom[3]);
        assert_eq!(matrices(&m, 12.0, 2.0), matrices(&m, 12.0, 2.0));
        // 1 周回ると元に戻る
        let (a, _) = matrices(&m, 3.0, 2.0);
        let (b, _) = matrices(&m, 3.0 + REVOLUTION_SECS as f32, 2.0);
        assert!(a.iter().zip(&b).all(|(x, y)| (x - y).abs() < 1e-3));
        // どの角度でも、モデルの角は画面(-1..1)に収まる(縦の視野)
        for secs in [0.0, 7.0, 15.0, 33.0, 52.0] {
            let (mvp, _) = matrices(&m, secs, 2.0);
            for x in [100.0, 110.0] {
                for y in [50.0, 60.0] {
                    for z in [0.0, 10.0] {
                        let p = apply(&mvp, [x, y, z]);
                        assert!(p[0].abs() <= p[3] && p[1].abs() <= p[3], "{secs} {p:?}");
                    }
                }
            }
        }
        // 点のような(大きさ 0 の)モデルでも行列は有限
        let dot = model([1.0; 3], [1.0; 3]);
        let (mvp, rot) = matrices(&dot, 1.0, 1.0);
        assert!(mvp.iter().chain(&rot).all(|v| v.is_finite()));
    }

    /// バッファの契約: `id` が変わったら古いものを消してから転送する。同じ id なら転送し直さない。
    #[test]
    fn the_upload_plan_replaces_the_buffer_only_when_the_id_changes() {
        assert_eq!(
            upload_plan(None, false, 1),
            Upload::Replace { delete_old: false }
        );
        assert_eq!(upload_plan(Some(1), true, 1), Upload::Keep);
        assert_eq!(
            upload_plan(Some(1), true, 2),
            Upload::Replace { delete_old: true }
        );
        // 転送が途中で失敗してバッファだけ残った(id は None): 消してから作り直す
        assert_eq!(
            upload_plan(None, true, 2),
            Upload::Replace { delete_old: true }
        );
    }
}
