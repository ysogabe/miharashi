//! ローカル LLM の画面(LOCAL LLM)。数 m 離れて読めるように、項目を絞って大きく描く。
//! 左に常駐モデルの行、右に GPU・使用中のモデル・最後に推論を確かめた時刻。操作は無い。
use crate::canvas::rgba;
use crate::status::{fit_left, fit_right};
use crate::{Canvas, TextEngine};

const FG: [u8; 4] = [225, 235, 245, 255];
const DIM: [u8; 4] = [140, 160, 180, 255];
const OK: [u8; 4] = [110, 215, 130, 255];
const WARN: [u8; 4] = [255, 170, 60, 255];
const CRIT: [u8; 4] = [255, 90, 80, 255];
const PAUSE: [u8; 4] = [120, 170, 255, 255];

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
    Dim,
}

impl Tone {
    fn color(self) -> [u8; 4] {
        match self {
            Tone::Ok => OK,
            Tone::Warn => WARN,
            Tone::Crit => CRIT,
            Tone::Paused => PAUSE,
            Tone::Dim => DIM,
        }
    }
}

/// 常駐モデル 1 行。
#[derive(Debug, Clone, PartialEq, Eq)]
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
}

/// 画面に出す内容。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LlmView {
    /// 値が古いときの知らせ
    pub stale: Option<String>,
    /// 取れないときの知らせ(Some なら他の項目は出さない)
    pub unavailable: Option<String>,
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
    rows(c, t, v, (PAD, top, left_w, body_h));
    side(c, t, v, (PAD + left_w + GAP, top, right_w, body_h));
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
        card(c, x, ry, w, rh);
        let col = r.tone.color();
        c.fill_rect(x, ry, 14.0, rh, rgba(col[0], col[1], col[2], 255));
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
        fit_right(
            c,
            t,
            &r.latency,
            right,
            ry + rh * 0.17,
            60.0 * k,
            latency_w,
            r.latency_tone.color(),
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
            ry + rh * 0.66,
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
        let col = if ratio >= 0.95 { WARN } else { PAUSE };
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
