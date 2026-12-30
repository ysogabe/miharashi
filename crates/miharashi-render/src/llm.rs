//! ローカル LLM の画面(LOCAL LLM)。数 m 離れて読めるように、項目を絞って大きく描く。
//! ふだんは左に常駐モデルの行、右に GPU・使用中のもの・最後に推論を確かめた時刻。操作は無い。
//! オンデマンドのモデルが動いている間は、それを左の大きなカードにして、常駐は下に小さく並べる。
//! 応答中・処理中のカードは全面を塗り、直近 60 秒の動きを棒グラフで出す。色だけに頼らず、必ず言葉も出す。
use crate::canvas::rgba;
use crate::status::{fit_left, fit_right};
use crate::{Canvas, TextEngine};

const FG: [u8; 4] = [225, 235, 245, 255];
const DIM: [u8; 4] = [140, 160, 180, 255];
const OK: [u8; 4] = [110, 215, 130, 255];
const WARN: [u8; 4] = [255, 170, 60, 255];
const CRIT: [u8; 4] = [255, 90, 80, 255];
/// GPU メモリの棒
const GAUGE: [u8; 4] = [120, 170, 255, 255];
/// 予定どおりの一時停止。警告に見えないように、目立たない色にする
const PAUSE: [u8; 4] = [128, 148, 178, 255];
/// 正常に待っている。動いているものより目立たせない
const IDLE: [u8; 4] = [128, 176, 146, 255];
const BUSY: [u8; 4] = [95, 205, 240, 255];

const HEAD: f32 = 72.0;
const FOOT: f32 = 64.0;
const PAD: f32 = 32.0;
const GAP: f32 = 20.0;
/// 常駐の行の上限(超えた分は「ほか N 件」)。
pub const MAX_ROWS: usize = 6;

/// 状態の色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Ok,
    Warn,
    Crit,
    Paused,
    /// 正常に待っている
    Idle,
    /// 使用率から見て動いている
    Busy,
    Dim,
}

/// カードの塗り方。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Lit {
    #[default]
    Off,
    /// 終わったばかり
    Recent,
    /// 処理中(使用率からの推定)
    Busy,
    /// 応答中(モデルのサーバー自身がそう言っている)
    Responding,
}

/// 直近 60 秒の動き。
#[derive(Debug, Clone, PartialEq)]
pub struct Graph {
    /// (値、動いていたか)。古い順で、最後が今。値の None は測れなかった秒
    pub bars: Vec<(Option<f32>, bool)>,
    pub max: f32,
    pub unit: String,
}

/// 動いているオンデマンドのモデル。
#[derive(Debug, Clone, PartialEq)]
pub struct Hero {
    pub name: String,
    pub state: String,
    pub tone: Tone,
    pub lit: Lit,
    /// 生成の速さ(トークン/秒)。応答中だけ
    pub speed: Option<String>,
    pub note: String,
    pub graph: Option<Graph>,
}

impl Tone {
    fn color(self) -> [u8; 4] {
        match self {
            Tone::Ok => OK,
            Tone::Warn => WARN,
            Tone::Crit => CRIT,
            Tone::Paused => PAUSE,
            Tone::Idle => IDLE,
            Tone::Busy => BUSY,
            Tone::Dim => DIM,
        }
    }
}

/// 常駐モデル 1 行。
#[derive(Debug, Clone, PartialEq)]
pub struct LlmRow {
    pub state: String,
    pub tone: Tone,
    /// 用途(音声・画像など)
    pub purpose: String,
    pub model: String,
    /// 直近の推論の時間("640 ms")。失敗は理由
    pub latency: String,
    pub latency_tone: Tone,
    /// "GPU" / "CPU" / 空
    pub device: String,
    pub lit: Lit,
    /// 予定どおり止めてある(目立たせない)
    pub quiet: bool,
    /// 「最後の動き 12 秒前」。活動が分からなければ空
    pub note: String,
    pub graph: Option<Graph>,
}

