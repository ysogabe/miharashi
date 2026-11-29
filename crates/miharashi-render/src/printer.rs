//! 3D プリンタの印刷状況画面(PRINTER)の描画(Issue #105、設計は docs/printer/design.md)。
//!
//! 3 カラム: 左 24%(進捗リング)・中央 46%(ジョブ・温度・グラフ、または映像/3D の枠)・右 30%(ACE)。
//! 描くのは `PrinterView` だけで、秘密・ホスト・時刻の型(`Instant` / `SystemTime`)は持たない。表示用の文字列
//! (終了予定・「n 分前」・発生時刻)は呼び出し側が整えて渡す。枠の計算は純粋な関数(`layout`)で、
//! 全画面のアラートと画面の中のカードは `printer_alert_card` を共有する。
use crate::alert::AlertView;
use crate::canvas::rgba;
use crate::chart::{self, Scale, TimedSeries};
use crate::photo_layout::scale;
use crate::status::{fit, fit_left, fit_right};
use crate::{Canvas, Pixmap, TextEngine};
use std::sync::Arc;
use tiny_skia::{FilterQuality, PixmapPaint, Transform};

/// 左上 x・y、幅 w・高さ h。
pub type Rect = (f32, f32, f32, f32);

const BG: [u8; 3] = [8, 12, 20];
const FG: [u8; 4] = [225, 235, 245, 255];
const DIM: [u8; 4] = [140, 160, 180, 255];
const ACCENT: [u8; 4] = [64, 200, 255, 255];
const WARN: [u8; 4] = [255, 170, 60, 255];
const CRIT: [u8; 4] = [255, 90, 80, 255];
const OK: [u8; 4] = [120, 220, 130, 255];
const GREY: [u8; 4] = [150, 160, 175, 255];
const NOZZLE_COLOR: [u8; 4] = [255, 170, 60, 255];
const BED_COLOR: [u8; 4] = [255, 110, 170, 255];
const PINK_TEXT: [u8; 4] = [255, 225, 225, 255];

/// エラーの原文を描くときに切る文字数(`report.rs` で掃除した 200 文字の、さらに短い表示用)。
pub const MESSAGE_CHARS: usize = 120;
/// 温度グラフの題名(worker が 10 秒ごとに残す 180 点 = 30 分)。
pub const CHART_TITLE: &str = "温度 30分";
/// 温度グラフの横軸の長さ(秒)。右端が今、左端が 30 分前。
pub const CHART_WINDOW_SECS: f32 = 1800.0;
/// 温度の点の間がこれを超えて空いたら、そこで線を切る(worker の取得の間隔は 10 秒。その数倍)。
pub const CHART_GAP_SECS: f32 = 40.0;

// ---- 描くもの ----

/// ジョブの終わり方。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobResult {
    Finished,
    Stopped,
    Failed,
}

impl JobResult {
    fn label(self) -> &'static str {
        match self {
            Self::Finished => "完了",
            Self::Stopped => "停止",
            Self::Failed => "失敗",
        }
    }

    fn color(self) -> [u8; 4] {
        match self {
            Self::Finished => OK,
            Self::Stopped => WARN,
            Self::Failed => CRIT,
        }
    }
}

/// 1 つのジョブの表示用の値(現在のジョブも前回のジョブも同じ形)。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct JobView {
    /// 掃除したあとのファイル名(長くてよい。描くときに枠へ収める)
    pub name: String,
    pub progress: Option<u8>,
    pub layer: Option<u32>,
    pub total_layers: Option<u32>,
    pub remain_min: Option<u32>,
    /// かかった時間(分)
    pub elapsed_min: Option<u32>,
    /// 終了予定の時刻("14:32")。呼び出し側が壁時計から作る
    pub eta: Option<String>,
    pub paused: bool,
    /// 再開の途中(`paused` も立てる。表示は一時停止に準じ、文言だけ「再開中」)
    pub resuming: bool,
    /// 終わっているジョブだけ
    pub result: Option<JobResult>,
    /// 今の状態の文言と色の種類(予熱中・自動レベリング中・印刷中など)。呼び出し側が 1 か所で決める。
    /// `None` なら `paused`・`resuming` から決める(再開中・一時停止中・印刷中)
    pub stage: Option<StageView>,
}

/// 今の状態の表示(日本語の文言と、色の種類)。
#[derive(Debug, Clone, PartialEq)]
pub struct StageView {
    pub label: String,
    pub tone: StageTone,
}

/// 状態の色の種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StageTone {
    /// 印刷中(今の進捗の色)
    #[default]
    Printing,
    /// 準備中(予熱・自動レベリング)
    Preparing,
    /// 一時停止・再開
    Paused,
    Done,
    Stopped,
    Failed,
    /// 待機中
    Idle,
}

impl StageTone {
    fn color(self) -> [u8; 4] {
        match self {
            Self::Printing => ACCENT,
            Self::Preparing | Self::Paused | Self::Stopped => WARN,
            Self::Done => OK,
            Self::Failed => CRIT,
            Self::Idle => GREY,
        }
    }
}

/// 状態の文言と色の種類。左のカラム・中央の状態の行・帯が同じ値を使う。
fn stage_of(j: &JobView) -> (String, StageTone) {
    match &j.stage {
        Some(s) => (s.label.clone(), s.tone),
        None if j.resuming => ("再開中".to_string(), StageTone::Paused),
        None if j.paused => ("一時停止中".to_string(), StageTone::Paused),
        None => ("印刷中".to_string(), StageTone::Printing),
    }
}

/// 状態の文字の色。確かめられたエラーがある間は(つながっていれば)赤。
fn stage_color(v: &PrinterView, tone: StageTone) -> [u8; 4] {
    let errored = matches!(v.freshness, Freshness::Live)
        && v.error.as_ref().is_some_and(|e| e.card.confirmed);
    if errored { CRIT } else { tone.color() }
}

/// 中央に出す今の状態(文言と色)。印刷中は今のジョブの状態、待機中は「待機中」。ほかは出さない。
fn center_stage(v: &PrinterView) -> Option<(String, [u8; 4])> {
    match &v.phase {
        Phase::Printing(j) => {
            let (label, tone) = stage_of(j);
            Some((label, stage_color(v, tone)))
        }
        Phase::Idle { .. } => Some(("待機中".to_string(), stage_color(v, StageTone::Idle))),
        _ => None,
    }
}

/// 状態の表の「状態」の列。
#[derive(Debug, Clone, PartialEq)]
pub enum Phase {
    /// 未取得(起動直後・まだ一度も `info` を受けていない)。初回の失敗なら種類を持つ
    Connecting { failure: Option<String> },
    /// つながったが最初の `info` を待っている
    WaitingInfo,
    /// 印刷中(最後に取れたジョブ。STALE・切断でもこの形で薄く出す)
    Printing(JobView),
    /// 待機中(前回のジョブ)
    Idle { last: Option<JobView> },
}

/// 値の鮮度とつながり。`Phase::Printing` / `Phase::Idle` のときだけ意味を持つ。
#[derive(Debug, Clone, PartialEq)]
pub enum Freshness {
    Live,
    /// `Online` のまま最後の `info` から `stale_secs` たった。`secs` は最後の `info` からの経過(秒)
    Stale {
        secs: u32,
    },
    /// 切断(一度取れたあと)。`reason` は `LinkError` の種類名、`last_seen` は最後に取れた時刻("12:00")
    Offline {
        reason: String,
        last_seen: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TempView {
    pub current: Option<i32>,
    pub target: Option<i32>,
}

/// 温度の点 1 つ。時刻は「描く時刻から何秒前か」で持つ(`Instant` は持たない)。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TempPoint {
    pub ago_secs: f32,
    pub value: f32,
}

/// 温度の系列(古い順 = `ago_secs` が大きい順)。欠けた点は呼び出し側が直前の値で埋める。
/// 描くときは `CHART_WINDOW_SECS` の外の点と有限でない点(`NaN` が来ても落ちない)を捨て、
/// `CHART_GAP_SECS` を超えて空いた所で線を切る。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TempSeries {
    pub nozzle: Vec<TempPoint>,
    pub bed: Vec<TempPoint>,
}

/// スロットの状態(実機の `status`: 4 = 切れた、7 = 空(抜いた)。ほかは通常として材質・色を出す)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SlotState {
    #[default]
    Normal,
    /// フィラメントが切れた(`status` 4)
    Runout,
    /// 空(`status` 7。抜いた直後は材質が空・色が 0,0,0 で届く)
    Empty,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SlotView {
    /// 表示用の番号(1 始まり)
    pub number: u8,
    pub material: Option<String>,
    pub color: Option<[u8; 3]>,
    /// 給紙中
    pub loaded: bool,
    /// 切れた・空は、材質・色より先に出す
    pub state: SlotState,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AceView {
    /// 上から順に最大 4 つ
    pub slots: Vec<SlotView>,
    pub temp: Option<i32>,
    /// 乾燥中のときの残り(分)
    pub drying_remain_min: Option<u32>,
}

/// エラーの元(見出しの日本語を決める)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrinterAlertKind {
    Printer,
    Ace,
    JobFailed,
    /// `print` の code 10107(実機のフィラメント切れ)
    FilamentRunout,
}

impl PrinterAlertKind {
    pub fn heading(self) -> &'static str {
        match self {
            Self::Printer => "プリンタのエラー",
            Self::Ace => "ACE のエラー",
            Self::JobFailed => "印刷に失敗しました",
            Self::FilamentRunout => "フィラメント切れ",
        }
    }
}

/// エラーのカードに出す内容(全画面のアラートと画面の中のカードで同じ)。
#[derive(Debug, Clone, PartialEq)]
pub struct PrinterAlertView {
    pub kind: PrinterAlertKind,
    pub code: i64,
    /// プリンタの原文(掃除して伏せたもの。描くときにさらに `MESSAGE_CHARS` 文字で切る)
    pub message: String,
    /// 発生時刻("12:00")
    pub time: String,
    /// そのときのジョブ
    pub filename: Option<String>,
    pub progress: Option<u8>,
    pub layer: Option<u32>,
    pub total_layers: Option<u32>,
    pub nozzle: Option<i32>,
    pub bed: Option<i32>,
    /// 確かめられているか。false(切断中の「未確認」)なら灰色で出す
    pub confirmed: bool,
}

/// 画面の中のエラー。
#[derive(Debug, Clone, PartialEq)]
pub struct ErrorView {
    pub card: PrinterAlertView,
    /// 上端の赤い帯に畳んでいる
    pub folded: bool,
}

