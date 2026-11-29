use std::path::Path;
use tiny_skia::{
    Color, FillRule, Paint, PathBuilder, Pixmap, PixmapPaint, Rect, Stroke, Transform,
};

/// premultiplied RGBA8、上から下、stride = width * 4。
pub struct Canvas {
    pub pixmap: Pixmap,
}

pub fn rgba(r: u8, g: u8, b: u8, a: u8) -> Color {
    Color::from_rgba8(r, g, b, a)
}

fn paint(color: Color) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(color);
    p.anti_alias = true;
    p
}

fn rings_path(rings: &[Vec<(f32, f32)>]) -> Option<tiny_skia::Path> {
    let mut pb = PathBuilder::new();
    for ring in rings.iter().filter(|r| r.len() >= 3) {
        pb.move_to(ring[0].0, ring[0].1);
        for p in &ring[1..] {
            pb.line_to(p.0, p.1);
        }
        pb.close();
    }
    pb.finish()
}

/// 角丸の長方形の輪郭。位置と大きさが有限でない・大きさが正でない・半径が `NaN` なら `None`(何も描かない)。
/// 半径が無限大なら、短い辺の半分までに抑える。
fn round_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    if !(x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite()) || r.is_nan() {
        return None;
    }
    if !(w > 0.0 && h > 0.0) {
        return None;
    }
    let r = r.clamp(0.0, w.min(h) / 2.0);
    // 円弧を 3 次ベジェで近似する係数
    let k = r * (1.0 - 0.552_284_8);
    let (x1, y1) = (x + w, y + h);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x1 - r, y);
    pb.cubic_to(x1 - k, y, x1, y + k, x1, y + r);
    pb.line_to(x1, y1 - r);
    pb.cubic_to(x1, y1 - k, x1 - k, y1, x1 - r, y1);
    pb.line_to(x + r, y1);
    pb.cubic_to(x + k, y1, x, y1 - k, x, y1 - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + k, x + k, y, x + r, y);
    pb.close();
    pb.finish()
}