/// 画面に出す内容。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LlmView {
    /// 値が古いときの知らせ
    pub stale: Option<String>,
    /// 取れないときの知らせ(Some なら他の項目は出さない)
    pub unavailable: Option<String>,
    /// Some なら左の主役にして、常駐は下に小さく並べる
    pub hero: Option<Hero>,
    pub rows: Vec<LlmRow>,
    pub vram_used_mib: Option<u64>,
    pub vram_total_mib: Option<u64>,
    pub util_pct: Option<u64>,
    /// 右の中段の見出し("オンデマンド" / "GPU を使用中")
    pub use_title: String,
    pub use_main: String,
    pub use_sub: String,
    /// 最後に推論を確かめた時刻
    pub probe_time: String,
    pub date: String,
    pub time: String,
}

fn line() -> tiny_skia::Color {
    rgba(60, 80, 105, 255)
}

fn card(c: &mut Canvas, x: f32, y: f32, w: f32, h: f32) {
    c.fill_rect(x, y, w, h, rgba(16, 24, 36, 255));
    c.stroke_rect(x, y, w, h, 1.0, line());
}

fn gib(mib: Option<u64>) -> String {
    mib.map_or("--".into(), |m| format!("{:.1}", m as f32 / 1024.0))
}

pub fn llm_screen(c: &mut Canvas, t: &mut TextEngine, v: &LlmView) {
    let (w, h) = (c.width() as f32, c.height() as f32);
    c.clear(rgba(8, 12, 20, 255));
    t.draw(c, "LOCAL LLM", PAD, 16.0, 36.0, FG);
    t.draw_right(
        c,
        &format!("{}  {}", v.date, v.time),
        w - PAD,
        22.0,
        30.0,
        DIM,
    );
    if let Some(s) = &v.stale {
        let x = PAD + t.measure("LOCAL LLM", 36.0) + 40.0;
        let max = (w - x - 420.0).max(100.0);
        fit_left(c, t, s, x, 16.0, 40.0, max, WARN);
    }
    c.hline(0.0, HEAD, w, line());
    c.hline(0.0, h - FOOT, w, line());
    t.draw(
        c,
        "4/6: 画面の切替    0: メニュー",
        PAD,
        h - FOOT + 16.0,
        28.0,
        DIM,
    );

    if let Some(msg) = &v.unavailable {
        let big = "状態を取得できません";
        let bw = t.measure(big, 96.0);
        t.draw(c, big, (w - bw) / 2.0, h / 2.0 - 110.0, 96.0, WARN);
        let mw = t.measure(msg, 40.0);
        t.draw(c, msg, (w - mw) / 2.0, h / 2.0 + 40.0, 40.0, DIM);
        return;
    }

    let top = HEAD + 24.0;
    let body_h = h - FOOT - 24.0 - top;
    let right_w = (w * 0.32).max(360.0);
    let left_w = w - PAD * 2.0 - GAP - right_w;
    match &v.hero {
        Some(m) => {
            let hero_h = (body_h * 0.625).round();
            hero(c, t, m, (PAD, top, left_w, hero_h));
            let below = top + hero_h + GAP;
            cells(c, t, v, (PAD, below, left_w, body_h - hero_h - GAP));
        }
        None => rows(c, t, v, (PAD, top, left_w, body_h)),
    }
    side(c, t, v, (PAD + left_w + GAP, top, right_w, body_h));
}

/// カードの地の色。応答中・処理中は全面を塗る(明滅はさせない)。
fn fill(lit: Lit, quiet: bool) -> tiny_skia::Color {
    match lit {
        Lit::Responding => rgba(16, 72, 52, 255),
        Lit::Busy => rgba(16, 62, 82, 255),
        Lit::Recent => rgba(18, 42, 48, 255),
        Lit::Off if quiet => rgba(11, 16, 24, 255),
        Lit::Off => rgba(16, 24, 36, 255),
    }
}