/// 映像・3D の枠の中身。
#[derive(Debug, Clone, PartialEq)]
pub enum FrameContent {
    /// 呼び出し側が渡す画像(サムネイルや映像のフレーム)。枠に収まるよう縦横比を保って拡縮する
    Image(Arc<Pixmap>),
    /// 画像が無いときの文言(「カメラに接続しています」など)
    Message(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct FrameView {
    /// 枠の隅に出す名前("カメラ" / "3D")
    pub label: String,
    pub content: FrameContent,
}

/// 中央の表示。`Framed` は印刷中のときだけ使う(それ以外は `Plain`)。
#[derive(Debug, Clone, PartialEq, Default)]
pub enum CenterView {
    #[default]
    Plain,
    Framed(FrameView),
}

#[derive(Debug, Clone, PartialEq)]
pub struct PrinterView {
    pub phase: Phase,
    pub freshness: Freshness,
    /// 右上の日付と時刻("2026/01/01 (木)  12:00")
    pub clock: String,
    pub model_name: Option<String>,
    pub nozzle: TempView,
    pub bed: TempView,
    pub temps: TempSeries,
    pub ace: Option<AceView>,
    pub error: Option<ErrorView>,
    pub center: CenterView,
}

impl PrinterView {
    /// 値を持たない view(起動直後の「接続中」)。
    pub fn connecting() -> Self {
        Self {
            phase: Phase::Connecting { failure: None },
            freshness: Freshness::Live,
            clock: String::new(),
            model_name: None,
            nozzle: TempView::default(),
            bed: TempView::default(),
            temps: TempSeries::default(),
            ace: None,
            error: None,
            center: CenterView::Plain,
        }
    }

    /// STALE か切断で、最後の値を薄く描く。
    fn dimmed(&self) -> bool {
        matches!(self.phase, Phase::Printing(_) | Phase::Idle { .. })
            && !matches!(self.freshness, Freshness::Live)
    }
}

// ---- 枠の計算(純粋) ----

/// 3 カラムとヘッダの領域。`k` は高さ 1080 を 1.0 とした倍率(幅は含まない。幅は各領域から割る)。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PrinterLayout {
    pub k: f32,
    pub canvas: (f32, f32),
    pub header: Rect,
    pub left: Rect,
    pub center: Rect,
    pub right: Rect,
}

/// 中央が `Plain` のときの部品。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlainCenter {
    pub job: Rect,
    pub tiles: [Rect; 2],
    /// 今の状態を大きく出す 1 行(温度のタイルの下)
    pub state: Rect,
    pub chart: Rect,
}

/// 中央が `Framed`(カメラ・3D)のときの部品。`frame` は上 62%。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FramedCenter {
    pub frame: Rect,
    pub band: Rect,
    pub chart: Rect,
}

/// 右カラム(ACE)の部品。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AceLayout {
    pub head: Rect,
    pub rows: [Rect; 4],
}

const HEAD: f32 = 72.0;
/// 中央の「今の状態」の行の高さ(高さ 1080 のとき)
const STATE_ROW_H: f32 = 92.0;
/// 枠の下の帯の高さ(高さ 1080 のとき。ジョブ名と今の状態の 2 行が入る)
const BAND_H: f32 = 116.0;
const PAD: f32 = 32.0;
const GAP: f32 = 20.0;
/// 中央の枠(映像・3D)が本体の高さに占める割合。
pub const FRAME_RATIO: f32 = 0.62;

/// `w`×`h` の画面の領域を決める。幅は左 24%・中央 46%・右 30%、高さは `scale(h)` で合わせる。
pub fn layout(w: u32, h: u32) -> PrinterLayout {
    let k = scale(h);
    let (fw, fh) = (w as f32, h as f32);
    let (pad, gap) = (PAD * k, GAP * k);
    let top = HEAD * k + 24.0 * k;
    let bottom = fh - 32.0 * k;
    let avail = (fw - 2.0 * pad - 2.0 * gap).max(0.0);
    let (lw, cw) = (avail * 0.24, avail * 0.46);
    let rw = avail - lw - cw;
    let body_h = (bottom - top).max(0.0);
    PrinterLayout {
        k,
        canvas: (fw, fh),
        header: (0.0, 0.0, fw, HEAD * k),
        left: (pad, top, lw, body_h),
        center: (pad + lw + gap, top, cw, body_h),
        right: (pad + lw + gap + cw + gap, top, rw, body_h),
    }
}

impl PrinterLayout {
    /// 中央の文字の倍率(中央の幅が 2560×1080 の幅より狭いと縮める。下限 0.78)。
    pub fn center_scale(&self) -> f32 {
        col_scale(self.center.2, 1130.0)
    }

    pub fn plain(&self) -> PlainCenter {
        let (x, y, w, h) = self.center;
        let (gap, k) = (GAP * self.k, self.k);
        let job_h = 172.0 * k;
        let tile_h = 160.0 * k;
        let state_h = STATE_ROW_H * k;
        let tw = (w - gap) / 2.0;
        let ty = y + job_h + gap;
        let sy = ty + tile_h + gap;
        let cy = sy + state_h + gap;
        PlainCenter {
            job: (x, y, w, job_h),
            tiles: [(x, ty, tw, tile_h), (x + tw + gap, ty, tw, tile_h)],
            state: (x, sy, w, state_h),
            chart: (x, cy, w, (y + h - cy).max(0.0)),
        }
    }

    pub fn framed(&self) -> FramedCenter {
        let (x, y, w, h) = self.center;
        let (gap, k) = (GAP * self.k, self.k);
        let frame_h = h * FRAME_RATIO;
        let band_y = y + frame_h + gap;
        let band_h = BAND_H * k;
        let cy = band_y + band_h + gap;
        FramedCenter {
            frame: (x, y, w, frame_h),
            band: (x, band_y, w, band_h),
            chart: (x, cy, w, (y + h - cy).max(0.0)),
        }
    }

    pub fn ace(&self) -> AceLayout {
        let (x, y, w, h) = self.right;
        let head_h = 96.0 * self.k;
        let row_h = ((h - head_h) / 4.0).max(0.0);
        AceLayout {
            head: (x, y, w, head_h),
            rows: [0.0, 1.0, 2.0, 3.0].map(|i| (x, y + head_h + row_h * i, w, row_h)),
        }
    }

    /// 画面の中のエラーのカード(温度のタイルの高さから下。上のジョブのカードの場所は切断の案内に空ける)。
    pub fn card(&self) -> Rect {
        let (x, y, w, h) = self.center;
        // ジョブのカード(172)と余白(20)の下から、カラムの下端まで
        let top = 192.0 * self.k;
        (x, y + top, w, (h - top).max(0.0))
    }

    /// 切断の案内(中央のカラムの上)。
    fn offline_panel(&self) -> Rect {
        let (x, y, w, h) = self.center;
        (x, y, w, h * 0.18)
    }
}

fn col_scale(width: f32, reference: f32) -> f32 {
    (width / reference).clamp(0.78, 1.0)
}

/// 全画面のアラートのカードの領域。
pub fn alert_card_rect(w: u32, h: u32) -> Rect {
    let (fw, fh) = (w as f32, h as f32);
    let cw = (fw * 0.6).min(fh * 1.5);
    let ch = fh * 0.72;
    ((fw - cw) / 2.0, (fh - ch) / 2.0 - 12.0 * scale(h), cw, ch)
}

// ---- 文字を枠に収める(純粋) ----

/// `0..=max` のうち、`fits(n)` が真になる最大の `n`(上から順に確かめる。`fits(0)` は呼ばずに真と
/// みなす)。`n` が増えても幅が増えるとは限らない(アラビア文字の `ل` + `ا` は合字で縮む)ので、
/// 二分探索にはしない。測り直しは `TextEngine::cached_cut` で避ける。
pub fn largest_fit(max: usize, mut fits: impl FnMut(usize) -> bool) -> usize {
    (1..=max).rev().find(|&n| fits(n)).unwrap_or(0)
}

/// 先頭から `fits(1)`, `fits(2)`, … と確かめ、最初に外れる手前までの `n`(`max` まで)。
fn leading_fit(max: usize, mut fits: impl FnMut(usize) -> bool) -> usize {
    let mut n = 0;
    while n < max && fits(n + 1) {
        n += 1;
    }
    n
}

const CUT_ELLIPSIS: u8 = 1;
const CUT_LINE: u8 = 2;

/// 幅 `max_w` に収まるまで、末尾を「…」で切る(文字の大きさは変えない)。
pub fn ellipsize(t: &mut TextEngine, text: &str, size: f32, max_w: f32) -> String {
    if t.measure(text, size) <= max_w {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let n = ellipsis_len(t, &chars, size, max_w);
    chars[..n].iter().collect::<String>() + "…"
}

/// 末尾を「…」に替えて収まる最大の文字数(全文は収まらない前提)。`status::fit` と共通。
pub(crate) fn ellipsis_len(t: &mut TextEngine, chars: &[char], size: f32, max_w: f32) -> usize {
    let text: String = chars.iter().collect();
    t.cached_cut(CUT_ELLIPSIS, &text, size, max_w, |t| {
        largest_fit(chars.len().saturating_sub(1), |n| {
            let s: String = chars[..n].iter().collect::<String>() + "…";
            t.measure(&s, size) <= max_w
        })
    })
}

/// 行頭に置かない字(句読点・閉じ括弧・小さい字の一部)。
fn no_line_start(c: char) -> bool {
    "、。,.,)]}」』）］｝〉》!?!?:;・ー…ゃゅょっぁぃぅぇぉ".contains(c)
}

/// 幅 `max_w` で最大 `max_lines` 行に折り返す(文字単位)。収まらない分は最後の行の末尾を「…」で切る。
pub fn wrap_ellipsis(
    t: &mut TextEngine,
    text: &str,
    size: f32,
    max_w: f32,
    max_lines: usize,
) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut lines: Vec<String> = Vec::new();
    let mut i = 0;
    while i < chars.len() && lines.len() < max_lines {
        let last = lines.len() + 1 == max_lines;
        let rest: String = chars[i..].iter().collect();
        let n = t.cached_cut(CUT_LINE, &rest, size, max_w, |t| {
            leading_fit(chars.len() - i, |n| {
                let cand: String = chars[i..i + n].iter().collect();
                t.measure(&cand, size) <= max_w
            })
        });
        let mut n = n.max(1);
        // 行頭に来てはいけない字(句読点・閉じ括弧)は、前の字ごと次の行へ送る
        while n > 1 && i + n < chars.len() && no_line_start(chars[i + n]) {
            n -= 1;
        }
        let mut line: String = chars[i..(i + n).min(chars.len())].iter().collect();
        i += n;
        if last && i < chars.len() {
            let rest: String = chars[i - n..].iter().collect();
            line = ellipsize(t, &rest, size, max_w);
            i = chars.len();
        }
        lines.push(line);
    }
    lines
}

/// 中央のジョブ名の文字の枠(左端, 幅)。
pub fn job_name_box(r: Rect, k: f32) -> (f32, f32) {
    (r.0 + 20.0 * k, (r.2 - 40.0 * k).max(0.0))
}

/// 中央のジョブ名の文字(`fit` の結果)。描画と試験が同じ関数を使う。
pub fn job_name_text(t: &mut TextEngine, l: &PrinterLayout, name: &str) -> (String, f32) {
    let (_, w) = job_name_box(l.plain().job, l.k);
    fit(t, name, 46.0 * l.k * l.center_scale(), w)
}

// ---- 部品 ----

fn tile(c: &mut Canvas, rect: Rect) {
    let (x, y, w, h) = rect;
    c.fill_rect(x, y, w, h, rgba(16, 24, 36, 255));
    c.stroke_rect(x, y, w, h, 1.0, rgba(60, 80, 105, 255));
}

fn label(c: &mut Canvas, t: &mut TextEngine, text: &str, x: f32, y: f32, size: f32) {
    t.draw(c, text, x, y, size, DIM);
}

#[allow(clippy::too_many_arguments)]
fn draw_center(
    c: &mut Canvas,
    t: &mut TextEngine,
    text: &str,
    cx: f32,
    y: f32,
    size: f32,
    max_w: f32,
    color: [u8; 4],
) {
    let (s, sz) = fit(t, text, size, max_w);
    let w = t.measure(&s, sz);
    t.draw(c, &s, cx - w / 2.0, y + (size - sz) * 0.65, sz, color);
}

/// 取得してからの経過(秒)を、1 分未満なら「45秒」、それ以上なら「3分」にする(STALE の札)。
pub fn fmt_age(secs: u32) -> String {
    if secs < 60 {
        format!("{secs}秒")
    } else {
        fmt_minutes(secs / 60)
    }
}

