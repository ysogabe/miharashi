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

    /// 幅 `max_w` に収まる「W」の数(1 文字ずつ測る素朴な探索)。
    fn fit(t: &mut TextEngine, text: &str, size: f32, max_w: f32) -> usize {
        let chars: Vec<char> = text.chars().collect();
        let mut n = 0;
        while n < chars.len() {
            let s: String = chars[..n + 1].iter().collect::<String>() + "…";
            if t.measure(&s, size) > max_w {
                break;
            }
            n += 1;
        }
        n
    }

    /// 通常の太さで覚えた結果が、`with_weight(700)` にした後に使い回されない(太字は広いので、
    /// 通常の結果のままだと指定の幅を超える)。
    #[test]
    fn cached_cut_does_not_reuse_a_result_across_weights() {
        let (text, size) = ("W".repeat(40), 30.0);
        let mut normal = TextEngine::new(FAMILY);
        let w700 = TextEngine::new(FAMILY)
            .with_weight(700)
            .measure("WWWWWWWWWW", size);
        let w400 = normal.measure("WWWWWWWWWW", size);
        assert!(w700 > w400 + 1.0, "太字の W は広い前提 {w700} {w400}");
        // 通常の太さでちょうど「W」8 個と「…」が入る幅(太字ではそれより少ない)
        let max_w = normal.measure(&format!("{}…", "W".repeat(8)), size) + 0.5;
        // 新しい太字の結果(基準)
        let mut fresh = TextEngine::new(FAMILY).with_weight(700);
        let want = fresh.cached_cut(1, &text, size, max_w, |t| fit(t, &text, size, max_w));
        // 通常で覚えてから太字に切り替える
        let regular = normal.cached_cut(1, &text, size, max_w, |t| fit(t, &text, size, max_w));
        assert!(regular > want, "通常のほうが多く入る {regular} {want}");
        let mut engine = normal.with_weight(700);
        let got = engine.cached_cut(1, &text, size, max_w, |t| fit(t, &text, size, max_w));
        assert_eq!(got, want);
        let s: String = text.chars().take(got).collect::<String>() + "…";
        assert!(engine.measure(&s, size) <= max_w);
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