/// 直近 60 秒の棒グラフ(右端が今)。測れなかった秒は空ける。値に出ない短い動きにも、低い棒を立てる。
fn bars(c: &mut Canvas, g: &Graph, (x, y, w, h): (f32, f32, f32, f32), col: [u8; 4]) {
    let step = w / g.bars.len().max(1) as f32;
    c.fill_rect(x, y + h, w, 2.0, rgba(90, 112, 136, 255));
    for (i, (value, active)) in g.bars.iter().enumerate() {
        let ratio = (value.unwrap_or(0.0) / g.max.max(1.0)).clamp(0.0, 1.0);
        let bh = if *active {
            (h * ratio).max(h * 0.10)
        } else {
            h * ratio
        };
        if bh >= 1.0 {
            let bx = x + i as f32 * step;
            c.fill_rect(
                bx,
                y + h - bh,
                (step * 0.72).max(1.0),
                bh,
                rgba(col[0], col[1], col[2], 255),
            );
        }
    }
}

/// 使っているモデルの大きなカード。
fn hero(c: &mut Canvas, t: &mut TextEngine, v: &Hero, (x, y, w, h): (f32, f32, f32, f32)) {
    // 1080p(高さ 560)で 1.0
    let k = (h / 560.0).clamp(0.4, 1.5);
    let col = v.tone.color();
    c.fill_rect(x, y, w, h, fill(v.lit, false));
    let on = v.lit != Lit::Off;
    let edge = if on { col } else { [60, 80, 105, 255] };
    c.stroke_rect(
        x,
        y,
        w,
        h,
        if on { 3.0 } else { 1.0 },
        rgba(edge[0], edge[1], edge[2], 255),
    );
    c.fill_rect(x, y, 18.0, h, rgba(col[0], col[1], col[2], 255));
    let left = x + 52.0;
    let right = x + w - 36.0;
    // 上の行: 左に名前、右に「最後の応答 …」や待ちの数
    let mut note_w = 0.0;
    if !v.note.is_empty() {
        note_w = fit_right(c, t, &v.note, right, y + 40.0 * k, 42.0 * k, w * 0.38, FG) + 40.0;
    }
    fit_left(
        c,
        t,
        &v.name,
        left,
        y + 22.0 * k,
        64.0 * k,
        right - left - note_w,
        FG,
    );
    // 速度は右、状態は左。速度の幅だけ状態を縮める
    let mut speed_w = 0.0;
    if let Some(s) = &v.speed {
        let unit = "トークン/秒";
        let uw = t.measure(unit, 36.0 * k);
        t.draw(c, unit, right - uw, y + 188.0 * k, 36.0 * k, FG);
        speed_w = uw
            + 16.0
            + fit_right(
                c,
                t,
                s,
                right - uw - 16.0,
                y + 122.0 * k,
                100.0 * k,
                w * 0.25,
                FG,
            )
            + 40.0;
    }
    fit_left(
        c,
        t,
        &v.state,
        left,
        y + 112.0 * k,
        124.0 * k,
        right - left - speed_w,
        col,
    );
    let Some(g) = &v.graph else { return };
    let gy = y + 282.0 * k;
    let gh = h - 282.0 * k - 58.0 * k;
    let gcol = if on { col } else { [120, 170, 150, 255] };
    bars(c, g, (left, gy, right - left, gh), gcol);
    let ly = gy + gh + 10.0 * k;
    t.draw(c, "60 秒前", left, ly, 28.0 * k, DIM);
    t.draw_right(c, "いま", right, ly, 28.0 * k, DIM);
    let scale = format!("上端 {:.0} {}", g.max, g.unit);
    let sw = t.measure(&scale, 28.0 * k);
    t.draw(c, &scale, (left + right - sw) / 2.0, ly, 28.0 * k, DIM);
}

