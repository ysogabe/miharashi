use crate::Canvas;
use cosmic_text::fontdb;
use cosmic_text::{Attrs, Buffer, Color, Family, FontSystem, Metrics, Shaping, SwashCache, Weight};
use std::collections::HashMap;

pub struct TextEngine {
    fonts: FontSystem,
    swash: SwashCache,
    family: String,
    weight: u16,
    /// 「文字を枠に収める」探索の結果(`cached_cut`)
    cuts: HashMap<(u8, String, u32, u32), usize>,
}

/// `cached_cut` が覚えておく件数の上限(超えたら捨てて作り直す)。
const CUT_CACHE_MAX: usize = 512;

impl TextEngine {
    /// `family` は日本語対応フォント名(例: "Noto Sans CJK JP")。
    pub fn new(family: &str) -> Self {
        Self {
            fonts: FontSystem::new(),
            swash: SwashCache::new(),
            family: family.to_string(),
            weight: Weight::NORMAL.0,
            cuts: HashMap::new(),
        }
    }

    /// 字の太さ(400 = 標準、700 = 太字)。既定は標準。
    pub fn with_weight(mut self, weight: u16) -> Self {
        self.weight = weight;
        self
    }

    /// フォントファイルをヒープへ読み込んで使う。システムフォント(mmap)には依存しないので、
    /// ページキャッシュが破棄されても描画時間が揺れない。
    pub fn from_font_file(family: &str, path: &std::path::Path) -> std::io::Result<Self> {
        let mut db = fontdb::Database::new();
        db.load_font_data(std::fs::read(path)?);
        Ok(Self {
            fonts: FontSystem::new_with_locale_and_db("ja-JP".to_string(), db),
            swash: SwashCache::new(),
            family: family.to_string(),
            weight: Weight::NORMAL.0,
            cuts: HashMap::new(),
        })
    }

    fn buffer(&mut self, text: &str, size: f32) -> Buffer {
        let mut buf = Buffer::new(&mut self.fonts, Metrics::new(size, size * 1.3));
        buf.set_size(None, None);
        let attrs = Attrs::new()
            .family(Family::Name(&self.family))
            .weight(Weight(self.weight));
        buf.set_text(text, &attrs, Shaping::Advanced, None);
        buf.shape_until_scroll(&mut self.fonts, false);
        buf
    }

    pub fn measure(&mut self, text: &str, size: f32) -> f32 {
        let buf = self.buffer(text, size);
        buf.layout_runs().map(|r| r.line_w).fold(0.0, f32::max)
    }

    /// 原文・文字の大きさ・幅(と呼び分けの `kind`)が同じ探索は、結果を覚えて測り直さない
    /// (1 秒ごとの再描画で、同じ文字列を一文字ずつ測り直さないため)。探索そのものは `compute`
    /// が素朴にやる。フォントと太さはこの `TextEngine` で決まっているので、キーに含めなくてよい。
    pub fn cached_cut(
        &mut self,
        kind: u8,
        text: &str,
        size: f32,
        max_w: f32,
        compute: impl FnOnce(&mut Self) -> usize,
    ) -> usize {
        let key = (kind, text.to_string(), size.to_bits(), max_w.to_bits());
        if let Some(&n) = self.cuts.get(&key) {
            return n;
        }
        let n = compute(self);
        if self.cuts.len() >= CUT_CACHE_MAX {
            self.cuts.clear();
        }
        self.cuts.insert(key, n);
        n
    }

    /// (x, y) を左上として描画。color は straight RGBA。
    pub fn draw(
        &mut self,
        canvas: &mut Canvas,
        text: &str,
        x: f32,
        y: f32,
        size: f32,
        color: [u8; 4],
    ) {
        let mut buf = self.buffer(text, size);
        let c = Color::rgba(color[0], color[1], color[2], color[3]);
        let (x, y) = (x as i32, y as i32);
        buf.draw(
            &mut self.fonts,
            &mut self.swash,
            c,
            |gx, gy, gw, gh, col| {
                for dy in 0..gh as i32 {
                    for dx in 0..gw as i32 {
                        canvas.blend_pixel(
                            x + gx + dx,
                            y + gy + dy,
                            col.r(),
                            col.g(),
                            col.b(),
                            col.a(),
                        );
                    }
                }
            },
        );
    }

    pub fn draw_right(
        &mut self,
        canvas: &mut Canvas,
        text: &str,
        right: f32,
        y: f32,
        size: f32,
        color: [u8; 4],
    ) {
        let w = self.measure(text, size);
        self.draw(canvas, text, right - w, y, size, color);
    }
}
