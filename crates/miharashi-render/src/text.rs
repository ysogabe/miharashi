use crate::Canvas;
use cosmic_text::fontdb;
use cosmic_text::{Attrs, Buffer, Color, Family, FontSystem, Metrics, Shaping, SwashCache, Weight};
use std::collections::{HashMap, VecDeque};

pub struct TextEngine {
    fonts: FontSystem,
    swash: SwashCache,
    family: String,
    weight: u16,
    /// 「文字を枠に収める」探索の結果(`cached_cut`)
    cuts: HashMap<CutKey, usize>,
    /// `cuts` に入れた順(古いものが先頭)。上限を超えたら先頭から 1 件ずつ追い出す。
    cut_order: VecDeque<CutKey>,
}

/// `cached_cut` のキー: (呼び分け、字の太さ、原文、文字の大きさ、幅)。
/// 太さは `with_weight` で後から変わり、同じ原文でも幅が変わるのでキーに含める
/// (フォントの種類は作ったあと変えられないので含めない)。
type CutKey = (u8, u16, String, u32, u32);

/// `cached_cut` が覚えておく件数の上限(超えたら古いものから 1 件ずつ追い出す)。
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
            cut_order: VecDeque::new(),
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
            cut_order: VecDeque::new(),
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

    /// 原文・文字の大きさ・幅・字の太さ(と呼び分けの `kind`)が同じ探索は、結果を覚えて測り直さない
    /// (1 秒ごとの再描画で、同じ文字列を一文字ずつ測り直さないため)。探索そのものは `compute`
    /// が素朴にやる。覚える件数は `CUT_CACHE_MAX` まで。超えたら古いものから 1 件ずつ追い出す。
    pub fn cached_cut(
        &mut self,
        kind: u8,
        text: &str,
        size: f32,
        max_w: f32,
        compute: impl FnOnce(&mut Self) -> usize,
    ) -> usize {
        let key = (
            kind,
            self.weight,
            text.to_string(),
            size.to_bits(),
            max_w.to_bits(),
        );
        if let Some(&n) = self.cuts.get(&key) {
            return n;
        }
        let n = compute(self);
        while self.cuts.len() >= CUT_CACHE_MAX {
            match self.cut_order.pop_front() {
                Some(old) => {
                    self.cuts.remove(&old);
                }
                None => break,
            }
        }
        self.cut_order.push_back(key.clone());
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

#[cfg(test)]
mod tests {
    use super::*;

    const FAMILY: &str = "Noto Sans CJK JP";

    /// 同じキーなら覚えた結果を返し(`compute` を呼ばない)、字の太さが変わると別のキーとして再計算する
    /// (フォントの字幅に依存しない: `compute` の呼び出し回数と戻り値で確かめる)。
    #[test]
    fn cached_cut_hits_on_the_same_key_and_recomputes_when_the_weight_changes() {
        let calls = std::cell::Cell::new(0);
        let cut = |t: &mut TextEngine, ret: usize| {
            t.cached_cut(1, "WWWW", 30.0, 120.0, |_| {
                calls.set(calls.get() + 1);
                ret
            })
        };
        let mut t = TextEngine::new(FAMILY);
        assert_eq!(cut(&mut t, 7), 7);
        assert_eq!(calls.get(), 1);
        // 同じキー: 覚えた 7 を返し、compute は呼ばれない(別の値を返す compute でも 7 のまま)
        assert_eq!(cut(&mut t, 9), 7);
        assert_eq!(calls.get(), 1);
        // 太さを変えると別のキー: 再計算して新しい値になる
        let mut bold = t.with_weight(700);
        assert_eq!(cut(&mut bold, 3), 3);
        assert_eq!(calls.get(), 2);
        assert_eq!(cut(&mut bold, 5), 3, "太字の結果も覚える");
        assert_eq!(calls.get(), 2);
    }

    /// 上限を超えても全部は捨てず、古いものから 1 件ずつ追い出す(新しいものは覚えたまま)。
    #[test]
    fn cached_cut_evicts_the_oldest_entries_one_at_a_time() {
        let mut t = TextEngine::new(FAMILY);
        let calls = std::cell::Cell::new(0);
        let cut = |t: &mut TextEngine, i: usize| {
            t.cached_cut(1, &format!("t{i}"), 20.0, 100.0, |_| {
                calls.set(calls.get() + 1);
                i
            })
        };
        for i in 0..CUT_CACHE_MAX {
            assert_eq!(cut(&mut t, i), i);
        }
        assert_eq!(calls.get(), CUT_CACHE_MAX);
        // 1 件足すと、いちばん古い 0 番だけが消える
        cut(&mut t, CUT_CACHE_MAX);
        assert_eq!(t.cuts.len(), CUT_CACHE_MAX);
        assert_eq!(calls.get(), CUT_CACHE_MAX + 1);
        for i in 1..=CUT_CACHE_MAX {
            assert_eq!(cut(&mut t, i), i);
        }
        assert_eq!(calls.get(), CUT_CACHE_MAX + 1, "残りは覚えたまま");
        cut(&mut t, 0);
        assert_eq!(calls.get(), CUT_CACHE_MAX + 2, "0 番は追い出されて再計算");
        assert_eq!(t.cuts.len(), CUT_CACHE_MAX);
        assert_eq!(t.cut_order.len(), CUT_CACHE_MAX);
    }
}