impl Canvas {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            pixmap: Pixmap::new(width, height).expect("invalid canvas size"),
        }
    }

    pub fn width(&self) -> u32 {
        self.pixmap.width()
    }

    pub fn height(&self) -> u32 {
        self.pixmap.height()
    }

    pub fn clear(&mut self, color: Color) {
        self.pixmap.fill(color);
    }

    pub fn fill_rect(&mut self, x: f32, y: f32, w: f32, h: f32, color: Color) {
        if let Some(r) = Rect::from_xywh(x, y, w, h) {
            self.pixmap
                .fill_rect(r, &paint(color), Transform::identity(), None);
        }
    }

    pub fn stroke_rect(&mut self, x: f32, y: f32, w: f32, h: f32, width: f32, color: Color) {
        let mut pb = PathBuilder::new();
        if let Some(r) = Rect::from_xywh(x, y, w, h) {
            pb.push_rect(r);
        }
        if let Some(path) = pb.finish() {
            let stroke = Stroke {
                width,
                ..Stroke::default()
            };
            self.pixmap
                .stroke_path(&path, &paint(color), &stroke, Transform::identity(), None);
        }
    }

    pub fn hline(&mut self, x: f32, y: f32, w: f32, color: Color) {
        self.fill_rect(x, y, w, 1.0, color);
    }

    pub fn polyline(&mut self, points: &[(f32, f32)], width: f32, color: Color) {
        if points.len() < 2 {
            return;
        }
        let mut pb = PathBuilder::new();
        pb.move_to(points[0].0, points[0].1);
        for p in &points[1..] {
            pb.line_to(p.0, p.1);
        }
        if let Some(path) = pb.finish() {
            let stroke = Stroke {
                width,
                line_join: tiny_skia::LineJoin::Round,
                ..Stroke::default()
            };
            self.pixmap
                .stroke_path(&path, &paint(color), &stroke, Transform::identity(), None);
        }
    }

    /// 折れ線の下を塗りつぶす(グラフ用)。
    pub fn fill_under(&mut self, points: &[(f32, f32)], baseline: f32, color: Color) {
        if points.len() < 2 {
            return;
        }
        let mut pb = PathBuilder::new();
        pb.move_to(points[0].0, baseline);
        for p in points {
            pb.line_to(p.0, p.1);
        }
        pb.line_to(points[points.len() - 1].0, baseline);
        pb.close();
        if let Some(path) = pb.finish() {
            self.pixmap.fill_path(
                &path,
                &paint(color),
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }

    /// 複数のリングからなる多角形を塗る(穴は even-odd で抜く)。地図用。
    pub fn fill_rings(&mut self, rings: &[Vec<(f32, f32)>], color: Color) {
        if let Some(path) = rings_path(rings) {
            self.pixmap.fill_path(
                &path,
                &paint(color),
                FillRule::EvenOdd,
                Transform::identity(),
                None,
            );
        }
    }

    /// 複数のリングの輪郭を描く。
    pub fn stroke_rings(&mut self, rings: &[Vec<(f32, f32)>], width: f32, color: Color) {
        if let Some(path) = rings_path(rings) {
            let stroke = Stroke {
                width,
                line_join: tiny_skia::LineJoin::Round,
                ..Stroke::default()
            };
            self.pixmap
                .stroke_path(&path, &paint(color), &stroke, Transform::identity(), None);
        }
    }

    pub fn fill_circle(&mut self, x: f32, y: f32, r: f32, color: Color) {
        if let Some(path) = PathBuilder::from_circle(x, y, r) {
            self.pixmap.fill_path(
                &path,
                &paint(color),
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }

    pub fn stroke_circle(&mut self, x: f32, y: f32, r: f32, width: f32, color: Color) {
        if let Some(path) = PathBuilder::from_circle(x, y, r) {
            let stroke = Stroke {
                width,
                ..Stroke::default()
            };
            self.pixmap
                .stroke_path(&path, &paint(color), &stroke, Transform::identity(), None);
        }
    }

    /// 円弧の輪郭(線の両端は丸)。`start` は右(3 時の向き)を 0 とし、時計回りが正のラジアン。
    /// `sweep` は時計回りに進む角度(負なら反時計回り)。絶対値が一周(2π)以上なら円全体を描く。
    /// 進捗のリング用。中心・`r`・`width`・`start`・`sweep` が有限でないとき、`sweep` が 0 のとき、
    /// `r`・`width` が正でないときは、何も描かない(入口で決める)。
    #[allow(clippy::too_many_arguments)]
    pub fn stroke_arc(
        &mut self,
        cx: f32,
        cy: f32,
        r: f32,
        start: f32,
        sweep: f32,
        width: f32,
        color: Color,
    ) {
        if !(cx.is_finite()
            && cy.is_finite()
            && r.is_finite()
            && width.is_finite()
            && sweep.is_finite()
            && start.is_finite())
            || r <= 0.0
            || width <= 0.0
            || sweep == 0.0
        {
            return;
        }
        let full = std::f32::consts::TAU;
        let (sweep, closed) = if sweep.abs() >= full {
            (full.copysign(sweep), true)
        } else {
            (sweep, false)
        };
        // 弦の誤差が 0.1 画素以下になる刻み(最大 3°)
        let step = (2.0 * (1.0 - 0.1 / r.max(0.2)).clamp(-1.0, 1.0).acos()).clamp(0.01, 0.052);
        let n = ((sweep.abs() / step).ceil() as usize).max(1);
        let mut pb = PathBuilder::new();
        for i in 0..=n {
            let a = start + sweep * i as f32 / n as f32;
            let (x, y) = (cx + r * a.cos(), cy + r * a.sin());
            if i == 0 {
                pb.move_to(x, y);
            } else {
                pb.line_to(x, y);
            }
        }
        if closed {
            pb.close();
        }
        if let Some(path) = pb.finish() {
            let stroke = Stroke {
                width,
                line_cap: tiny_skia::LineCap::Round,
                line_join: tiny_skia::LineJoin::Round,
                ..Stroke::default()
            };
            self.pixmap
                .stroke_path(&path, &paint(color), &stroke, Transform::identity(), None);
        }
    }

    /// 角丸の長方形を塗る(左上 x,y、大きさ w,h、半径 r)。r は短い辺の半分までに抑える。
    pub fn fill_round_rect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, color: Color) {
        if let Some(path) = round_rect_path(x, y, w, h, r) {
            self.pixmap.fill_path(
                &path,
                &paint(color),
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
    }

    /// 他の Pixmap を (x, y) に合成する。
    pub fn draw_pixmap(&mut self, src: &Pixmap, x: i32, y: i32) {
        self.pixmap.draw_pixmap(
            x,
            y,
            src.as_ref(),
            &PixmapPaint::default(),
            Transform::identity(),
            None,
        );
    }

    /// 不透明度 `opacity`(0.0..=1.0)で他の Pixmap を合成する(クロスフェード用)。
    pub fn draw_pixmap_opacity(&mut self, src: &Pixmap, x: i32, y: i32, opacity: f32) {
        let paint = PixmapPaint {
            opacity: opacity.clamp(0.0, 1.0),
            ..PixmapPaint::default()
        };
        self.pixmap
            .draw_pixmap(x, y, src.as_ref(), &paint, Transform::identity(), None);
    }

    /// 1 画素を src-over で合成する(文字描画用)。color は straight RGBA。
    pub fn blend_pixel(&mut self, x: i32, y: i32, r: u8, g: u8, b: u8, a: u8) {
        if x < 0 || y < 0 || x >= self.width() as i32 || y >= self.height() as i32 || a == 0 {
            return;
        }
        let idx = (y as usize * self.width() as usize + x as usize) * 4;
        let data = self.pixmap.data_mut();
        let sa = a as u32;
        let inv = 255 - sa;
        let mul = |c: u8| (c as u32 * sa + 127) / 255;
        data[idx] = (mul(r) + (data[idx] as u32 * inv + 127) / 255) as u8;
        data[idx + 1] = (mul(g) + (data[idx + 1] as u32 * inv + 127) / 255) as u8;
        data[idx + 2] = (mul(b) + (data[idx + 2] as u32 * inv + 127) / 255) as u8;
        data[idx + 3] = (sa + (data[idx + 3] as u32 * inv + 127) / 255) as u8;
    }

    pub fn save_png(&self, path: &Path) -> Result<(), String> {
        self.pixmap.save_png(path).map_err(|e| e.to_string())
    }

    /// KMS 用: XRGB8888(メモリ上 B,G,R,X)へ変換して dst の各行(pitch バイト)へ書く。
    pub fn write_xrgb8888(&self, dst: &mut [u8], pitch: usize) {
        let w = self.width() as usize;
        for (y, row) in self.pixmap.data().chunks_exact(w * 4).enumerate() {
            let out = &mut dst[y * pitch..y * pitch + w * 4];
            for (s, d) in row
                .as_chunks::<4>()
                .0
                .iter()
                .zip(out.as_chunks_mut::<4>().0.iter_mut())
            {
                d.copy_from_slice(&[s[2], s[1], s[0], 0xff]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xrgb8888_swaps_to_bgrx_and_respects_pitch() {
        let mut c = Canvas::new(2, 2);
        c.clear(rgba(10, 20, 30, 255));
        let pitch = 16; // width*4 より大きい pitch でも行頭が崩れない
        let mut dst = vec![0u8; pitch * 2];
        c.write_xrgb8888(&mut dst, pitch);
        assert_eq!(&dst[0..4], &[30, 20, 10, 255]);
        assert_eq!(&dst[pitch..pitch + 4], &[30, 20, 10, 255]);
        assert_eq!(&dst[8..pitch], &[0; 8], "パディングは触らない");
    }

    fn px(c: &Canvas, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * c.width() + x) * 4) as usize;
        let d = c.pixmap.data();
        [d[i], d[i + 1], d[i + 2], d[i + 3]]
    }

    const BG: [u8; 4] = [0, 0, 0, 255];
    const RED: [u8; 4] = [255, 0, 0, 255];

    fn arc_canvas(start: f32, sweep: f32) -> Canvas {
        let mut c = Canvas::new(100, 100);
        c.clear(rgba(0, 0, 0, 255));
        c.stroke_arc(50.0, 50.0, 30.0, start, sweep, 8.0, rgba(255, 0, 0, 255));
        c
    }

    #[test]
    fn stroke_arc_draws_only_the_swept_part_clockwise_from_three_oclock() {
        use std::f32::consts::{FRAC_PI_2, PI};
        // 右(0)から時計回りに 90°: 画面では右 → 下
        let c = arc_canvas(0.0, FRAC_PI_2);
        assert_eq!(px(&c, 80, 50), RED, "始点(右)");
        assert_eq!(px(&c, 50, 80), RED, "終点(下)");
        assert_eq!(px(&c, 50, 20), BG, "掃いていない上");
        assert_eq!(px(&c, 20, 50), BG, "掃いていない左");
        assert_eq!(px(&c, 50, 50), BG, "中心は塗らない(輪郭だけ)");
        // 上(-π/2)から時計回りに半周: 右半分
        let c = arc_canvas(-FRAC_PI_2, PI);
        assert_eq!(px(&c, 50, 20), RED);
        assert_eq!(px(&c, 80, 50), RED);
        assert_eq!(px(&c, 50, 80), RED);
        assert_eq!(px(&c, 20, 50), BG);
    }

    #[test]
    fn stroke_arc_full_turn_and_degenerate_inputs() {
        use std::f32::consts::TAU;
        for sweep in [TAU, TAU * 3.0] {
            let c = arc_canvas(0.0, sweep);
            for (x, y) in [(80, 50), (50, 80), (20, 50), (50, 20)] {
                assert_eq!(px(&c, x, y), RED, "{sweep}");
            }
            assert_eq!(px(&c, 50, 50), BG);
        }
        // 負の掃引は反時計回り: 右 → 上
        let c = arc_canvas(0.0, -std::f32::consts::FRAC_PI_2);
        assert_eq!(px(&c, 50, 20), RED);
        assert_eq!(px(&c, 50, 80), BG);
        // 何も描かない・落ちない
        let blank = arc_canvas(0.0, 0.0);
        let mut cleared = Canvas::new(100, 100);
        cleared.clear(rgba(0, 0, 0, 255));
        assert_eq!(blank.pixmap.data(), cleared.pixmap.data());
        for (r, s, w) in [
            (0.0, 1.0, 8.0),
            (-5.0, 1.0, 8.0),
            (30.0, f32::NAN, 8.0),
            (30.0, f32::INFINITY, 8.0),
            (30.0, 1.0, 0.0),
            (f32::NAN, 1.0, 8.0),
            (f32::INFINITY, 1.0, 8.0),
            (30.0, 1.0, f32::INFINITY),
            (30.0, 1.0, f32::NAN),
        ] {
            let mut c = Canvas::new(100, 100);
            c.clear(rgba(0, 0, 0, 255));
            c.stroke_arc(50.0, 50.0, r, 0.0, s, w, rgba(255, 0, 0, 255));
            assert_eq!(c.pixmap.data(), cleared.pixmap.data(), "r={r} s={s} w={w}");
        }
        // 非有限の中心・始点も何も描かない
        for (cx, cy, start) in [
            (f32::NAN, 50.0, 0.0),
            (50.0, f32::INFINITY, 0.0),
            (f32::NEG_INFINITY, 50.0, 0.0),
            (50.0, 50.0, f32::NAN),
        ] {
            let mut c = Canvas::new(100, 100);
            c.clear(rgba(0, 0, 0, 255));
            c.stroke_arc(cx, cy, 30.0, start, 1.0, 8.0, rgba(255, 0, 0, 255));
            assert_eq!(c.pixmap.data(), cleared.pixmap.data(), "cx={cx} cy={cy}");
        }
    }

    #[test]
    fn fill_round_rect_rounds_the_corners_and_keeps_the_rest() {
        let mut c = Canvas::new(60, 40);
        c.clear(rgba(0, 0, 0, 255));
        c.fill_round_rect(10.0, 10.0, 40.0, 20.0, 8.0, rgba(255, 0, 0, 255));
        assert_eq!(px(&c, 30, 20), RED, "中央");
        assert_eq!(px(&c, 30, 10), RED, "上辺の中ほど");
        assert_eq!(px(&c, 10, 20), RED, "左辺の中ほど");
        assert_eq!(px(&c, 10, 10), BG, "左上の角は丸く抜ける");
        assert_eq!(px(&c, 49, 29), BG, "右下の角は丸く抜ける");
        assert_eq!(px(&c, 5, 20), BG, "外");
    }

    #[test]
    fn fill_round_rect_clamps_the_radius_and_ignores_empty_sizes() {
        let mut c = Canvas::new(40, 40);
        c.clear(rgba(0, 0, 0, 255));
        // 半径が短い辺の半分を超えても落ちず、カプセルになる
        c.fill_round_rect(5.0, 15.0, 30.0, 10.0, 100.0, rgba(255, 0, 0, 255));
        assert_eq!(px(&c, 20, 20), RED);
        assert_eq!(px(&c, 5, 15), BG);
        let before = c.pixmap.data().to_vec();
        for (w, h) in [
            (0.0, 10.0),
            (10.0, 0.0),
            (-3.0, 10.0),
            (f32::NAN, 10.0),
            (f32::INFINITY, 10.0),
        ] {
            c.fill_round_rect(0.0, 0.0, w, h, 4.0, rgba(0, 255, 0, 255));
        }
        // 位置が有限でない・半径が NaN も何も描かない
        c.fill_round_rect(f32::NAN, 0.0, 10.0, 10.0, 4.0, rgba(0, 255, 0, 255));
        c.fill_round_rect(0.0, f32::INFINITY, 10.0, 10.0, 4.0, rgba(0, 255, 0, 255));
        c.fill_round_rect(5.0, 5.0, 20.0, 20.0, f32::NAN, rgba(0, 255, 0, 255));
        assert_eq!(c.pixmap.data(), &before[..]);
        // 半径が無限大なら、短い辺の半分に抑えて描く
        let mut c = Canvas::new(40, 40);
        c.clear(rgba(0, 0, 0, 255));
        c.fill_round_rect(5.0, 15.0, 30.0, 10.0, f32::INFINITY, rgba(255, 0, 0, 255));
        assert_eq!(px(&c, 20, 20), RED);
        assert_eq!(px(&c, 5, 15), BG, "カプセルの角は抜ける");
    }
}