/// 分を「1時間23分」「45分」「2日3時間」にする。
pub fn fmt_minutes(m: u32) -> String {
    let (h, mm) = (m / 60, m % 60);
    if m < 60 {
        format!("{m}分")
    } else if h >= 24 {
        let (d, hh) = (h / 24, h % 24);
        if hh == 0 {
            format!("{d}日")
        } else {
            format!("{d}日{hh}時間")
        }
    } else if mm == 0 {
        format!("{h}時間")
    } else {
        format!("{h}時間{mm}分")
    }
}

fn temp_value(v: Option<i32>) -> String {
    v.map_or("--".to_string(), |v| format!("{v}°C"))
}

/// 「ノズル 215/220°C」(目標が 0 か無ければ現在だけ)。
fn temp_line(name: &str, v: TempView) -> String {
    match (v.current, v.target) {
        (Some(c), Some(t)) if t > 0 => format!("{name} {c}/{t}°C"),
        (Some(c), _) => format!("{name} {c}°C"),
        (None, _) => format!("{name} --"),
    }
}

fn accent_of(v: &PrinterView) -> [u8; 4] {
    match (&v.phase, &v.freshness) {
        (Phase::Printing(j), Freshness::Live) => stage_of(j).1.color(),
        (Phase::Printing(_), _) => ACCENT,
        _ => GREY,
    }
}

// ---- 画面 ----

/// PRINTER 画面を描く。背景から塗り直す。
pub fn printer_screen(c: &mut Canvas, t: &mut TextEngine, v: &PrinterView) {
    let l = layout(c.width(), c.height());
    c.clear(rgba(BG[0], BG[1], BG[2], 255));
    header(c, t, v, &l);
    match &v.phase {
        Phase::Connecting { failure } => {
            let msg = match failure {
                Some(kind) => format!("接続できません({kind})"),
                None => "プリンタに接続しています".to_string(),
            };
            waiting_screen(c, t, &l, &msg);
        }
        Phase::WaitingInfo => waiting_screen(c, t, &l, "状態を待っています"),
        Phase::Printing(_) | Phase::Idle { .. } => {
            left_column(c, t, &l, v);
            center_column(c, t, &l, v);
            ace_column(c, t, &l, v.ace.as_ref());
            if v.dimmed() {
                let (_, top, _, _) = l.left;
                c.fill_rect(
                    0.0,
                    top - 12.0 * l.k,
                    l.canvas.0,
                    l.canvas.1,
                    rgba(BG[0], BG[1], BG[2], 150),
                );
            }
            if let Freshness::Offline { reason, last_seen } = &v.freshness {
                offline_panel(c, t, &l, reason, last_seen.as_deref());
            }
        }
    }
    if let Some(e) = &v.error
        && !(e.folded && e.card.confirmed)
    {
        // 切断中の「未確認」も、同じカードを灰色で出す
        // 下のタイルの縁が、カードの丸い角から覗かないよう、四角の領域をいったん背景で塗る
        let (x, y, w, h) = l.card();
        c.fill_rect(x, y, w, h, rgba(BG[0], BG[1], BG[2], 255));
        printer_alert_card(c, t, l.card(), &e.card);
    }
}

fn badge_of(v: &PrinterView) -> Option<(String, [u8; 4])> {
    if !matches!(v.phase, Phase::Printing(_) | Phase::Idle { .. }) {
        return None;
    }
    Some(match &v.freshness {
        Freshness::Offline { .. } => ("OFFLINE".to_string(), GREY),
        Freshness::Stale { secs } => (format!("STALE {}前", fmt_age(*secs)), WARN),
        Freshness::Live => match (&v.error, &v.phase) {
            (Some(e), _) if e.card.confirmed => ("ERROR".to_string(), CRIT),
            (_, Phase::Printing(j)) if j.resuming => ("RESUMING".to_string(), WARN),
            (_, Phase::Printing(j)) if j.paused => ("PAUSED".to_string(), WARN),
            (_, Phase::Printing(_)) => ("PRINTING".to_string(), ACCENT),
            _ => ("IDLE".to_string(), GREY),
        },
    })
}

fn header(c: &mut Canvas, t: &mut TextEngine, v: &PrinterView, l: &PrinterLayout) {
    let (w, k) = (l.canvas.0, l.k);
    let pad = PAD * k;
    // 畳めるのは確かめられたエラーだけ(切断中の「未確認」は、帯にせず灰色のカードで出す)
    let folded = v.error.as_ref().filter(|e| e.folded && e.card.confirmed);
    if folded.is_some() {
        c.fill_rect(0.0, 0.0, w, HEAD * k, rgba(96, 18, 26, 255));
    }
    t.draw(c, "PRINTER", pad, 16.0 * k, 36.0 * k, FG);
    let title_w = t.measure("PRINTER", 36.0 * k);
    let clock_w = if v.clock.is_empty() {
        0.0
    } else {
        fit_right(
            c,
            t,
            &v.clock,
            w - pad,
            22.0 * k,
            30.0 * k,
            w * 0.3,
            if folded.is_some() { PINK_TEXT } else { DIM },
        )
    };
    let mut x = pad + title_w + 28.0 * k;
    let room_right = w - pad - clock_w - 28.0 * k;
    if let Some(b) = folded_band_text(t, l, v) {
        t.draw(
            c,
            &b.text,
            b.x,
            20.0 * k + (32.0 * k - b.size) * 0.65,
            b.size,
            PINK_TEXT,
        );
        c.fill_rect(0.0, HEAD * k - 3.0 * k, w, 3.0 * k, rgba(255, 90, 80, 255));
        return;
    }
    if let Some((text, color)) = badge_of(v) {
        t.draw(c, &text, x, 24.0 * k, 28.0 * k, color);
        x += t.measure(&text, 28.0 * k) + 28.0 * k;
    }
    if let Some(name) = &v.model_name {
        let room = (room_right - x).max(0.0);
        if room > 80.0 * k {
            let s = ellipsize(t, name, 26.0 * k, room);
            t.draw(c, &s, x, 26.0 * k, 26.0 * k, DIM);
        }
    }
    c.hline(0.0, HEAD * k, w, rgba(60, 80, 105, 255));
}

/// 畳んだ帯の文字(幅に収めたあと)。`x` は左端、`room` はそこから右の時計までの幅。
#[derive(Debug, Clone, PartialEq)]
pub struct BandText {
    pub text: String,
    pub size: f32,
    pub x: f32,
    pub room: f32,
}

/// 畳んだ帯に出す文字を決める(描画と試験が同じ関数を使う)。確かめられたエラーを畳んでいるときだけ `Some`。
pub fn folded_band_text(
    t: &mut TextEngine,
    l: &PrinterLayout,
    v: &PrinterView,
) -> Option<BandText> {
    let e = v.error.as_ref().filter(|e| e.folded && e.card.confirmed)?;
    let (w, k) = (l.canvas.0, l.k);
    let pad = PAD * k;
    let clock_w = if v.clock.is_empty() {
        0.0
    } else {
        let (s, sz) = fit(t, &v.clock, 30.0 * k, w * 0.3);
        t.measure(&s, sz)
    };
    let x = pad + t.measure("PRINTER", 36.0 * k) + 28.0 * k;
    let room = (w - pad - clock_w - 28.0 * k - x).max(0.0);
    let a = &e.card;
    let full = format!(
        "{}  コード {}  {}",
        a.kind.heading(),
        a.code,
        truncate_chars(&a.message, MESSAGE_CHARS)
    );
    let (text, size) = fit(t, &full, 32.0 * k, room);
    Some(BandText {
        text,
        size,
        x,
        room,
    })
}

fn truncate_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// 未取得・最初の `info` 待ち: 左に「接続中…」、中央に案内、右は空。
fn waiting_screen(c: &mut Canvas, t: &mut TextEngine, l: &PrinterLayout, msg: &str) {
    let k = l.k;
    tile(c, l.left);
    ring_track(c, l, GREY);
    let (cx, cy, _) = ring_geometry(l);
    draw_center(
        c,
        t,
        "接続中…",
        cx,
        cy - 20.0 * k,
        40.0 * k,
        l.left.2 * 0.7,
        DIM,
    );
    let (x, y, w, h) = l.center;
    draw_center(
        c,
        t,
        msg,
        x + w / 2.0,
        y + h / 2.0 - 30.0 * k,
        48.0 * k * l.center_scale(),
        w - 40.0 * k,
        FG,
    );
    tile(c, l.right);
    label(
        c,
        t,
        "ACE",
        l.right.0 + 24.0 * k,
        l.right.1 + 14.0 * k,
        24.0 * k,
    );
}

/// リングの (中心 x, 中心 y, 半径)。幅と高さの小さいほうに収める。
fn ring_geometry(l: &PrinterLayout) -> (f32, f32, f32) {
    let (x, y, w, h) = l.left;
    let k = l.k;
    let r = ((w - 96.0 * k) / 2.0).min(h * 0.25).max(10.0 * k);
    let stroke = r * 0.16;
    (x + w / 2.0, y + 44.0 * k + r + stroke / 2.0, r)
}

fn ring_track(c: &mut Canvas, l: &PrinterLayout, color: [u8; 4]) {
    let (cx, cy, r) = ring_geometry(l);
    c.stroke_circle(
        cx,
        cy,
        r,
        r * 0.16,
        rgba(color[0] / 4, color[1] / 4, color[2] / 4, 255),
    );
}

fn left_column(c: &mut Canvas, t: &mut TextEngine, l: &PrinterLayout, v: &PrinterView) {
    let k = l.k;
    let ls = col_scale(l.left.2, 590.0);
    tile(c, l.left);
    let (cx, cy, r) = ring_geometry(l);
    let stroke = r * 0.16;
    let inner = 2.0 * (r - stroke / 2.0) * 0.82;
    let accent = accent_of(v);
    let x = l.left.0 + 24.0 * k;
    let text_w = l.left.2 - 48.0 * k;
    let mut y = cy + r + stroke / 2.0 + 30.0 * k * ls;
    match &v.phase {
        Phase::Printing(j) => {
            ring_track(c, l, accent);
            if let Some(p) = j.progress {
                let sweep = f32::from(p.min(100)) / 100.0 * std::f32::consts::TAU;
                c.stroke_arc(
                    cx,
                    cy,
                    r,
                    -std::f32::consts::FRAC_PI_2,
                    sweep,
                    stroke,
                    rgba(accent[0], accent[1], accent[2], 255),
                );
            }
            let pct = j.progress.map_or("--%".to_string(), |p| format!("{p}%"));
            draw_center(c, t, &pct, cx, cy - r * 0.38, r * 0.8, inner, FG);
            let (state, tone) = stage_of(j);
            let color = match &v.freshness {
                Freshness::Live => tone.color(),
                _ => accent,
            };
            fit_left(c, t, &state, x, y, 40.0 * k * ls, text_w, color);
            y += 56.0 * k * ls;
            let layers = match (j.layer, j.total_layers) {
                (Some(a), Some(b)) => format!("レイヤー {a} / {b}"),
                (Some(a), None) => format!("レイヤー {a}"),
                _ => "レイヤー --".to_string(),
            };
            fit_left(c, t, &layers, x, y, 32.0 * k * ls, text_w, FG);
            y += 70.0 * k * ls;
            label(c, t, "残り", x, y, 26.0 * k * ls);
            fit_left(
                c,
                t,
                &j.remain_min.map_or("--".to_string(), fmt_minutes),
                x,
                y + 34.0 * k * ls,
                56.0 * k * ls,
                text_w,
                FG,
            );
            y += 118.0 * k * ls;
            label(c, t, "終了予定", x, y, 26.0 * k * ls);
            fit_left(
                c,
                t,
                j.eta.as_deref().unwrap_or("--"),
                x,
                y + 34.0 * k * ls,
                56.0 * k * ls,
                text_w,
                FG,
            );
        }
        Phase::Idle { last } => {
            ring_track(c, l, GREY);
            draw_center(c, t, "IDLE", cx, cy - r * 0.3, r * 0.6, inner, FG);
            label(c, t, "前回の結果", x, y, 26.0 * k * ls);
            y += 34.0 * k * ls;
            match last {
                Some(j) => {
                    let (text, color) = j.result.map_or(("--", DIM), |r| (r.label(), r.color()));
                    t.draw(c, text, x, y, 56.0 * k * ls, color);
                    y += 94.0 * k * ls;
                    label(c, t, "かかった時間", x, y, 26.0 * k * ls);
                    fit_left(
                        c,
                        t,
                        &j.elapsed_min.map_or("--".to_string(), fmt_minutes),
                        x,
                        y + 34.0 * k * ls,
                        56.0 * k * ls,
                        text_w,
                        FG,
                    );
                }
                None => {
                    t.draw(c, "--", x, y, 56.0 * k * ls, DIM);
                }
            }
        }
        Phase::Connecting { .. } | Phase::WaitingInfo => {}
    }
}