/// 主役がいるときの常駐。2 列に小さく並べる。
fn cells(c: &mut Canvas, t: &mut TextEngine, v: &LlmView, (x, y, w, h): (f32, f32, f32, f32)) {
    let n = v.rows.len().min(MAX_ROWS);
    if n == 0 {
        return;
    }
    let lines = n.div_ceil(2) as f32;
    let cw = (w - GAP) / 2.0;
    let ch = (h - GAP * (lines - 1.0)) / lines;
    let k = (ch / 158.0).clamp(0.5, 1.2);
    for (i, r) in v.rows.iter().take(n).enumerate() {
        let cx = x + (i % 2) as f32 * (cw + GAP);
        let cy = y + (i / 2) as f32 * (ch + GAP);
        let col = r.tone.color();
        c.fill_rect(cx, cy, cw, ch, fill(r.lit, r.quiet));
        c.stroke_rect(cx, cy, cw, ch, 1.0, line());
        if !r.quiet {
            c.fill_rect(cx, cy, 10.0, ch, rgba(col[0], col[1], col[2], 255));
        }
        let inner = cw - 64.0;
        let name = if r.quiet { DIM } else { FG };
        fit_left(
            c,
            t,
            &r.purpose,
            cx + 36.0,
            cy + ch * 0.12,
            54.0 * k,
            inner * 0.44,
            name,
        );
        fit_right(
            c,
            t,
            &r.state,
            cx + cw - 28.0,
            cy + ch * 0.17,
            44.0 * k,
            inner * 0.52,
            col,
        );
        // 一時停止中のものはモデル名も活動も無いので、下の行は空く
        let sub = if r.note.is_empty() { &r.model } else { &r.note };
        if sub != "--" {
            fit_left(c, t, sub, cx + 36.0, cy + ch * 0.62, 32.0 * k, inner, DIM);
        }
    }
}

fn rows(c: &mut Canvas, t: &mut TextEngine, v: &LlmView, (x, y, w, h): (f32, f32, f32, f32)) {
    if v.rows.is_empty() {
        card(c, x, y, w, h);
        t.draw(c, "常駐モデルがありません", x + 40.0, y + 40.0, 56.0, DIM);
        return;
    }
    let n = v.rows.len().min(MAX_ROWS);
    let more = v.rows.len() - n;
    let h = if more > 0 { h - 48.0 } else { h };
    // 行が少なくても間延びしないように、4 行ぶんの高さを上限にする
    let slots = n.max(4) as f32;
    let rh = (h - GAP * (slots - 1.0)) / slots;
    // 行の高さに合わせて文字の大きさを決める(4 行・1080p で 1.0)
    let k = (rh / 221.0).clamp(0.5, 1.2);
    let state_w = w * 0.29;
    let latency_w = w * 0.27;
    let name_x = x + 36.0 + state_w;
    let name_w = w - 36.0 - state_w - latency_w - 48.0;
    for (i, r) in v.rows.iter().take(n).enumerate() {
        let ry = y + i as f32 * (rh + GAP);
        let col = r.tone.color();
        c.fill_rect(x, ry, w, rh, fill(r.lit, r.quiet));
        c.stroke_rect(x, ry, w, rh, 1.0, line());
        if !r.quiet {
            c.fill_rect(x, ry, 14.0, rh, rgba(col[0], col[1], col[2], 255));
        }
        let size = 66.0 * k;
        fit_left(
            c,
            t,
            &r.state,
            x + 40.0,
            ry + (rh - size * 1.3) / 2.0,
            size,
            state_w - 24.0,
            col,
        );
        fit_left(
            c,
            t,
            &r.purpose,
            name_x,
            ry + rh * 0.10,
            84.0 * k,
            name_w,
            FG,
        );
        let right = x + w - 28.0;
        let model_y = ry + rh * 0.66;
        if let Some(g) = &r.graph {
            // 右に動きのグラフ。確認の時間はモデル名の後ろに回す
            let gx = right - latency_w;
            let gcol = if r.lit == Lit::Off {
                [95, 150, 180, 255]
            } else {
                col
            };
            bars(c, g, (gx, ry + rh * 0.13, latency_w, rh * 0.44), gcol);
            fit_right(
                c,
                t,
                &r.note,
                right,
                ry + rh * 0.67,
                34.0 * k,
                latency_w,
                DIM,
            );
            let model = format!("{}  {} {}", r.model, r.device, r.latency);
            fit_left(
                c,
                t,
                model.trim_end(),
                name_x,
                model_y,
                36.0 * k,
                name_w,
                DIM,
            );
            continue;
        }
        let tone = r.latency_tone.color();
        fit_right(
            c,
            t,
            &r.latency,
            right,
            ry + rh * 0.17,
            60.0 * k,
            latency_w,
            tone,
        );
        fit_right(
            c,
            t,
            &r.device,
            right,
            ry + rh * 0.64,
            38.0 * k,
            latency_w,
            DIM,
        );
        // モデル名は長いので、右下の GPU / CPU の手前まで使う
        let dw = if r.device.is_empty() {
            0.0
        } else {
            t.measure(&r.device, 38.0 * k) + 24.0
        };
        fit_left(
            c,
            t,
            &r.model,
            name_x,
            model_y,
            36.0 * k,
            right - dw - name_x,
            DIM,
        );
    }
    if more > 0 {
        t.draw(c, &format!("ほか {more} 件"), x, y + h + 8.0, 32.0, DIM);
    }
}