fn center_column(c: &mut Canvas, t: &mut TextEngine, l: &PrinterLayout, v: &PrinterView) {
    let framed = match (&v.center, &v.phase) {
        (CenterView::Framed(f), Phase::Printing(_)) => Some(f),
        _ => None,
    };
    let (nozzle, bed) = (pairs(&v.temps.nozzle), pairs(&v.temps.bed));
    let series = [
        TimedSeries {
            name: "ノズル",
            points: &nozzle,
            color: NOZZLE_COLOR,
        },
        TimedSeries {
            name: "ベッド",
            points: &bed,
            color: BED_COLOR,
        },
    ];
    let k = l.k;
    let cs = l.center_scale();
    match framed {
        Some(f) => {
            let fl = l.framed();
            draw_frame(c, t, k, fl.frame, f);
            band(c, t, l, fl.band, v);
            chart_box(c, t, fl.chart, &series);
        }
        None => {
            let pl = l.plain();
            job_card(c, t, l, pl.job, v);
            temp_tile(c, t, k, cs, pl.tiles[0], "ノズル", v.nozzle, NOZZLE_COLOR);
            temp_tile(c, t, k, cs, pl.tiles[1], "ベッド", v.bed, BED_COLOR);
            state_row(c, t, k, cs, pl.state, v);
            chart_box(c, t, pl.chart, &series);
        }
    }
}

fn chart_box(c: &mut Canvas, t: &mut TextEngine, r: Rect, series: &[TimedSeries]) {
    if r.3 < 120.0 {
        return;
    }
    chart::timed_chart(
        c,
        t,
        r,
        CHART_TITLE,
        series,
        CHART_WINDOW_SECS,
        CHART_GAP_SECS,
        Scale::Auto { min: 60.0 },
        "°C",
    );
}

/// 系列の点を (秒前, 値) の組にする。
fn pairs(points: &[TempPoint]) -> Vec<(f32, f32)> {
    points.iter().map(|p| (p.ago_secs, p.value)).collect()
}

fn job_card(c: &mut Canvas, t: &mut TextEngine, l: &PrinterLayout, r: Rect, v: &PrinterView) {
    let (k, cs) = (l.k, l.center_scale());
    tile(c, r);
    let (x, y, _, _) = r;
    let (job, title) = match &v.phase {
        Phase::Printing(j) => (Some(j), "印刷中のジョブ"),
        Phase::Idle { last } => (last.as_ref(), "前回のジョブ"),
        _ => (None, "ジョブ"),
    };
    label(c, t, title, x + 20.0 * k, y + 14.0 * k, 24.0 * cs * k);
    let (nx, _) = job_name_box(r, k);
    let name = job
        .map(|j| j.name.as_str())
        .filter(|n| !n.is_empty())
        .unwrap_or(if job.is_some() {
            "(ファイル名なし)"
        } else {
            "前回のジョブはありません"
        });
    let (s, sz) = job_name_text(t, l, name);
    let color = if job.is_some() { FG } else { DIM };
    t.draw(
        c,
        &s,
        nx,
        y + 52.0 * k + (46.0 * k * cs - sz) * 0.65,
        sz,
        color,
    );
    let Some(j) = job else { return };
    let y2 = y + 108.0 * k;
    let size = 30.0 * k * cs;
    let max_w = r.2 - 40.0 * k;
    match &v.phase {
        Phase::Printing(_) => {
            let mut parts: Vec<String> = Vec::new();
            if let Some(p) = j.progress {
                parts.push(format!("進捗 {p}%"));
            }
            match (j.layer, j.total_layers) {
                (Some(a), Some(b)) => parts.push(format!("レイヤー {a} / {b}")),
                (Some(a), None) => parts.push(format!("レイヤー {a}")),
                _ => {}
            }
            if let Some(m) = j.elapsed_min {
                parts.push(format!("経過 {}", fmt_minutes(m)));
            }
            fit_left(c, t, &parts.join("   "), nx, y2, size, max_w, DIM);
        }
        _ => {
            let mut x = nx;
            if let Some(res) = j.result {
                t.draw(c, res.label(), x, y2, size, res.color());
                x += t.measure(res.label(), size) + 24.0 * k * cs;
            }
            if let Some(m) = j.elapsed_min {
                let text = format!("かかった時間 {}", fmt_minutes(m));
                fit_left(c, t, &text, x, y2, size, (nx + max_w - x).max(0.0), DIM);
            }
        }
    }
}

/// 温度のタイルの下に、今の状態を大きく 1 行で出す(左に色の縁、文字は枠の幅に収める)。
fn state_row(c: &mut Canvas, t: &mut TextEngine, k: f32, cs: f32, r: Rect, v: &PrinterView) {
    let Some((label, color)) = center_stage(v) else {
        return;
    };
    tile(c, r);
    let (x, y, w, h) = r;
    c.fill_rect(x, y, 6.0 * k, h, rgba(color[0], color[1], color[2], 255));
    let size = 60.0 * k * cs;
    let ty = y + (h - size * 1.3) / 2.0;
    fit_left(c, t, &label, x + 28.0 * k, ty, size, w - 52.0 * k, color);
}

#[allow(clippy::too_many_arguments)]
fn temp_tile(
    c: &mut Canvas,
    t: &mut TextEngine,
    k: f32,
    cs: f32,
    r: Rect,
    name: &str,
    v: TempView,
    color: [u8; 4],
) {
    tile(c, r);
    let (x, y, w, h) = r;
    c.fill_rect(x, y, 6.0 * k, h, rgba(color[0], color[1], color[2], 255));
    label(c, t, name, x + 24.0 * k, y + 14.0 * k, 24.0 * cs * k);
    let vw = fit_left(
        c,
        t,
        &temp_value(v.current),
        x + 24.0 * k,
        y + 52.0 * k,
        84.0 * k * cs,
        (w - 48.0 * k) * 0.6,
        FG,
    );
    let target = match v.target {
        Some(t) if t > 0 => format!("目標 {t}°C"),
        _ => "目標 --".to_string(),
    };
    let left = x + 24.0 * k + vw + 16.0 * k;
    fit_right(
        c,
        t,
        &target,
        x + w - 20.0 * k,
        y + 96.0 * k * cs,
        32.0 * k * cs,
        (x + w - 20.0 * k - left).max(0.0),
        DIM,
    );
}

/// カメラ・3D の枠。画像は縦横比を保って枠に収め、画像が無ければ文言を出す。
fn draw_frame(c: &mut Canvas, t: &mut TextEngine, k: f32, r: Rect, f: &FrameView) {
    let (x, y, w, h) = r;
    c.fill_rect(x, y, w, h, rgba(10, 16, 26, 255));
    match &f.content {
        FrameContent::Image(img) => draw_image_fit(c, img, r),
        FrameContent::Message(m) => {
            draw_center(
                c,
                t,
                m,
                x + w / 2.0,
                y + h / 2.0 - 20.0 * k,
                40.0 * k,
                w - 48.0 * k,
                DIM,
            );
        }
    }
    c.stroke_rect(x, y, w, h, 1.0, rgba(60, 80, 105, 255));
    if !f.label.is_empty() {
        let size = 24.0 * k;
        let lw = (t.measure(&f.label, size) + 28.0 * k).min(w * 0.5);
        c.fill_round_rect(
            x + 14.0 * k,
            y + 14.0 * k,
            lw,
            40.0 * k,
            8.0 * k,
            rgba(8, 12, 20, 200),
        );
        let s = ellipsize(t, &f.label, size, lw - 28.0 * k);
        t.draw(c, &s, x + 28.0 * k, y + 20.0 * k, size, FG);
    }
}

/// `src` を縦横比を保って `r` に収め、中央に置く(拡大も縮小もする)。
fn draw_image_fit(c: &mut Canvas, src: &Pixmap, r: Rect) {
    let (x, y, w, h) = r;
    let (sw, sh) = (src.width() as f32, src.height() as f32);
    if sw < 1.0 || sh < 1.0 || w < 1.0 || h < 1.0 {
        return;
    }
    let s = (w / sw).min(h / sh);
    let (dw, dh) = (sw * s, sh * s);
    let (ox, oy) = ((x + (w - dw) / 2.0).round(), (y + (h - dh) / 2.0).round());
    let paint = PixmapPaint {
        quality: FilterQuality::Bilinear,
        ..PixmapPaint::default()
    };
    c.pixmap.draw_pixmap(
        0,
        0,
        src.as_ref(),
        &paint,
        Transform::from_scale(s, s).post_translate(ox, oy),
        None,
    );
}

/// 枠の下の帯: 左に今の状態とジョブ名(2 行)、右にノズルとベッドの温度(2 行)。
fn band(c: &mut Canvas, t: &mut TextEngine, l: &PrinterLayout, r: Rect, v: &PrinterView) {
    let (k, cs) = (l.k, l.center_scale());
    tile(c, r);
    let (x, y, w, h) = r;
    let temp_size = 28.0 * k * cs;
    let tw = [temp_line("ノズル", v.nozzle), temp_line("ベッド", v.bed)];
    let tmax = tw
        .iter()
        .map(|s| t.measure(s, temp_size))
        .fold(0.0, f32::max)
        .min(w * 0.45);
    for (i, (s, color)) in tw.iter().zip([NOZZLE_COLOR, BED_COLOR]).enumerate() {
        fit_right(
            c,
            t,
            s,
            x + w - 20.0 * k,
            y + 12.0 * k + i as f32 * h * 0.45,
            temp_size,
            tmax,
            color,
        );
    }
    let name = match &v.phase {
        Phase::Printing(j) if !j.name.is_empty() => j.name.as_str(),
        _ => "(ファイル名なし)",
    };
    let name_w = (w - 40.0 * k - tmax - 24.0 * k).max(0.0);
    // 左は 2 行: 上に今の状態(色つき)、下にジョブ名
    let (state_size, name_size) = (40.0 * k * cs, 30.0 * k * cs);
    let top = y + (h - (state_size + name_size) * 1.3) / 2.0;
    if let Some((label, color)) = center_stage(v) {
        fit_left(c, t, &label, x + 20.0 * k, top, state_size, name_w, color);
    }
    let (s, sz) = fit(t, name, name_size, name_w);
    t.draw(
        c,
        &s,
        x + 20.0 * k,
        top + state_size * 1.3 + (name_size - sz) * 0.65,
        sz,
        FG,
    );
}

fn ace_column(c: &mut Canvas, t: &mut TextEngine, l: &PrinterLayout, ace: Option<&AceView>) {
    let (k, rs) = (l.k, col_scale(l.right.2, 740.0));
    let al = l.ace();
    tile(c, l.right);
    let (x, y, w, _) = al.head;
    label(c, t, "ACE", x + 24.0 * k, y + 14.0 * k, 24.0 * k);
    let Some(ace) = ace else {
        t.draw(c, "--", x + 24.0 * k, y + 60.0 * k, 48.0 * k, DIM);
        return;
    };
    if let Some(temp) = ace.temp {
        fit_right(
            c,
            t,
            &format!("箱 {temp}°C"),
            x + w - 24.0 * k,
            y + 14.0 * k,
            26.0 * k,
            w * 0.4,
            DIM,
        );
    }
    if let Some(m) = ace.drying_remain_min {
        fit_left(
            c,
            t,
            &format!("乾燥中  残り {}", fmt_minutes(m)),
            x + 24.0 * k,
            y + 54.0 * k,
            28.0 * k,
            w - 48.0 * k,
            WARN,
        );
    }
    for (i, row) in al.rows.iter().enumerate() {
        c.hline(row.0, row.1, row.2, rgba(60, 80, 105, 255));
        match ace.slots.get(i) {
            Some(s) => slot_row(c, t, k, rs, *row, i, s),
            None => slot_row(
                c,
                t,
                k,
                rs,
                *row,
                i,
                &SlotView {
                    number: i as u8 + 1,
                    material: None,
                    color: None,
                    loaded: false,
                    state: SlotState::Normal,
                },
            ),
        }
    }
}

fn slot_row(c: &mut Canvas, t: &mut TextEngine, k: f32, rs: f32, r: Rect, _i: usize, s: &SlotView) {
    let (x, y, w, h) = r;
    if s.loaded {
        c.fill_rect(x + 1.0, y + 1.0, w - 2.0, h - 1.0, rgba(24, 56, 78, 255));
        c.fill_rect(x, y + 1.0, 6.0 * k, h - 1.0, rgba(64, 200, 255, 255));
    }
    let sw = (h - 28.0 * k).min(120.0 * k * rs).max(0.0);
    let (sx, sy) = (x + 28.0 * k, y + (h - sw) / 2.0);
    match s.color {
        Some([r, g, b]) => {
            // 暗い背景に沈む色(黒いフィラメントなど)が見えるよう、細い明るい縁を付ける
            let e = 2.0 * k;
            c.fill_round_rect(
                sx - e,
                sy - e,
                sw + 2.0 * e,
                sw + 2.0 * e,
                16.0 * k,
                rgba(110, 125, 145, 255),
            );
            c.fill_round_rect(sx, sy, sw, sw, 14.0 * k, rgba(r, g, b, 255));
        }
        None => c.fill_round_rect(sx, sy, sw, sw, 14.0 * k, rgba(34, 48, 66, 255)),
    }
    let tx = sx + sw + 24.0 * k;
    let right_pad = 24.0 * k;
    let mut text_w = (x + w - right_pad - tx).max(0.0);
    if s.loaded {
        let pill = "給紙中";
        let size = 26.0 * k * rs;
        let pw = t.measure(pill, size) + 28.0 * k;
        let px = x + w - right_pad - pw;
        c.fill_round_rect(
            px,
            y + h / 2.0 - 20.0 * k,
            pw,
            40.0 * k,
            20.0 * k,
            rgba(64, 200, 255, 255),
        );
        t.draw(
            c,
            pill,
            px + 14.0 * k,
            y + h / 2.0 - 16.0 * k,
            size,
            [8, 12, 20, 255],
        );
        text_w = (px - 16.0 * k - tx).max(0.0);
    }
    let (name, color) = match (&s.state, &s.material) {
        (SlotState::Runout, _) => ("切れ", CRIT),
        (SlotState::Empty, _) => ("空", DIM),
        (_, Some(m)) => (m.as_str(), FG),
        (_, None) if s.color.is_some() => ("不明", DIM),
        (_, None) => ("空", DIM),
    };
    fit_left(
        c,
        t,
        name,
        tx,
        y + h / 2.0 - 52.0 * k * rs,
        56.0 * k * rs,
        text_w,
        color,
    );
    fit_left(
        c,
        t,
        &format!("スロット {}", s.number),
        tx,
        y + h / 2.0 + 16.0 * k * rs,
        26.0 * k * rs,
        text_w,
        DIM,
    );
}

/// 切断の案内(中央の上)。
fn offline_panel(
    c: &mut Canvas,
    t: &mut TextEngine,
    l: &PrinterLayout,
    reason: &str,
    last_seen: Option<&str>,
) {
    let (k, cs) = (l.k, l.center_scale());
    let r = l.offline_panel();
    c.fill_rect(r.0, r.1, r.2, r.3, rgba(20, 24, 34, 255));
    c.stroke_rect(r.0, r.1, r.2, r.3, 2.0 * k, rgba(120, 130, 145, 255));
    let max_w = r.2 - 48.0 * k;
    let title = format!("プリンタに接続できません({reason})");
    fit_left(
        c,
        t,
        &title,
        r.0 + 24.0 * k,
        r.1 + 22.0 * k,
        38.0 * k * cs,
        max_w,
        FG,
    );
    let sub = match last_seen {
        Some(s) => format!("最後に取れた時刻 {s}(以下は最後の値)"),
        None => "以下は最後の値".to_string(),
    };
    fit_left(
        c,
        t,
        &sub,
        r.0 + 24.0 * k,
        r.1 + 84.0 * k * cs,
        28.0 * k * cs,
        max_w,
        DIM,
    );
}

// ---- エラーのカード(全画面のアラートと画面の中で共有) ----

/// カードの文字のための「基準 900×560 に対する倍率」。
pub fn card_unit(r: Rect) -> f32 {
    (r.2 / 900.0).min(r.3 / 560.0).clamp(0.3, 2.0)
}

/// カードの文字を置く幅(左右の余白を除く)。
pub fn card_text_width(r: Rect) -> f32 {
    (r.2 - 2.0 * 40.0 * card_unit(r)).max(0.0)
}

/// カードの原文の行(`MESSAGE_CHARS` 文字で切り、最大 3 行)。描画と試験が同じ関数を使う。
pub fn card_message_lines(t: &mut TextEngine, r: Rect, message: &str) -> Vec<String> {
    let u = card_unit(r);
    let text = truncate_chars(message, MESSAGE_CHARS);
    wrap_ellipsis(t, &text, 38.0 * u, card_text_width(r), 3)
}

/// エラーのカードを `rect` に描く。確かめられていなければ(`confirmed == false`)灰色で「未確認」を添える。
pub fn printer_alert_card(c: &mut Canvas, t: &mut TextEngine, rect: Rect, v: &PrinterAlertView) {
    let (x, y, w, h) = rect;
    let u = card_unit(rect);
    let (accent, fill) = if v.confirmed {
        (CRIT, rgba(40, 12, 16, 252))
    } else {
        (GREY, rgba(24, 28, 36, 252))
    };
    let edge = 5.0 * u;
    c.fill_round_rect(
        x,
        y,
        w,
        h,
        20.0 * u,
        rgba(accent[0], accent[1], accent[2], 255),
    );
    c.fill_round_rect(
        x + edge,
        y + edge,
        (w - 2.0 * edge).max(0.0),
        (h - 2.0 * edge).max(0.0),
        (20.0 * u - edge).max(0.0),
        fill,
    );
    let (tx, tw) = (x + 40.0 * u, card_text_width(rect));
    let bottom = y + h - 28.0 * u;
    let mut ty = y + 34.0 * u;

    // 見出し(未確認なら右に札)
    let mut head_w = tw;
    if !v.confirmed {
        let size = 26.0 * u;
        let tag = "未確認";
        let pw = t.measure(tag, size) + 28.0 * u;
        let px = x + w - 40.0 * u - pw;
        c.fill_round_rect(
            px,
            ty + 8.0 * u,
            pw,
            40.0 * u,
            20.0 * u,
            rgba(150, 160, 175, 255),
        );
        t.draw(c, tag, px + 14.0 * u, ty + 12.0 * u, size, [8, 12, 20, 255]);
        head_w = (px - 16.0 * u - tx).max(0.0);
    }
    fit_left(c, t, v.kind.heading(), tx, ty, 52.0 * u, head_w, accent);
    ty += 74.0 * u;
    fit_left(
        c,
        t,
        &format!("コード {}", v.code),
        tx,
        ty,
        32.0 * u,
        tw,
        DIM,
    );
    ty += 54.0 * u;

    let lines = card_message_lines(t, rect, &v.message);
    let lines = if lines.is_empty() {
        vec!["(プリンタからの原文はありません)".to_string()]
    } else {
        lines
    };
    for line in &lines {
        if ty + 38.0 * u > bottom {
            return;
        }
        let color = if v.message.is_empty() { DIM } else { FG };
        t.draw(c, line, tx, ty, 38.0 * u, color);
        ty += 52.0 * u;
    }
    ty += 8.0 * u;
    if ty + 2.0 > bottom {
        return;
    }
    c.hline(tx, ty, tw, rgba(120, 90, 96, 255));
    ty += 20.0 * u;

    let mut details: Vec<(String, bool)> = Vec::new();
    if !v.time.is_empty() {
        details.push((format!("{} 発生", v.time), true));
    }
    if let Some(name) = &v.filename
        && !name.is_empty()
    {
        details.push((format!("ファイル  {name}"), true));
    }
    let mut prog: Vec<String> = Vec::new();
    if let Some(p) = v.progress {
        prog.push(format!("進捗 {p}%"));
    }
    match (v.layer, v.total_layers) {
        (Some(a), Some(b)) => prog.push(format!("レイヤー {a} / {b}")),
        (Some(a), None) => prog.push(format!("レイヤー {a}")),
        _ => {}
    }
    if !prog.is_empty() {
        details.push((prog.join("   "), false));
    }
    if v.nozzle.is_some() || v.bed.is_some() {
        details.push((
            format!(
                "ノズル {}   ベッド {}",
                temp_value(v.nozzle),
                temp_value(v.bed)
            ),
            false,
        ));
    }
    for (text, _) in details {
        if ty + 30.0 * u > bottom {
            break;
        }
        fit_left(c, t, &text, tx, ty, 30.0 * u, tw, FG);
        ty += 44.0 * u;
    }
}

/// 全画面のアラート(暗幕 + 赤枠のカード)。`AlertView::Printer` の絵。
pub fn printer_alert_overlay(c: &mut Canvas, t: &mut TextEngine, v: &PrinterAlertView) {
    let (w, h) = (c.width(), c.height());
    let k = scale(h);
    c.fill_rect(0.0, 0.0, w as f32, h as f32, rgba(4, 8, 14, 250));
    let accent = if v.confirmed { CRIT } else { GREY };
    c.fill_rect(
        0.0,
        0.0,
        w as f32,
        12.0 * k,
        rgba(accent[0], accent[1], accent[2], 255),
    );
    let card = alert_card_rect(w, h);
    printer_alert_card(c, t, card, v);
    t.draw(
        c,
        "プリンタの情報    キーを押すと閉じます",
        card.0,
        card.1 + card.3 + 28.0 * k,
        28.0 * k,
        DIM,
    );
}