fn side(c: &mut Canvas, t: &mut TextEngine, v: &LlmView, (x, y, w, h): (f32, f32, f32, f32)) {
    let inner = w - 56.0;
    let gpu_h = (h * 0.40).round();
    let probe_h = (h * 0.22).round();
    let use_h = h - gpu_h - probe_h - GAP * 2.0;

    // GPU: VRAM のバーと使用率
    card(c, x, y, w, gpu_h);
    t.draw(c, "GPU メモリ", x + 28.0, y + 18.0, 34.0, DIM);
    let vram = format!("{} / {} GB", gib(v.vram_used_mib), gib(v.vram_total_mib));
    fit_left(c, t, &vram, x + 28.0, y + 70.0, 68.0, inner, FG);
    let by = y + 176.0;
    c.fill_rect(x + 28.0, by, inner, 36.0, rgba(40, 54, 72, 255));
    if let (Some(u), Some(total)) = (v.vram_used_mib, v.vram_total_mib)
        && total > 0
    {
        let ratio = (u as f32 / total as f32).clamp(0.0, 1.0);
        let col = if ratio >= 0.95 { WARN } else { GAUGE };
        c.fill_rect(
            x + 28.0,
            by,
            inner * ratio,
            36.0,
            rgba(col[0], col[1], col[2], 255),
        );
    }
    let util = v
        .util_pct
        .map_or("使用率 --".into(), |u| format!("使用率 {u}%"));
    fit_left(c, t, &util, x + 28.0, by + 56.0, 52.0, inner, FG);

    // オンデマンドのモデル・lease の持ち主
    let uy = y + gpu_h + GAP;
    card(c, x, uy, w, use_h);
    t.draw(c, &v.use_title, x + 28.0, uy + 18.0, 34.0, DIM);
    fit_left(c, t, &v.use_main, x + 28.0, uy + 74.0, 60.0, inner, FG);
    fit_left(c, t, &v.use_sub, x + 28.0, uy + 160.0, 38.0, inner, PAUSE);

    let py = uy + use_h + GAP;
    card(c, x, py, w, probe_h);
    t.draw(c, "最後の推論の確認", x + 28.0, py + 18.0, 34.0, DIM);
    fit_left(c, t, &v.probe_time, x + 28.0, py + 76.0, 60.0, inner, FG);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shot(lit: Lit, tone: Tone) -> Canvas {
        let (mut c, mut t) = (Canvas::new(1920, 1080), TextEngine::new(""));
        let v = LlmView {
            hero: Some(Hero {
                name: "model".into(),
                state: "x".into(),
                tone,
                lit,
                speed: None,
                note: String::new(),
                graph: Some(Graph {
                    bars: vec![(None, false), (Some(0.0), true), (Some(900.0), true)],
                    max: 100.0,
                    unit: String::new(),
                }),
            }),
            ..LlmView::default()
        };
        llm_screen(&mut c, &mut t, &v);
        c
    }

    /// 応答中は、使っているモデルのカードの地の色が全面で変わる。
    #[test]
    fn the_card_in_use_is_filled_while_responding() {
        let at = |c: &Canvas| {
            let mut px = vec![0u8; 1920 * 1080 * 4];
            c.write_xrgb8888(&mut px, 1920 * 4);
            let i = (640 * 1920 + 1200) * 4;
            [px[i], px[i + 1], px[i + 2]]
        };
        let idle = at(&shot(Lit::Off, Tone::Idle));
        let busy = at(&shot(Lit::Responding, Tone::Ok));
        assert_eq!((idle, busy), ([36, 24, 16], [52, 72, 16]), "B, G, R");
    }
}