impl From<PrinterAlertView> for AlertView {
    fn from(v: PrinterAlertView) -> Self {
        AlertView::Printer(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZES: [(u32, u32); 3] = [(2560, 1080), (1920, 1080), (1280, 720)];
    const LONG_NAME: &str = "とても長い日本語のファイル名の例_試作品_ケース上蓋_PETG_0.2mm_ノズル0.4_壁3層_充填15%_サポートなし_v12_最終版.gcode";
    const LONG_MSG: &str = "ノズルの温度が上がりません。ヒーターの断線か、サーモスタットの異常の可能性があります。電源を切って内部の配線を確認し、コネクタの抜けや焼けがないかを調べてください。それでも直らない場合は販売店へ連絡してください。";

    fn text() -> TextEngine {
        TextEngine::new("Noto Sans CJK JP")
    }

    fn inside(r: Rect, (w, h): (f32, f32)) -> bool {
        r.0 >= -0.01
            && r.1 >= -0.01
            && r.0 + r.2 <= w + 0.01
            && r.1 + r.3 <= h + 0.01
            && r.2 > 0.0
            && r.3 > 0.0
    }

    fn disjoint(a: Rect, b: Rect) -> bool {
        a.0 + a.2 <= b.0 + 0.01
            || b.0 + b.2 <= a.0 + 0.01
            || a.1 + a.3 <= b.1 + 0.01
            || b.1 + b.3 <= a.1 + 0.01
    }

    fn within(inner: Rect, outer: Rect) -> bool {
        inner.0 >= outer.0 - 0.01
            && inner.1 >= outer.1 - 0.01
            && inner.0 + inner.2 <= outer.0 + outer.2 + 0.01
            && inner.1 + inner.3 <= outer.1 + outer.3 + 0.01
    }

    #[test]
    fn columns_are_disjoint_and_inside_the_canvas_at_every_size() {
        for (w, h) in SIZES {
            let l = layout(w, h);
            let cols = [l.left, l.center, l.right];
            for r in cols {
                assert!(inside(r, l.canvas), "{w}x{h}: {r:?}");
                assert!(r.1 >= l.header.3, "{w}x{h}: 列はヘッダの下");
            }
            assert!(disjoint(l.left, l.center), "{w}x{h}");
            assert!(disjoint(l.center, l.right), "{w}x{h}");
            assert!(disjoint(l.left, l.right), "{w}x{h}");
            // 左 24%・中央 46%・右 30%(余白を除いた幅に対して)
            let avail = l.left.2 + l.center.2 + l.right.2;
            assert!((l.left.2 / avail - 0.24).abs() < 0.001, "{w}x{h}");
            assert!((l.center.2 / avail - 0.46).abs() < 0.001, "{w}x{h}");
            // 列の間には余白がある
            assert!(l.center.0 - (l.left.0 + l.left.2) > 1.0);
            assert!(l.right.0 - (l.center.0 + l.center.2) > 1.0);
        }
    }

    #[test]
    fn center_parts_are_disjoint_and_stay_inside_the_center_column() {
        for (w, h) in SIZES {
            let l = layout(w, h);
            let p = l.plain();
            let parts = [p.job, p.tiles[0], p.tiles[1], p.state, p.chart];
            let f = l.framed();
            let framed = [f.frame, f.band, f.chart];
            for set in [&parts[..], &framed[..]] {
                for (i, a) in set.iter().enumerate() {
                    assert!(within(*a, l.center), "{w}x{h}: {a:?}");
                    for b in &set[i + 1..] {
                        assert!(disjoint(*a, *b), "{w}x{h}: {a:?} {b:?}");
                    }
                }
            }
            // 枠は本体の高さの 62%
            assert!((f.frame.3 / l.center.3 - FRAME_RATIO).abs() < 0.001);
            // 温度グラフは読める高さ(line_chart_ex の余白を除いても 100 画素以上)
            assert!(p.chart.3 >= 200.0 * l.k, "{w}x{h}: {:?}", p.chart);
            assert!(f.chart.3 >= 180.0 * l.k, "{w}x{h}: {:?}", f.chart);
            // カードと切断の案内も中央に収まり、互いに重ならない
            assert!(within(l.card(), l.center) && within(l.offline_panel(), l.center));
            assert!(disjoint(l.card(), l.offline_panel()), "{w}x{h}");
        }
    }

    #[test]
    fn ace_rows_are_disjoint_and_inside_the_right_column() {
        for (w, h) in SIZES {
            let l = layout(w, h);
            let a = l.ace();
            assert!(within(a.head, l.right));
            let mut all = vec![a.head];
            all.extend(a.rows);
            for (i, r) in all.iter().enumerate() {
                assert!(within(*r, l.right), "{w}x{h}: {r:?}");
                if i > 0 {
                    assert!(r.3 >= 100.0 * l.k, "{w}x{h}: 1 段は読める高さ {r:?}");
                }
                for b in &all[i + 1..] {
                    assert!(disjoint(*r, *b), "{w}x{h}: {r:?} {b:?}");
                }
            }
        }
    }

    #[test]
    fn ring_fits_inside_the_left_column_at_every_size() {
        for (w, h) in SIZES {
            let l = layout(w, h);
            let (cx, cy, r) = ring_geometry(&l);
            let half = r + r * 0.16 / 2.0;
            assert!(
                cx - half >= l.left.0 && cx + half <= l.left.0 + l.left.2,
                "{w}x{h}"
            );
            assert!(
                cy - half >= l.left.1 && cy + half < l.left.1 + l.left.3 * 0.6,
                "{w}x{h}"
            );
        }
    }

    #[test]
    fn alert_card_rect_is_centred_and_inside_the_screen() {
        for (w, h) in SIZES {
            let r = alert_card_rect(w, h);
            assert!(inside(r, (w as f32, h as f32)), "{w}x{h}: {r:?}");
            let cx = r.0 + r.2 / 2.0;
            assert!((cx - w as f32 / 2.0).abs() < 1.0);
        }
    }

    #[test]
    fn long_file_names_fit_the_job_card_with_an_ellipsis() {
        let mut t = text();
        for (w, h) in SIZES {
            let l = layout(w, h);
            let (_, max_w) = job_name_box(l.plain().job, l.k);
            for name in [LONG_NAME, &LONG_NAME.repeat(3), "short.gcode", ""] {
                let (s, sz) = job_name_text(&mut t, &l, name);
                assert!(t.measure(&s, sz) <= max_w + 0.01, "{w}x{h}: {s}");
                if name == LONG_NAME.repeat(3) {
                    assert!(s.ends_with('…'), "{w}x{h}: 切ったら末尾は「…」: {s}");
                }
            }
            let (s, sz) = job_name_text(&mut t, &l, "short.gcode");
            assert_eq!(s, "short.gcode", "短い名前は変えない");
            assert!(sz > 0.0);
        }
    }

    #[test]
    fn long_error_messages_wrap_inside_the_card_and_end_with_an_ellipsis() {
        let mut t = text();
        let rects = SIZES
            .iter()
            .flat_map(|&(w, h)| [layout(w, h).card(), alert_card_rect(w, h)])
            .collect::<Vec<_>>();
        for r in rects {
            let max_w = card_text_width(r);
            let size = 38.0 * card_unit(r);
            let lines = card_message_lines(&mut t, r, &LONG_MSG.repeat(2));
            assert!(!lines.is_empty() && lines.len() <= 3, "{r:?}");
            for line in &lines {
                assert!(t.measure(line, size) <= max_w + 0.01, "{r:?}: {line}");
            }
            // 120 文字で切るので、3 行に収まらなければ末尾は「…」
            let total: usize = lines.iter().map(|l| l.chars().count()).sum();
            assert!(total <= MESSAGE_CHARS + 1);
            assert!(
                lines.last().is_some_and(|l| l.ends_with('…')),
                "{r:?}: {lines:?}"
            );
        }
        // 短い原文は変えない・空は行なし
        let r = layout(1920, 1080).card();
        assert_eq!(
            card_message_lines(&mut t, r, "Hotend error"),
            ["Hotend error"]
        );
        assert!(card_message_lines(&mut t, r, "").is_empty());
    }

    #[test]
    fn ellipsize_and_wrap_handle_tiny_boxes_and_empty_text() {
        let mut t = text();
        assert_eq!(ellipsize(&mut t, "abc", 30.0, 1000.0), "abc");
        assert_eq!(ellipsize(&mut t, "abc", 30.0, 0.0), "…");
        assert!(wrap_ellipsis(&mut t, "", 30.0, 100.0, 3).is_empty());
        assert!(wrap_ellipsis(&mut t, "abc", 30.0, 100.0, 0).is_empty());
        // 1 文字も入らない幅でも止まる(1 文字ずつ出す)
        let lines = wrap_ellipsis(&mut t, "あいうえお", 30.0, 1.0, 2);
        assert_eq!(lines.len(), 2);
        // 句読点は行頭に来ない
        let w = t.measure("あいうえおか", 30.0);
        let lines = wrap_ellipsis(&mut t, "あいうえおか。きく", 30.0, w + 1.0, 3);
        assert!(lines.iter().all(|l| !l.starts_with('。')), "{lines:?}");
        assert_eq!(lines.concat(), "あいうえおか。きく");
    }

    #[test]
    fn minutes_are_formatted_for_reading() {
        assert_eq!(fmt_minutes(0), "0分");
        assert_eq!(fmt_minutes(45), "45分");
        assert_eq!(fmt_minutes(60), "1時間");
        assert_eq!(fmt_minutes(83), "1時間23分");
        assert_eq!(fmt_minutes(24 * 60), "1日");
        assert_eq!(fmt_minutes(26 * 60 + 5), "1日2時間");
        assert!(!fmt_minutes(u32::MAX).is_empty());
    }

    #[test]
    fn temperature_lines_hide_a_zero_target() {
        let v = |c, t| TempView {
            current: c,
            target: t,
        };
        assert_eq!(
            temp_line("ノズル", v(Some(215), Some(220))),
            "ノズル 215/220°C"
        );
        assert_eq!(temp_line("ベッド", v(Some(25), Some(0))), "ベッド 25°C");
        assert_eq!(temp_line("ベッド", v(None, Some(60))), "ベッド --");
        assert_eq!(temp_value(None), "--");
    }

    /// 有限でない温度・秒前の点を含んでも描ける(点は捨てられ、残りの点で描く)。
    #[test]
    fn non_finite_temperature_points_are_dropped_not_drawn() {
        let mut t = text();
        let pt = |ago_secs: f32, value: f32| TempPoint { ago_secs, value };
        let mut v = base(Phase::Printing(job("a.gcode")));
        v.temps = TempSeries {
            nozzle: vec![
                pt(f32::NAN, 10.0),
                pt(100.0, f32::INFINITY),
                pt(90.0, 50.0),
                pt(80.0, 60.0),
            ],
            bed: vec![pt(f32::INFINITY, 1.0), pt(f32::NEG_INFINITY, 1.0)],
        };
        for (w, h) in SIZES {
            let mut c = Canvas::new(w, h);
            printer_screen(&mut c, &mut t, &v);
        }
    }

    #[test]
    fn stale_age_is_shown_in_seconds_below_a_minute() {
        assert_eq!(fmt_age(0), "0秒");
        assert_eq!(fmt_age(45), "45秒");
        assert_eq!(fmt_age(59), "59秒");
        assert_eq!(fmt_age(60), "1分");
        assert_eq!(fmt_age(190), "3分");
        assert_eq!(fmt_age(3600), "1時間");
        assert!(!fmt_age(u32::MAX).is_empty());
        let v = PrinterView {
            freshness: Freshness::Stale { secs: 45 },
            ..base(Phase::Printing(job("a.gcode")))
        };
        assert_eq!(badge_of(&v).map(|b| b.0).as_deref(), Some("STALE 45秒前"));
    }

    /// 切断中の「未確認」は、畳む指定があっても帯にせず、OFFLINE と灰色のカードを出す。
    #[test]
    fn an_unconfirmed_error_is_never_folded_into_the_top_band() {
        let mut t = text();
        let offline = PrinterView {
            freshness: Freshness::Offline {
                reason: "timeout".to_string(),
                last_seen: Some("11:57".to_string()),
            },
            ..base(Phase::Printing(job("a.gcode")))
        };
        let with = |confirmed: bool, folded: bool| PrinterView {
            error: Some(ErrorView {
                card: alert("msg", confirmed),
                folded,
            }),
            ..offline.clone()
        };
        let render = |t: &mut TextEngine, v: &PrinterView| {
            let mut c = Canvas::new(1920, 1080);
            printer_screen(&mut c, t, v);
            c
        };
        // 帯の赤い下線(畳んだときだけ出る)の位置
        let k = layout(1920, 1080).k;
        let band = |c: &Canvas| body_pixel(c, 960.0, HEAD * k - 2.0 * k);
        assert_eq!(
            band(&render(&mut t, &with(true, true))),
            [255, 90, 80],
            "確かめたエラーは帯"
        );
        let unconfirmed_folded = render(&mut t, &with(false, true));
        assert_ne!(
            band(&unconfirmed_folded),
            [255, 90, 80],
            "未確認は帯にしない"
        );
        assert_eq!(
            badge_of(&with(false, true)).map(|b| b.0).as_deref(),
            Some("OFFLINE")
        );
        // 畳む指定の有無で絵が同じ = 灰色のカードと OFFLINE が出ている
        let unfolded = render(&mut t, &with(false, false));
        assert_eq!(unconfirmed_folded.pixmap.data(), unfolded.pixmap.data());
    }

    /// 畳んだ帯の文字は、120 文字を超える原文でも、どの大きさでも時計の手前に収まる。未確認は帯にしない。
    #[test]
    fn the_folded_band_text_fits_its_room_at_every_size() {
        let mut t = text();
        for (w, h) in SIZES {
            let l = layout(w, h);
            for msg in [LONG_MSG.to_string(), LONG_MSG.repeat(4), String::new()] {
                let v = PrinterView {
                    error: Some(ErrorView {
                        card: alert(&msg, true),
                        folded: true,
                    }),
                    ..base(Phase::Printing(job("a.gcode")))
                };
                let b = folded_band_text(&mut t, &l, &v).expect("確かめられたエラーは帯");
                assert!(b.room > 100.0, "{w}x{h}");
                assert!(
                    t.measure(&b.text, b.size) <= b.room + 0.01,
                    "{w}x{h}: {}",
                    b.text
                );
                let mut un = v.clone();
                if let Some(e) = &mut un.error {
                    e.card.confirmed = false;
                }
                assert!(folded_band_text(&mut t, &l, &un).is_none());
            }
        }
    }

    /// 末尾から一文字ずつ測る素朴な方法(前の版)。
    fn naive_ellipsize(t: &mut TextEngine, text: &str, size: f32, max_w: f32) -> String {
        if t.measure(text, size) <= max_w {
            return text.to_string();
        }
        let mut chars: Vec<char> = text.chars().collect();
        while !chars.is_empty() {
            chars.pop();
            let s = chars.iter().collect::<String>() + "…";
            if t.measure(&s, size) <= max_w {
                return s;
            }
        }
        "…".to_string()
    }

    /// 先頭から一文字ずつ測る素朴な折り返し(前の版)。
    fn naive_wrap(
        t: &mut TextEngine,
        text: &str,
        size: f32,
        max_w: f32,
        max_lines: usize,
    ) -> Vec<String> {
        let chars: Vec<char> = text.chars().collect();
        let mut lines: Vec<String> = Vec::new();
        let mut i = 0;
        while i < chars.len() && lines.len() < max_lines {
            let last = lines.len() + 1 == max_lines;
            let mut n = 0;
            while i + n < chars.len() {
                let cand: String = chars[i..=i + n].iter().collect();
                if t.measure(&cand, size) > max_w {
                    break;
                }
                n += 1;
            }
            let mut n = n.max(1);
            while n > 1 && i + n < chars.len() && no_line_start(chars[i + n]) {
                n -= 1;
            }
            let mut line: String = chars[i..(i + n).min(chars.len())].iter().collect();
            i += n;
            if last && i < chars.len() {
                let rest: String = chars[i - n..].iter().collect();
                line = naive_ellipsize(t, &rest, size, max_w);
                i = chars.len();
            }
            lines.push(line);
        }
        lines
    }

    /// 切り詰め・折り返しの結果が、一文字ずつ測る素朴な方法と常に同じ。合字(アラビア文字の
    /// `ل` + `ا` は 1 つに縮む)で「文字を足すと幅が増える」が崩れても変わらない。
    #[test]
    fn text_fitting_matches_the_naive_scan_even_when_ligatures_shrink_the_width() {
        let mut t = text();
        let size = 30.0;
        let inputs = [
            "長い日本語のファイル名の例_PETG_0.2mm.gcode、あいうえお。",
            "لا_PETG_0.2mm.gcode",
            "لالالالا abc لا",
        ];
        // 合字の前提: 「ل…」より「لا…」のほうが狭い
        assert!(t.measure("لا…", size) < t.measure("ل…", size));
        let mut ligature_hit = false;
        for text_in in inputs {
            for step in 0..400 {
                let max_w = 1.0 + step as f32 * 2.0;
                let naive = naive_ellipsize(&mut t, text_in, size, max_w);
                let got = ellipsize(&mut t, text_in, size, max_w);
                assert_eq!(got, naive, "{text_in} {max_w}");
                // 2 回目(覚えた結果)も同じ
                assert_eq!(ellipsize(&mut t, text_in, size, max_w), naive);
                ligature_hit |= got == "لا…";
                for lines in [1, 2, 3] {
                    assert_eq!(
                        wrap_ellipsis(&mut t, text_in, size, max_w, lines),
                        naive_wrap(&mut t, text_in, size, max_w, lines),
                        "{text_in} {max_w} {lines}"
                    );
                }
            }
        }
        assert!(ligature_hit, "「ل」だけでは入らず「لا」なら入る幅を通る");
        assert_eq!(largest_fit(0, |_| false), 0);
        assert_eq!(largest_fit(10, |n| n <= 6), 6);
        assert_eq!(largest_fit(10, |_| true), 10);
        assert_eq!(largest_fit(10, |_| false), 0);
        // 単調でない(1 だけ外れる)ときも、上から見て最初に収まる長さ
        assert_eq!(largest_fit(5, |n| n != 1 && n != 5 && n != 4), 3);
        assert_eq!(largest_fit(3, |n| n == 2), 2);
        assert_eq!(leading_fit(5, |n| n <= 3 || n == 5), 3);
        assert_eq!(leading_fit(0, |_| true), 0);
    }

    fn job(name: &str) -> JobView {
        JobView {
            name: name.to_string(),
            progress: Some(42),
            layer: Some(123),
            total_layers: Some(456),
            remain_min: Some(83),
            elapsed_min: Some(61),
            eta: Some("13:23".to_string()),
            paused: false,
            resuming: false,
            result: None,
            stage: None,
        }
    }

    fn staged(label: &str, tone: StageTone) -> JobView {
        JobView {
            stage: Some(StageView {
                label: label.to_string(),
                tone,
            }),
            ..job("example.gcode")
        }
    }

    /// 今の状態の行は、どの解像度でも中央の列に収まり、一番長い文言(自動レベリング中)も縮めずに入る。
    /// 24 文字の英字(知らない `state` の値)も枠の幅に収まる。帯の左(今の状態とジョブ名)も同じ。
    #[test]
    fn the_stage_row_and_band_fit_at_every_size() {
        let mut t = text();
        for (w, h) in SIZES {
            let l = layout(w, h);
            let (k, cs) = (l.k, l.center_scale());
            let r = l.plain().state;
            assert!(within(r, l.center), "{w}x{h}");
            let max_w = r.2 - 52.0 * k;
            let size = 60.0 * k * cs;
            for label in ["予熱中", "自動レベリング中", "一時停止中", "準備中"] {
                assert!(t.measure(label, size) <= max_w, "{w}x{h}: {label}");
            }
            let long = "abcdefghijklmnopqrstuvwx";
            let (s, sz) = fit(&mut t, long, size, max_w);
            assert!(t.measure(&s, sz) <= max_w + 0.01, "{w}x{h}");
            assert!(r.3 >= size * 1.3, "{w}x{h}: 行の高さに文字が入る");
            // 帯: 状態(40)とジョブ名(30)の 2 行が帯の高さに入り、状態の文言が左の幅に入る
            let b = l.framed().band;
            assert!(b.3 >= (40.0 + 30.0) * 1.3 * k * cs, "{w}x{h}: {b:?}");
            let temp_size = 28.0 * k * cs;
            let tmax = ["ノズル 215/220°C", "ベッド 60/60°C"]
                .iter()
                .map(|s| t.measure(s, temp_size))
                .fold(0.0, f32::max)
                .min(b.2 * 0.45);
            let name_w = b.2 - 40.0 * k - tmax - 24.0 * k;
            assert!(
                t.measure("自動レベリング中", 40.0 * k * cs) <= name_w,
                "{w}x{h}"
            );
        }
    }

    /// 状態の文字の色は種類で決まり(印刷中は進捗の色・準備中と一時停止は橙・待機中は灰)、確かめられたエラーを
    /// 畳んでいる間は赤。左のカラムの文字と中央の行の縁が同じ色になる(同じ値から描く)。
    #[test]
    fn the_stage_colour_follows_the_tone_and_turns_red_on_a_confirmed_error() {
        let stripe = |v: &PrinterView, w: u32, h: u32| {
            let mut c = Canvas::new(w, h);
            printer_screen(&mut c, &mut text(), v);
            let r = layout(w, h).plain().state;
            let k = layout(w, h).k;
            body_pixel(&c, r.0 + 2.0 * k, r.1 + r.3 / 2.0)
        };
        for (w, h) in [(2560, 1080), (1920, 1080)] {
            let case = |j: JobView| stripe(&base(Phase::Printing(j)), w, h);
            assert_eq!(case(staged("印刷中", StageTone::Printing)), [64, 200, 255]);
            assert_eq!(case(staged("予熱中", StageTone::Preparing)), [255, 170, 60]);
            assert_eq!(
                case(staged("一時停止中", StageTone::Paused)),
                [255, 170, 60]
            );
            assert_eq!(case(staged("失敗", StageTone::Failed)), [255, 90, 80]);
            // `stage` が無ければ、`paused`・`resuming` から(従来の文言と色)
            assert_eq!(case(job("a.gcode")), [64, 200, 255]);
            let paused = JobView {
                paused: true,
                ..job("a.gcode")
            };
            assert_eq!(case(paused), [255, 170, 60]);
            // 待機中
            let idle = base(Phase::Idle { last: None });
            assert_eq!(stripe(&idle, w, h), [150, 160, 175]);
            // 確かめられたエラー(畳んでいる)は、準備中でも赤
            let mut v = base(Phase::Printing(staged("予熱中", StageTone::Preparing)));
            v.error = Some(ErrorView {
                card: alert("msg", true),
                folded: true,
            });
            assert_eq!(stripe(&v, w, h), [255, 90, 80], "{w}x{h}");
        }
    }

    /// 準備中(予熱・レベリング)の絵は、印刷中の絵と違い、状態ごとにも違う(左の文言・中央の行・帯が変わる)。
    #[test]
    fn the_stage_changes_the_picture_in_all_three_places() {
        let a = |label: &str, tone, center: CenterView| {
            let mut v = base(Phase::Printing(staged(label, tone)));
            v.center = center;
            render_bytes(&v)
        };
        let frame = || {
            CenterView::Framed(FrameView {
                label: "カメラ".to_string(),
                content: FrameContent::Message("接続中".to_string()),
            })
        };
        assert_ne!(
            a("印刷中", StageTone::Printing, CenterView::Plain),
            a("予熱中", StageTone::Preparing, CenterView::Plain)
        );
        assert_ne!(
            a("予熱中", StageTone::Preparing, CenterView::Plain),
            a("自動レベリング中", StageTone::Preparing, CenterView::Plain)
        );
        assert_ne!(
            a("印刷中", StageTone::Printing, frame()),
            a("予熱中", StageTone::Preparing, frame())
        );
    }

    fn alert(msg: &str, confirmed: bool) -> PrinterAlertView {
        PrinterAlertView {
            kind: PrinterAlertKind::Printer,
            code: 12011,
            message: msg.to_string(),
            time: "12:00".to_string(),
            filename: Some(LONG_NAME.to_string()),
            progress: Some(42),
            layer: Some(123),
            total_layers: Some(456),
            nozzle: Some(215),
            bed: Some(60),
            confirmed,
        }
    }

    fn base(phase: Phase) -> PrinterView {
        PrinterView {
            phase,
            freshness: Freshness::Live,
            clock: "2026/01/01 (木)  12:00".to_string(),
            model_name: Some("Anycubic Kobra 3".to_string()),
            nozzle: TempView {
                current: Some(215),
                target: Some(220),
            },
            bed: TempView {
                current: Some(60),
                target: Some(60),
            },
            temps: TempSeries {
                nozzle: (0..180)
                    .map(|i| TempPoint {
                        ago_secs: (179 - i) as f32 * 10.0,
                        value: 20.0 + i as f32,
                    })
                    .collect(),
                bed: (0..180)
                    .map(|i| TempPoint {
                        ago_secs: (179 - i) as f32 * 10.0,
                        value: 20.0 + i as f32 / 4.0,
                    })
                    .collect(),
            },
            ace: Some(AceView {
                slots: (0..4)
                    .map(|i| SlotView {
                        number: i + 1,
                        material: Some(["PLA", "PETG", "TPU", "ABS"][i as usize].to_string()),
                        color: Some(
                            [[255, 255, 255], [20, 20, 20], [230, 60, 40], [40, 120, 230]]
                                [i as usize],
                        ),
                        loaded: i == 1,
                        state: SlotState::Normal,
                    })
                    .collect(),
                temp: Some(32),
                drying_remain_min: Some(90),
            }),
            error: None,
            center: CenterView::Plain,
        }
    }

    fn picture() -> Arc<Pixmap> {
        let mut c = Canvas::new(400, 300);
        c.clear(rgba(60, 90, 140, 255));
        c.fill_rect(100.0, 80.0, 200.0, 160.0, rgba(230, 200, 120, 255));
        Arc::new(c.pixmap)
    }

    fn states() -> Vec<(&'static str, PrinterView)> {
        let long = base(Phase::Printing(job(LONG_NAME)));
        let mut idle = base(Phase::Idle {
            last: Some(JobView {
                result: Some(JobResult::Finished),
                ..job(LONG_NAME)
            }),
        });
        idle.ace = None;
        let stale = PrinterView {
            freshness: Freshness::Stale { secs: 190 },
            ..long.clone()
        };
        let offline = PrinterView {
            freshness: Freshness::Offline {
                reason: "unreachable".to_string(),
                last_seen: Some("11:57".to_string()),
            },
            ..long.clone()
        };
        let error = PrinterView {
            error: Some(ErrorView {
                card: alert(LONG_MSG, true),
                folded: false,
            }),
            ..long.clone()
        };
        let folded = PrinterView {
            error: Some(ErrorView {
                card: alert(LONG_MSG, true),
                folded: true,
            }),
            ..long.clone()
        };
        let unconfirmed = PrinterView {
            error: Some(ErrorView {
                card: alert(LONG_MSG, false),
                folded: false,
            }),
            ..offline.clone()
        };
        let camera = PrinterView {
            center: CenterView::Framed(FrameView {
                label: "カメラ".to_string(),
                content: FrameContent::Message("カメラに接続しています".to_string()),
            }),
            ..long.clone()
        };
        let thumb = PrinterView {
            center: CenterView::Framed(FrameView {
                label: "3D".to_string(),
                content: FrameContent::Image(picture()),
            }),
            ..long.clone()
        };
        vec![
            ("connecting", PrinterView::connecting()),
            (
                "connecting-failed",
                PrinterView {
                    phase: Phase::Connecting {
                        failure: Some("unreachable".to_string()),
                    },
                    ..PrinterView::connecting()
                },
            ),
            (
                "waiting",
                PrinterView {
                    phase: Phase::WaitingInfo,
                    ..PrinterView::connecting()
                },
            ),
            ("printing", long),
            ("idle", idle),
            ("stale", stale),
            ("offline", offline),
            ("error", error),
            ("error-folded", folded),
            ("error-unconfirmed", unconfirmed),
            ("camera", camera),
            ("3d-thumb", thumb),
        ]
    }

    /// 背景(薄くした部分の丸め誤差は許す)か。
    fn is_bg(p: [u8; 3]) -> bool {
        p.iter().zip(BG).all(|(a, b)| a.abs_diff(b) <= 2)
    }

    fn body_pixel(c: &Canvas, x: f32, y: f32) -> [u8; 3] {
        let i = ((y as u32 * c.width() + x as u32) * 4) as usize;
        let d = c.pixmap.data();
        [d[i], d[i + 1], d[i + 2]]
    }

    #[test]
    fn every_state_renders_at_every_size_without_panicking_and_leaves_the_column_gaps_empty() {
        let mut t = text();
        for (w, h) in SIZES {
            let l = layout(w, h);
            for (name, v) in states() {
                let mut c = Canvas::new(w, h);
                printer_screen(&mut c, &mut t, &v);
                assert_eq!((c.width(), c.height()), (w, h));
                // 列の間(余白)には何も描かれない = 長い文字が隣の列へはみ出していない
                let gaps = [
                    l.left.0 + l.left.2 + 2.0..l.center.0 - 2.0,
                    l.center.0 + l.center.2 + 2.0..l.right.0 - 2.0,
                ];
                for g in gaps {
                    let mut y = l.left.1 + 4.0;
                    while y < l.left.1 + l.left.3 - 4.0 {
                        for x in [g.start, (g.start + g.end) / 2.0, g.end - 1.0] {
                            assert!(is_bg(body_pixel(&c, x, y)), "{w}x{h} {name}: ({x},{y})");
                        }
                        y += 9.0;
                    }
                }
                // 右カラムの外(右の余白)にも描かない
                let rx = l.right.0 + l.right.2 + 2.0;
                if rx + 2.0 < w as f32 {
                    for y in [
                        l.right.1 + 10.0,
                        l.right.1 + l.right.3 / 2.0,
                        l.right.1 + l.right.3 - 6.0,
                    ] {
                        assert!(is_bg(body_pixel(&c, rx + 1.0, y)), "{w}x{h} {name}");
                    }
                }
            }
        }
    }

    #[test]
    fn different_states_draw_different_pictures() {
        let mut t = text();
        let mut render = |v: &PrinterView| {
            let mut c = Canvas::new(1920, 1080);
            printer_screen(&mut c, &mut t, v);
            c.pixmap.data().to_vec()
        };
        let all: Vec<_> = states().into_iter().map(|(n, v)| (n, render(&v))).collect();
        for (i, (a, da)) in all.iter().enumerate() {
            for (b, db) in &all[i + 1..] {
                assert_ne!(da, db, "{a} と {b} が同じ絵");
            }
        }
    }

    #[test]
    fn framed_center_is_used_only_while_printing() {
        let mut t = text();
        let framed = CenterView::Framed(FrameView {
            label: "カメラ".to_string(),
            content: FrameContent::Message("x".to_string()),
        });
        let idle = base(Phase::Idle { last: None });
        let idle_framed = PrinterView {
            center: framed,
            ..idle.clone()
        };
        let (mut a, mut b) = (Canvas::new(1920, 1080), Canvas::new(1920, 1080));
        printer_screen(&mut a, &mut t, &idle);
        printer_screen(&mut b, &mut t, &idle_framed);
        assert_eq!(a.pixmap.data(), b.pixmap.data(), "待機中は枠にしない");
    }

    #[test]
    fn frame_image_is_scaled_to_fit_inside_the_frame_and_centred() {
        let l = layout(1920, 1080);
        let frame = l.framed().frame;
        for src in [(640u32, 640u32), (100, 40), (4000, 3000), (1, 1)] {
            let mut p = Pixmap::new(src.0, src.1).unwrap();
            p.fill(tiny_skia::Color::from_rgba8(255, 0, 0, 255));
            let mut c = Canvas::new(1920, 1080);
            c.clear(rgba(0, 0, 0, 255));
            draw_image_fit(&mut c, &p, frame);
            let px = |x: f32, y: f32| body_pixel(&c, x, y);
            // 枠の中心は画像、枠の外は触らない
            assert_eq!(
                px(frame.0 + frame.2 / 2.0, frame.1 + frame.3 / 2.0)[0],
                255,
                "{src:?}"
            );
            assert_eq!(px(frame.0 - 3.0, frame.1 + frame.3 / 2.0), [0, 0, 0]);
            assert_eq!(
                px(frame.0 + frame.2 + 3.0, frame.1 + frame.3 / 2.0),
                [0, 0, 0]
            );
            assert_eq!(
                px(frame.0 + frame.2 / 2.0, frame.1 + frame.3 + 3.0),
                [0, 0, 0]
            );
            assert_eq!(px(frame.0 + frame.2 / 2.0, frame.1 - 3.0), [0, 0, 0]);
        }
    }

    #[test]
    fn alert_overlay_renders_through_alert_view_for_both_confirmations() {
        let mut t = text();
        for (w, h) in SIZES {
            for confirmed in [true, false] {
                let mut c = Canvas::new(w, h);
                let view: AlertView = alert(LONG_MSG, confirmed).into();
                crate::alert::overlay(&mut c, &mut t, &view);
                assert_eq!((c.width(), c.height()), (w, h));
                let accent = if confirmed { CRIT } else { GREY };
                let card = alert_card_rect(w, h);
                // 枠の色(上辺の中ほど)
                assert_eq!(
                    body_pixel(&c, card.0 + card.2 / 2.0, card.1 + 2.0),
                    [accent[0], accent[1], accent[2]],
                    "{w}x{h} {confirmed}"
                );
            }
        }
    }

    fn render_bytes(v: &PrinterView) -> Vec<u8> {
        let mut c = Canvas::new(2560, 1080);
        printer_screen(&mut c, &mut text(), v);
        c.pixmap.data().to_vec()
    }

    /// 切れた・空のスロットは、材質・色があっても通常とは違う絵になる(切れ と 空 も互いに違う)。
    #[test]
    fn runout_and_empty_slots_look_different_from_a_normal_slot() {
        let with = |state: SlotState| {
            let mut v = base(Phase::Printing(job("example.gcode")));
            if let Some(ace) = v.ace.as_mut() {
                ace.slots[0].state = state;
                ace.slots[0].material = Some("PETG".to_string());
            }
            render_bytes(&v)
        };
        let (normal, runout, empty) = (
            with(SlotState::Normal),
            with(SlotState::Runout),
            with(SlotState::Empty),
        );
        assert!(normal != runout && normal != empty && runout != empty);
    }

    /// 再開中は、一時停止中とは違う文言(同じ色)で描く。
    #[test]
    fn resuming_is_labelled_differently_from_paused() {
        let with = |paused: bool, resuming: bool| {
            let mut j = job("example.gcode");
            j.paused = paused;
            j.resuming = resuming;
            render_bytes(&base(Phase::Printing(j)))
        };
        let (running, paused, resuming) = (with(false, false), with(true, false), with(true, true));
        assert!(running != paused && paused != resuming && running != resuming);
    }

    #[test]
    fn filament_runout_heading() {
        assert_eq!(
            PrinterAlertKind::FilamentRunout.heading(),
            "フィラメント切れ"
        );
    }
}
