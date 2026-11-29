//! プリンタのレポートの解析と、`PrinterState` への合成。
//!
//! - 1 つのレポートを鍵ごとに独立して読む。型違い・範囲外の値は、その鍵だけ捨てる(ほかの鍵は残す)。
//! - 文字列は、ここで**1 回だけ**掃除する。順番は (1) 制御文字・双方向の制御文字・ゼロ幅の文字を除く →
//!   (2) 伏せる(知っている秘密との一致と、形での一致)→ (3) 長さで切る。`PrinterState` には掃除したあとの値
//!   だけを入れる。探索の文書・`info.urls`・`info.ip` は読まない。
//! - エラーの開閉と発生番号: レポートの `code` が整数で 0 / 200 以外のとき開き、同じ元から 0 / 200 が届くと閉じる。
//!   発生番号は呼び出し側が持つカウンタ(`&AtomicU64`)から 1 から振る(やり直しでも戻さない)。
//!
//! ACE の部分更新(`autoUpdateInfo`・`autoUpdateDryStatus`・`feedFilament`)は、届いた鍵だけを箱の id・スロットの
//! index ごとに合成する(`action` は見ない)。想定する形は `data.multi_color_box` が箱の配列(または 1 つの箱)で、
//! 箱は `id` を持つ。実機で確かめるまで、この形は PoC の資料(鍵の名前だけ)からの推定。

use serde_json::{Map, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// 伏せた部分の置き換え。
pub const MASK: &str = "***";

const MAX_FILENAME_CHARS: usize = 255;
const MAX_MSG_CHARS: usize = 200;
const MAX_MATERIAL_CHARS: usize = 16;
const MAX_TEXT_CHARS: usize = 64;
/// 知っている秘密のうち、これより短い値は一致で伏せない(1〜3 文字の値を全部の箇所で置き換えると、
/// 文章が壊れる。長い値と形での一致は、短さに関係なく効く)。
const MIN_SECRET_CHARS: usize = 4;
/// 箱は 4 つまで。
const MAX_BOXES: usize = 4;
/// スロットの index は 0〜7。
const MAX_SLOT_INDEX: i64 = 7;
/// 1 つの箱の `slots` のうち、読む要素の数(それ以降は読まない)。
const MAX_SLOT_ITEMS: usize = 16;
/// ジョブの `failed` のエラーに付けるコード(プリンタのコードではない)。
pub const JOB_FAILED_CODE: i64 = -1;

// ---- 掃除と伏せ ----

/// 文字列の掃除。知っている秘密の値(token・username・password・deviceId・IP)を持つ。`Debug` は値を出さない。
pub struct Redactor {
    secrets: Vec<String>,
}

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Redactor")
            .field("secrets", &self.secrets.len())
            .finish()
    }
}

/// 除く文字: 制御文字・双方向の制御・ゼロ幅・行/段落の区切り・ソフトハイフンなど。
fn is_stripped(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{061C}'
                | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{206F}'
                | '\u{FEFF}'
                | '\u{FFF9}'..='\u{FFFB}'
        )
}

impl Redactor {
    /// `secrets`: 知っている秘密の値(`handshake::known_secrets`)。空・短すぎる値は使わない。
    pub fn new<I, S>(secrets: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut v: Vec<String> = secrets
            .into_iter()
            .map(|s| s.as_ref().to_string())
            .filter(|s| s.chars().count() >= MIN_SECRET_CHARS)
            .collect();
        // 長いものから置き換える(ある秘密が別の秘密を含んでいても、残りが出ない)
        v.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        v.dedup();
        Self { secrets: v }
    }

    /// 秘密を持たない掃除(形での一致だけ)。
    pub fn without_secrets() -> Self {
        Self {
            secrets: Vec::new(),
        }
    }

    /// 掃除した文字列(制御文字を除く → 伏せる → `max_chars` で切る)。
    pub fn clean(&self, s: &str, max_chars: usize) -> String {
        self.clean_inner(s, max_chars, true)
    }

    fn clean_inner(&self, s: &str, max_chars: usize, ipv4_shape: bool) -> String {
        let stripped: String = s.chars().filter(|c| !is_stripped(*c)).collect();
        let mut text = stripped;
        for secret in &self.secrets {
            if text.contains(secret.as_str()) {
                text = text.replace(secret.as_str(), MASK);
            }
        }
        let text = redact_shapes(&text, ipv4_shape);
        text.chars().take(max_chars).collect()
    }

    /// 機種名・材質など、`[A-Za-z0-9 ._+-]` だけでできているときだけ使う値。違えば `None`(「不明」)。
    pub fn identifier(&self, s: &str, max_chars: usize) -> Option<String> {
        self.identifier_inner(s, max_chars, true)
    }

    /// ファームウェアの版。`2.4.6.7` のような 4 つの数字は IPv4 の形に見えるので、この項目だけ IPv4 の
    /// 形での一致を使わない(知っている IP との一致・ほかの形・文字の制限は同じに効く)。
    pub fn firmware(&self, s: &str) -> Option<String> {
        self.identifier_inner(s, MAX_TEXT_CHARS, false)
    }

    fn identifier_inner(&self, s: &str, max_chars: usize, ipv4_shape: bool) -> Option<String> {
        let cleaned = self.clean_inner(s, max_chars, ipv4_shape);
        let t = cleaned.trim();
        let ok = !t.is_empty()
            && t.bytes().all(|b| {
                b.is_ascii_alphanumeric() || matches!(b, b' ' | b'.' | b'_' | b'+' | b'-')
            });
        ok.then(|| t.to_string())
    }
}

/// 形での一致を伏せる: `://` を含む語 → MAC → IPv6 → IPv4 → 英数字が 16 文字以上続く部分。
fn redact_shapes(s: &str, ipv4: bool) -> String {
    let s = redact_url_words(s);
    let s = redact_macs(&s);
    let s = redact_ipv6(&s);
    let s = if ipv4 { redact_ipv4(&s) } else { s };
    redact_long_alnum(&s)
}

fn redact_url_words(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        if word.contains("://") {
            out.push_str(MASK);
        } else {
            out.push_str(word);
        }
        word.clear();
    };
    for c in s.chars() {
        if c.is_whitespace() {
            flush(&mut word, &mut out);
            out.push(c);
        } else {
            word.push(c);
        }
    }
    flush(&mut word, &mut out);
    out
}

fn is_hex2(c: &[char], i: usize) -> bool {
    c.get(i).is_some_and(char::is_ascii_hexdigit)
        && c.get(i + 1).is_some_and(char::is_ascii_hexdigit)
}

/// `i` から始まる MAC(`aa:bb:cc:dd:ee:ff`・`aa-bb-…`・`aabb.ccdd.eeff`)の長さ。前後が英数字なら MAC とみなさない。
fn mac_len_at(c: &[char], i: usize) -> Option<usize> {
    if i > 0 && c.get(i - 1).is_some_and(char::is_ascii_alphanumeric) {
        return None;
    }
    let len = if let Some(&sep) = c.get(i + 2).filter(|s| matches!(**s, ':' | '-')) {
        let ok = (0..6).all(|g| is_hex2(c, i + g * 3))
            && (0..5).all(|g| c.get(i + g * 3 + 2) == Some(&sep));
        ok.then_some(17)
    } else {
        let hex4 = |p: usize| (0..4).all(|k| c.get(p + k).is_some_and(char::is_ascii_hexdigit));
        let ok = hex4(i)
            && c.get(i + 4) == Some(&'.')
            && hex4(i + 5)
            && c.get(i + 9) == Some(&'.')
            && hex4(i + 10);
        ok.then_some(14)
    }?;
    if c.get(i + len).is_some_and(char::is_ascii_alphanumeric) {
        return None;
    }
    Some(len)
}

fn redact_macs(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < c.len() {
        if let Some(n) = mac_len_at(&c, i) {
            out.push_str(MASK);
            i += n;
        } else {
            out.push(c[i]);
            i += 1;
        }
    }
    out
}

/// IPv6: 16 進・`:`・`.` の連続のうち、`::` を含む、または `:` が 7 つ以上あるもの(時刻 `12:34:56` は伏せない)。
fn redact_ipv6(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let in_run = |ch: char| ch.is_ascii_hexdigit() || ch == ':' || ch == '.';
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < c.len() {
        if in_run(c[i]) {
            let mut j = i;
            while j < c.len() && in_run(c[j]) {
                j += 1;
            }
            let run: String = c[i..j].iter().collect();
            let colons = run.matches(':').count();
            let has_digit = run.chars().any(|ch| ch.is_ascii_hexdigit());
            if has_digit && colons >= 2 && (run.contains("::") || colons >= 7) {
                out.push_str(MASK);
            } else {
                out.push_str(&run);
            }
            i = j;
        } else {
            out.push(c[i]);
            i += 1;
        }
    }
    out
}

/// `i` から始まる IPv4 の形(1〜3 桁の数字 4 つを `.` でつないだもの)の長さ。直前が数字なら始めない。
fn ipv4_len_at(c: &[char], i: usize) -> Option<usize> {
    if i > 0 && c.get(i - 1).is_some_and(char::is_ascii_digit) {
        return None;
    }
    let mut p = i;
    for g in 0..4 {
        let start = p;
        while c.get(p).is_some_and(char::is_ascii_digit) && p - start < 3 {
            p += 1;
        }
        if p == start {
            return None;
        }
        if g < 3 {
            if c.get(p) != Some(&'.') {
                return None;
            }
            p += 1;
        }
    }
    if c.get(p).is_some_and(char::is_ascii_digit) {
        return None;
    }
    Some(p - i)
}

fn redact_ipv4(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < c.len() {
        if c[i].is_ascii_digit()
            && let Some(n) = ipv4_len_at(&c, i)
        {
            out.push_str(MASK);
            i += n;
            continue;
        }
        out.push(c[i]);
        i += 1;
    }
    out
}

fn redact_long_alnum(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < c.len() {
        if c[i].is_ascii_alphanumeric() {
            let mut j = i;
            while j < c.len() && c[j].is_ascii_alphanumeric() {
                j += 1;
            }
            if j - i >= 16 {
                out.push_str(MASK);
            } else {
                out.extend(&c[i..j]);
            }
            i = j;
        } else {
            out.push(c[i]);
            i += 1;
        }
    }
    out
}

// ---- 状態の型 ----

/// 現在の温度と目標。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Temp {
    pub current: Option<i32>,
    pub target: Option<i32>,
}

/// ジョブの終わり方。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobEnd {
    Finished,
    /// 停止・取り消し
    Stopped,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub filename: Option<String>,
    /// プリンタの原文(掃除したもの)
    pub state: Option<String>,
    /// 既知の値(1〜7・9)だけ。0 や不明は前の値のまま(同じジョブの間)
    pub print_status: Option<u8>,
    pub progress: Option<u8>,
    pub curr_layer: Option<u32>,
    pub total_layers: Option<u32>,
    /// 分
    pub print_time_min: Option<u32>,
    pub remain_time_min: Option<u32>,
    pub paused: bool,
    /// `None` なら終わっていない
    pub end: Option<JobEnd>,
}

impl Job {
    /// 終了予定。`now` に残り時間(分)を足す。計算が溢れたら `None`。
    pub fn eta(&self, now: SystemTime) -> Option<SystemTime> {
        let secs = u64::from(self.remain_time_min?).checked_mul(60)?;
        now.checked_add(Duration::from_secs(secs))
    }

    /// 層の進み(0〜1)。`total_layers` が 0・不明なら `None`。
    pub fn layer_ratio(&self) -> Option<f32> {
        let total = self.total_layers.filter(|t| *t > 0)?;
        let cur = self.curr_layer?;
        Some((cur as f32 / total as f32).clamp(0.0, 1.0))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Drying {
    pub status: Option<u8>,
    pub target_temp: Option<i32>,
    pub duration_min: Option<u32>,
    pub remain_min: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AceSlot {
    pub index: u8,
    /// 材質(`[A-Za-z0-9 ._+-]` だけ、16 文字まで)。違えば `None`
    pub material: Option<String>,
    pub color: Option<[u8; 3]>,
    pub status: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AceBox {
    pub id: u8,
    /// 給紙中のスロット。`-1`(無し)は `None`
    pub loaded_slot: Option<u8>,
    pub temp: Option<i32>,
    pub drying: Drying,
    /// index 順
    pub slots: Vec<AceSlot>,
}

/// エラーの元。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ErrorSource {
    /// レポートの種類(`info` / `tempature` / `multiColorBox` / `print`)の `code`
    Report(ReportKind),
    /// ACE の `feed_status.code`(箱をまとめて元の 1 つ)
    AceFeed,
    /// ジョブの `failed`
    JobFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReportKind {
    Info,
    Tempature,
    MultiColorBox,
    Print,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrinterError {
    pub source: ErrorSource,
    pub code: i64,
    /// プリンタの原文(掃除して伏せたもの。200 文字まで)
    pub msg: String,
    pub occurrence: u64,
    pub opened_at: SystemTime,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct PrinterState {
    pub model_name: Option<String>,
    pub firmware: Option<String>,
    /// `free` / `busy`(原文)
    pub printer_state: Option<String>,
    pub job: Option<Job>,
    pub last_job: Option<Job>,
    pub nozzle: Temp,
    pub bed: Temp,
    /// 箱は 4 つまで、id 順
    pub ace: Vec<AceBox>,
    /// 開いているエラー(元ごとに 1 つ)
    pub errors: Vec<PrinterError>,
}

// ---- 合成 ----

/// レポートの種類(件数の集計用。名前は固定の一覧だけで、プリンタの文字列は入らない)。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReportType {
    Info,
    Tempature,
    MultiColorBox,
    Print,
    Peripherie,
    Other,
}

impl ReportType {
    fn from_name(s: &str) -> Self {
        match s {
            "info" => Self::Info,
            "tempature" => Self::Tempature,
            "multiColorBox" => Self::MultiColorBox,
            "print" => Self::Print,
            "peripherie" => Self::Peripherie,
            _ => Self::Other,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Tempature => "tempature",
            Self::MultiColorBox => "multiColorBox",
            Self::Print => "print",
            Self::Peripherie => "peripherie",
            Self::Other => "other",
        }
    }
}

/// 合成の結果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// 捨てた(JSON が不正・オブジェクトでない・`type` が無いか空・ack `{"msgid":""}`)
    Dropped,
    Applied(Applied),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub report: ReportType,
    /// `info` で `data` がオブジェクトだったもの(「有効な `info`」。STALE の起点・状態が取れた印)
    pub valid_info: bool,
    /// `peripherie` の `camera == 1` か(届かなければ `None`)
    pub camera_present: Option<bool>,
    /// このレポートで開いたエラーの発生番号
    pub opened: Vec<u64>,
    /// このレポートで閉じたエラーの発生番号
    pub closed: Vec<u64>,
}

/// 合成に要るもの。
pub struct ApplyCtx<'a> {
    pub redactor: &'a Redactor,
    /// 発生番号のカウンタ(呼び出し側が持つ。やり直しでも戻さない)。最初の発生は 1
    pub occurrences: &'a AtomicU64,
    pub now: SystemTime,
}

fn int_value(v: &Value) -> Option<i64> {
    let Value::Number(n) = v else {
        return None;
    };
    if let Some(i) = n.as_i64() {
        return Some(i);
    }
    if let Some(u) = n.as_u64() {
        return i64::try_from(u).ok();
    }
    // 小数は丸める(温度・進捗が小数で届いても読む)
    let f = n.as_f64()?;
    (f.is_finite() && f.abs() < 1e15).then(|| f.round() as i64)
}

/// 整数だけ(小数・文字列・真偽値は `None`)。エラーの `code` に使う。
fn strict_int(v: &Value) -> Option<i64> {
    let Value::Number(n) = v else {
        return None;
    };
    n.as_i64()
        .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok()))
}

fn int_in(v: Option<&Value>, lo: i64, hi: i64) -> Option<i64> {
    v.and_then(int_value).filter(|n| (lo..=hi).contains(n))
}

fn u8_in(v: Option<&Value>, lo: i64, hi: i64) -> Option<u8> {
    int_in(v, lo, hi).and_then(|n| u8::try_from(n).ok())
}

fn u32_in(v: Option<&Value>, hi: i64) -> Option<u32> {
    int_in(v, 0, hi).and_then(|n| u32::try_from(n).ok())
}

fn temp_value(v: Option<&Value>) -> Option<i32> {
    int_in(v, -50, 500).and_then(|n| i32::try_from(n).ok())
}

fn text(v: Option<&Value>, r: &Redactor, max: usize) -> Option<String> {
    let Value::String(s) = v? else {
        return None;
    };
    let c = r.clean(s, max);
    (!c.is_empty()).then_some(c)
}

fn rgb(v: Option<&Value>) -> Option<[u8; 3]> {
    let a = v?.as_array()?;
    if !(3..=4).contains(&a.len()) {
        return None;
    }
    let ch = |i: usize| u8_in(a.get(i), 0, 255);
    Some([ch(0)?, ch(1)?, ch(2)?])
}

/// ジョブの終わりの判定(POC-009 §3.2)。`state` が終わりの語、または `print_status` が 2 / 3。
fn job_end(state: Option<&str>, print_status: Option<u8>) -> Option<JobEnd> {
    if let Some(s) = state {
        match s.to_ascii_lowercase().as_str() {
            "finished" => return Some(JobEnd::Finished),
            "stopped" | "stoped" | "canceled" | "cancelled" => return Some(JobEnd::Stopped),
            "failed" => return Some(JobEnd::Failed),
            _ => {}
        }
    }
    match print_status {
        Some(2) => Some(JobEnd::Finished),
        Some(3) => Some(JobEnd::Stopped),
        _ => None,
    }
}

/// `state` が `success` と `done` のどちらでも同じ(完了)として扱う。
pub fn state_is_done(s: &str) -> bool {
    matches!(s, "success" | "done")
}

fn parse_job(v: &Value, prev: Option<&Job>, r: &Redactor) -> Option<Job> {
    let o = v.as_object()?;
    let filename = text(o.get("filename"), r, MAX_FILENAME_CHARS);
    let state = text(o.get("state"), r, MAX_TEXT_CHARS);
    // 0 や不明な値は「前の値のまま」。ただし同じジョブで、前のジョブが終わっていない間だけ
    // (終わったジョブの値を、次のジョブに持ち越さない)
    let known = int_in(o.get("print_status"), 1, 9)
        .filter(|n| *n != 8)
        .and_then(|n| u8::try_from(n).ok());
    let print_status = known.or_else(|| {
        prev.filter(|p| p.end.is_none() && p.filename == filename)
            .and_then(|p| p.print_status)
    });
    let paused = int_in(o.get("pause"), 0, 1) == Some(1)
        || state
            .as_deref()
            .is_some_and(|s| s.eq_ignore_ascii_case("paused"));
    let end = job_end(state.as_deref(), print_status);
    Some(Job {
        filename,
        state,
        print_status,
        progress: u8_in(o.get("progress"), 0, 100),
        curr_layer: u32_in(o.get("curr_layer"), 1_000_000),
        total_layers: u32_in(o.get("total_layers"), 1_000_000),
        print_time_min: u32_in(o.get("print_time"), 100_000),
        remain_time_min: u32_in(o.get("remain_time"), 100_000),
        paused,
        end,
    })
}

fn merge_temp(t: &mut Temp, cur: Option<&Value>, target: Option<&Value>) {
    if let Some(v) = temp_value(cur) {
        t.current = Some(v);
    }
    if let Some(v) = temp_value(target) {
        t.target = Some(v);
    }
}

fn merge_temps(state: &mut PrinterState, o: &Map<String, Value>) {
    merge_temp(
        &mut state.nozzle,
        o.get("curr_nozzle_temp"),
        o.get("target_nozzle_temp"),
    );
    merge_temp(
        &mut state.bed,
        o.get("curr_hotbed_temp"),
        o.get("target_hotbed_temp"),
    );
}

fn merge_info(state: &mut PrinterState, d: &Map<String, Value>, r: &Redactor) {
    // 機種名は `model`、無ければ `printerName`
    if let Some(name) = ["model", "printerName"]
        .iter()
        .find_map(|k| match d.get(*k) {
            Some(Value::String(s)) => r.identifier(s, MAX_TEXT_CHARS),
            _ => None,
        })
    {
        state.model_name = Some(name);
    }
    if let Some(Value::String(s)) = d.get("version")
        && let Some(fw) = r.firmware(s)
    {
        state.firmware = Some(fw);
    }
    if let Some(s) = text(d.get("state"), r, MAX_TEXT_CHARS) {
        state.printer_state = Some(s);
    }
    if let Some(Value::Object(t)) = d.get("temp") {
        merge_temps(state, t);
    }
    match d.get("last_project") {
        Some(Value::Null) => state.last_job = None,
        Some(v @ Value::Object(_)) => {
            if let Some(j) = parse_job(v, state.last_job.as_ref(), r) {
                state.last_job = Some(j);
            }
        }
        _ => {}
    }
}

// ACE の合成

fn merge_drying(dst: &mut Drying, v: Option<&Value>) {
    let Some(Value::Object(o)) = v else {
        return;
    };
    if let Some(n) = u8_in(o.get("status"), 0, 255) {
        dst.status = Some(n);
    }
    if let Some(n) = temp_value(o.get("target_temp")) {
        dst.target_temp = Some(n);
    }
    if let Some(n) = u32_in(o.get("duration"), 100_000) {
        dst.duration_min = Some(n);
    }
    if let Some(n) = u32_in(o.get("remain_time"), 100_000) {
        dst.remain_min = Some(n);
    }
}

fn merge_slot(slots: &mut Vec<AceSlot>, v: &Value, r: &Redactor) {
    let Some(o) = v.as_object() else {
        return;
    };
    let Some(index) = u8_in(o.get("index"), 0, MAX_SLOT_INDEX) else {
        return;
    };
    let pos = match slots.iter().position(|s| s.index == index) {
        Some(p) => p,
        None => {
            slots.push(AceSlot {
                index,
                material: None,
                color: None,
                status: None,
            });
            slots.len() - 1
        }
    };
    let Some(slot) = slots.get_mut(pos) else {
        return;
    };
    if let Some(Value::String(s)) = o.get("type")
        && let Some(m) = r.identifier(s, MAX_MATERIAL_CHARS)
    {
        slot.material = Some(m);
    }
    if let Some(c) = rgb(o.get("color")) {
        slot.color = Some(c);
    }
    if let Some(n) = u8_in(o.get("status"), 0, 255) {
        slot.status = Some(n);
    }
}

fn merge_box(ace: &mut Vec<AceBox>, v: &Value, r: &Redactor) -> Option<i64> {
    let o = v.as_object()?;
    let id = u8_in(o.get("id"), 0, 255)?;
    let pos = match ace.iter().position(|b| b.id == id) {
        Some(p) => p,
        None => {
            if ace.len() >= MAX_BOXES {
                return None;
            }
            ace.push(AceBox {
                id,
                loaded_slot: None,
                temp: None,
                drying: Drying::default(),
                slots: Vec::new(),
            });
            ace.len() - 1
        }
    };
    let b = ace.get_mut(pos)?;
    if let Some(n) = int_in(o.get("loaded_slot"), -1, MAX_SLOT_INDEX) {
        b.loaded_slot = u8::try_from(n).ok();
    }
    if let Some(n) = temp_value(o.get("temp")) {
        b.temp = Some(n);
    }
    merge_drying(&mut b.drying, o.get("drying_status"));
    if let Some(Value::Array(slots)) = o.get("slots") {
        for s in slots.iter().take(MAX_SLOT_ITEMS) {
            merge_slot(&mut b.slots, s, r);
        }
        b.slots.sort_by_key(|s| s.index);
    }
    o.get("feed_status")
        .and_then(Value::as_object)
        .and_then(|f| f.get("code"))
        .and_then(strict_int)
}

const BOX_KEYS: [&str; 5] = [
    "loaded_slot",
    "feed_status",
    "drying_status",
    "temp",
    "slots",
];

/// `data` から箱を取り出して合成する。戻りは `feed_status.code` のうち「元の 1 つ」の値
/// (エラーの code があればその最初のもの、無くて OK の code だけなら 200、1 つも無ければ `None`)。
fn merge_ace(ace: &mut Vec<AceBox>, data: &Value, r: &Redactor) -> Option<i64> {
    let o = data.as_object()?;
    let mut codes = Vec::new();
    match o.get("multi_color_box") {
        Some(Value::Array(boxes)) => {
            for b in boxes.iter().take(MAX_BOXES * 2) {
                codes.extend(merge_box(ace, b, r));
            }
        }
        Some(b @ Value::Object(_)) => codes.extend(merge_box(ace, b, r)),
        // 箱が `data` そのものの形(`id` と部分の鍵だけ)
        _ if o.contains_key("id") && BOX_KEYS.iter().any(|k| o.contains_key(*k)) => {
            codes.extend(merge_box(ace, data, r));
        }
        _ => {}
    }
    ace.sort_by_key(|b| b.id);
    codes
        .iter()
        .copied()
        .find(|c| !matches!(c, 0 | 200))
        .or_else(|| codes.first().map(|_| 200))
}

// エラーの開閉

fn update_error(
    state: &mut PrinterState,
    source: ErrorSource,
    code: Option<i64>,
    msg: &str,
    ctx: &ApplyCtx<'_>,
    out: &mut Applied,
) {
    let Some(code) = code else {
        return;
    };
    let pos = state.errors.iter().position(|e| e.source == source);
    if matches!(code, 0 | 200) {
        if let Some(p) = pos {
            out.closed.push(state.errors.remove(p).occurrence);
        }
        return;
    }
    match pos {
        // 同じ元・同じコードは続き(発生番号はそのまま。原文だけ最新にする)
        Some(p) if state.errors.get(p).is_some_and(|e| e.code == code) => {
            if let Some(e) = state.errors.get_mut(p)
                && !msg.is_empty()
            {
                e.msg = msg.to_string();
            }
            return;
        }
        // 同じ元でコードが変わったら、閉じて新しい発生として開く
        Some(p) => out.closed.push(state.errors.remove(p).occurrence),
        None => {}
    }
    let occurrence = ctx
        .occurrences
        .fetch_add(1, Ordering::Relaxed)
        .saturating_add(1);
    state.errors.push(PrinterError {
        source,
        code,
        msg: msg.to_string(),
        occurrence,
        opened_at: ctx.now,
    });
    out.opened.push(occurrence);
}

/// 1 つのレポート(MQTT の PUBLISH の本文)を `state` に合成する。
/// ack(`{"msgid":""}`)と `type` が空・無いものは捨てる。
pub fn apply_report(state: &mut PrinterState, payload: &[u8], ctx: &ApplyCtx<'_>) -> Outcome {
    let Ok(root) = serde_json::from_slice::<Value>(payload) else {
        return Outcome::Dropped;
    };
    let Some(obj) = root.as_object() else {
        return Outcome::Dropped;
    };
    let ty = match obj.get("type") {
        Some(Value::String(s)) if !s.is_empty() => s.as_str(),
        _ => return Outcome::Dropped,
    };
    let report = ReportType::from_name(ty);
    let code = obj.get("code").and_then(strict_int);
    let msg = text(obj.get("msg"), ctx.redactor, MAX_MSG_CHARS).unwrap_or_default();
    let data = obj.get("data");
    let r = ctx.redactor;
    let mut out = Applied {
        report,
        valid_info: false,
        camera_present: None,
        opened: vec![],
        closed: vec![],
    };

    match report {
        ReportType::Info => {
            if let Some(Value::Object(d)) = data {
                out.valid_info = true;
                merge_info(state, d, r);
                match d.get("project") {
                    Some(Value::Null) => state.job = None,
                    Some(v @ Value::Object(_)) => {
                        if let Some(j) = parse_job(v, state.job.as_ref(), r) {
                            state.job = Some(j);
                        }
                    }
                    _ => {}
                }
                // ジョブの failed: 開くのは今のジョブが failed のとき。project = null か、failed でない
                // ジョブ(次のジョブ)が来たら閉じる。`project` の鍵が無い・型が違うときは動かさない
                match d.get("project") {
                    Some(Value::Null) => {
                        update_error(state, ErrorSource::JobFailed, Some(0), "", ctx, &mut out);
                    }
                    Some(Value::Object(_)) => {
                        let failed = state
                            .job
                            .as_ref()
                            .is_some_and(|j| j.end == Some(JobEnd::Failed));
                        let c = if failed { JOB_FAILED_CODE } else { 0 };
                        update_error(state, ErrorSource::JobFailed, Some(c), "", ctx, &mut out);
                    }
                    _ => {}
                }
            }
            update_error(
                state,
                ErrorSource::Report(ReportKind::Info),
                code,
                &msg,
                ctx,
                &mut out,
            );
        }
        ReportType::Tempature => {
            if let Some(Value::Object(d)) = data {
                merge_temps(state, d);
            }
            update_error(
                state,
                ErrorSource::Report(ReportKind::Tempature),
                code,
                &msg,
                ctx,
                &mut out,
            );
        }
        ReportType::MultiColorBox => {
            let feed = data.and_then(|d| merge_ace(&mut state.ace, d, r));
            update_error(
                state,
                ErrorSource::Report(ReportKind::MultiColorBox),
                code,
                &msg,
                ctx,
                &mut out,
            );
            update_error(state, ErrorSource::AceFeed, feed, "", ctx, &mut out);
        }
        ReportType::Print => {
            // 中身と届く条件は実機で見ていない。ジョブの正は `info.project` なので、エラーの `code` だけ見る
            update_error(
                state,
                ErrorSource::Report(ReportKind::Print),
                code,
                &msg,
                ctx,
                &mut out,
            );
        }
        ReportType::Peripherie => {
            if let Some(Value::Object(d)) = data {
                let cam = d
                    .get("camera")
                    .or_else(|| d.get("peripherie").and_then(|p| p.get("camera")))
                    .and_then(int_value);
                out.camera_present = cam.map(|n| n == 1);
            }
        }
        ReportType::Other => {}
    }
    Outcome::Applied(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const TOKEN: &str = "TESTTOKEN0123456789ABCDEFGHIJKLM";
    const DEVICE_ID: &str = "00112233445566778899aabbccddeeff";
    const USER: &str = "TESTUSER";
    const PASS: &str = "TESTPASS";
    const IP: &str = "192.0.2.10";

    fn redactor() -> Redactor {
        Redactor::new([TOKEN, DEVICE_ID, USER, PASS, IP])
    }

    struct Rig {
        state: PrinterState,
        redactor: Redactor,
        counter: AtomicU64,
    }

    impl Rig {
        fn new() -> Self {
            Self {
                state: PrinterState::default(),
                redactor: redactor(),
                counter: AtomicU64::new(0),
            }
        }

        fn apply(&mut self, v: Value) -> Outcome {
            self.apply_bytes(v.to_string().as_bytes())
        }

        fn apply_bytes(&mut self, b: &[u8]) -> Outcome {
            let ctx = ApplyCtx {
                redactor: &self.redactor,
                occurrences: &self.counter,
                now: SystemTime::UNIX_EPOCH + Duration::from_secs(1_000),
            };
            apply_report(&mut self.state, b, &ctx)
        }
    }

    /// 付録 A の `info`(ファイル名は例の名前のまま)
    fn info_sample() -> Value {
        json!({
         "type": "info", "action": "report", "timestamp": 1000,
         "msgid": "00000000-0000-4000-8000-000000000001", "state": "done", "code": 200, "msg": "done",
         "data": {
          "printerName": "Anycubic Kobra 3",
          "project": {
           "remain_time": 536, "curr_layer": 231, "total_layers": 712, "supplies_usage": 44167,
           "print_time": 288, "progress": 38, "state": "printing", "print_status": 1,
           "filename": "example-part.gcode.3mf", "pause": 0, "project_type": 2, "task_id": -1,
           "localtask": "", "task_settings": {"camera_timelapse": 0}, "print_speed_mode": null
          },
          "last_project": {
           "remain_time": 0, "curr_layer": 23, "total_layers": 23, "supplies_usage": 3566,
           "print_time": 31, "progress": 100, "state": "finished", "print_status": 2,
           "filename": "example-previous.gcode.3mf", "pause": 0, "project_type": 2, "task_id": -1,
           "localtask": "", "task_settings": {"camera_timelapse": 0}, "print_speed_mode": null
          },
          "model": "Anycubic Kobra 3", "version": "2.4.6.7", "state": "busy",
          "temp": {"curr_hotbed_temp": 80, "curr_nozzle_temp": 239, "target_hotbed_temp": 80, "target_nozzle_temp": 240},
          "print_speed_mode": 2, "fan_speed_pct": 9, "aux_fan_speed_pct": 0, "box_fan_level": 0,
          "features": {"auto_leveling_support": true}
         }
        })
    }

    fn tempature_sample() -> Value {
        json!({"type": "tempature", "action": "query", "timestamp": 1001,
         "msgid": "00000000-0000-4000-8000-000000000002", "state": "done", "code": 200, "msg": "",
         "data": {"curr_hotbed_temp": 80, "curr_nozzle_temp": 240, "target_hotbed_temp": 80, "target_nozzle_temp": 240}})
    }

    fn slot(index: i64, ty: &str, color: [i64; 3]) -> Value {
        json!({"index": index, "sku": "", "type": ty, "color": color, "edit_status": 1, "status": 5,
               "color_group": null, "icon_type": 0, "consumables_percent": 0})
    }

    fn box_sample() -> Value {
        json!({
         "type": "multiColorBox", "action": "getInfo", "timestamp": 1002,
         "msgid": "00000000-0000-4000-8000-000000000003", "state": "success", "code": 200, "msg": "done",
         "data": {"head_tools_model": 0, "multi_color_box": [{
           "id": 0, "status": 1, "model_id": 40001, "auto_feed": 0, "loaded_slot": 1,
           "feed_status": {"code": 200, "type": -1, "current_status": -1, "slot_index": -1},
           "temp": 27, "humidity": 0,
           "drying_status": {"status": 0, "target_temp": 0, "duration": 0, "remain_time": 0},
           "slots": [slot(0, "PETG", [255,255,255]), slot(1, "PETG", [117,120,123]),
                     slot(2, "PLA", [33,39,33]), slot(3, "PLA", [255,255,255])]
         }]}
        })
    }

    fn applied(o: Outcome) -> Applied {
        match o {
            Outcome::Applied(a) => a,
            Outcome::Dropped => panic!("捨てられた"),
        }
    }

    // ---- AC1 ----

    #[test]
    fn info_sample_gives_job_temps_and_names() {
        let mut rig = Rig::new();
        let a = applied(rig.apply(info_sample()));
        assert!(a.valid_info && a.report == ReportType::Info && a.opened.is_empty());
        let s = &rig.state;
        let job = s.job.as_ref().unwrap();
        assert_eq!(job.filename.as_deref(), Some("example-part.gcode.3mf"));
        assert_eq!(job.state.as_deref(), Some("printing"));
        assert_eq!(job.print_status, Some(1));
        assert_eq!(
            (job.progress, job.curr_layer, job.total_layers),
            (Some(38), Some(231), Some(712))
        );
        assert_eq!(
            (job.print_time_min, job.remain_time_min),
            (Some(288), Some(536))
        );
        assert!(!job.paused && job.end.is_none());
        let last = s.last_job.as_ref().unwrap();
        assert_eq!(last.end, Some(JobEnd::Finished));
        assert_eq!(last.filename.as_deref(), Some("example-previous.gcode.3mf"));
        assert_eq!(s.model_name.as_deref(), Some("Anycubic Kobra 3"));
        // 4 つの数字の版(IPv4 の形)も、ファームウェアでは残る
        assert_eq!(s.firmware.as_deref(), Some("2.4.6.7"));
        assert_eq!(s.printer_state.as_deref(), Some("busy"));
        assert_eq!(
            s.nozzle,
            Temp {
                current: Some(239),
                target: Some(240)
            }
        );
        assert_eq!(
            s.bed,
            Temp {
                current: Some(80),
                target: Some(80)
            }
        );
        assert!(s.errors.is_empty());
        // 終了予定
        let now = SystemTime::UNIX_EPOCH;
        assert_eq!(job.eta(now), Some(now + Duration::from_secs(536 * 60)));
        assert_eq!(job.layer_ratio().map(|r| (r * 1000.0).round()), Some(324.0));
    }

    #[test]
    fn tempature_and_acesample() {
        let mut rig = Rig::new();
        rig.apply(info_sample());
        rig.apply(tempature_sample());
        assert_eq!(
            rig.state.nozzle,
            Temp {
                current: Some(240),
                target: Some(240)
            }
        );
        let a = applied(rig.apply(box_sample()));
        assert_eq!(a.report, ReportType::MultiColorBox);
        let b = &rig.state.ace[0];
        assert_eq!((b.id, b.loaded_slot, b.temp), (0, Some(1), Some(27)));
        assert_eq!(
            b.drying,
            Drying {
                status: Some(0),
                target_temp: Some(0),
                duration_min: Some(0),
                remain_min: Some(0)
            }
        );
        let mats: Vec<_> = b
            .slots
            .iter()
            .map(|s| (s.index, s.material.as_deref().unwrap(), s.color.unwrap()))
            .collect();
        assert_eq!(
            mats,
            [
                (0, "PETG", [255, 255, 255]),
                (1, "PETG", [117, 120, 123]),
                (2, "PLA", [33, 39, 33]),
                (3, "PLA", [255, 255, 255])
            ]
        );
        assert!(rig.state.errors.is_empty());
    }

    #[test]
    fn missing_wrong_typed_and_out_of_range_keys_drop_only_that_key() {
        let mut rig = Rig::new();
        let mut v = info_sample();
        {
            let p = &mut v["data"]["project"];
            p["progress"] = json!("38");
            p["curr_layer"] = json!(99_999_999_999u64);
            p["total_layers"] = json!(0);
            p["remain_time"] = json!(99_999_999);
            p["print_time"] = json!(-5);
            p["pause"] = json!("x");
            p.as_object_mut().unwrap().remove("filename");
        }
        v["data"]["temp"]["curr_nozzle_temp"] = json!(9999);
        v["data"]["temp"]["target_nozzle_temp"] = json!(null);
        v["data"]["model"] = json!(12);
        v["data"]["version"] = json!(["x"]);
        let a = applied(rig.apply(v));
        assert!(a.valid_info);
        let job = rig.state.job.as_ref().unwrap();
        assert_eq!(job.progress, None);
        assert_eq!(job.curr_layer, None);
        assert_eq!(job.total_layers, Some(0)); // 0 は範囲内(割り算は layer_ratio が守る)
        assert_eq!(job.layer_ratio(), None);
        assert_eq!(job.remain_time_min, None);
        assert_eq!(job.eta(SystemTime::UNIX_EPOCH), None);
        assert_eq!(job.print_time_min, None);
        assert!(!job.paused);
        assert_eq!(job.filename, None);
        // ほかの鍵は残る
        assert_eq!(job.state.as_deref(), Some("printing"));
        assert_eq!(job.print_status, Some(1));
        assert_eq!(
            rig.state.nozzle,
            Temp {
                current: None,
                target: None
            }
        );
        assert_eq!(
            rig.state.bed,
            Temp {
                current: Some(80),
                target: Some(80)
            }
        );
        // `model` が型違いでも `printerName` から読む
        assert_eq!(rig.state.model_name.as_deref(), Some("Anycubic Kobra 3"));
        assert_eq!(rig.state.firmware, None);
        assert_eq!(rig.state.printer_state.as_deref(), Some("busy"));
        assert_eq!(
            rig.state.last_job.as_ref().unwrap().end,
            Some(JobEnd::Finished)
        );
    }

    #[test]
    fn broken_reports_never_panic_and_garbage_is_dropped() {
        let mut rig = Rig::new();
        rig.apply(info_sample());
        let before = rig.state.clone();
        for raw in [
            &b""[..],
            b"not json",
            b"[]",
            b"1",
            b"null",
            b"\"info\"",
            b"{}",
            br#"{"msgid":""}"#,
            br#"{"type":""}"#,
            br#"{"type":5,"data":{}}"#,
            br#"{"type":null}"#,
        ] {
            assert_eq!(
                rig.apply_bytes(raw),
                Outcome::Dropped,
                "{}",
                String::from_utf8_lossy(raw)
            );
        }
        assert_eq!(rig.state, before);
        // data の型がおかしい info / 深い入れ子 / 巨大な配列
        for data in [
            json!(null),
            json!(5),
            json!("x"),
            json!([1, 2]),
            json!({"project": 5}),
            json!({"project": []}),
        ] {
            let a = applied(rig.apply(json!({"type": "info", "code": 200, "data": data})));
            assert_eq!(a.report, ReportType::Info);
        }
        assert_eq!(rig.state.job, before.job);
        let deep = format!("{}{}", "[".repeat(5000), "]".repeat(5000));
        assert_eq!(rig.apply_bytes(deep.as_bytes()), Outcome::Dropped);
        let boxes: Vec<Value> = (0..1000)
            .map(|i| json!({"id": i % 300, "slots": [slot(i, "PLA", [1, 2, 3])]}))
            .collect();
        rig.apply(json!({"type": "multiColorBox", "data": {"multi_color_box": boxes}}));
        assert!(rig.state.ace.len() <= MAX_BOXES);
        // 型が合わないレポートの種類はそのまま 'Other'
        assert_eq!(
            applied(rig.apply(json!({"type": "fan", "data": {}}))).report,
            ReportType::Other
        );
    }

    #[test]
    fn project_null_clears_the_job_and_status_zero_keeps_the_previous_value() {
        let mut rig = Rig::new();
        rig.apply(info_sample());
        // print_status = 0: 前の値のまま
        let mut v = info_sample();
        v["data"]["project"]["print_status"] = json!(0);
        rig.apply(v);
        assert_eq!(rig.state.job.as_ref().unwrap().print_status, Some(1));
        // 不明な値(8・99・文字列)も同じ
        for ps in [json!(8), json!(99), json!("1"), json!(null), json!(-1)] {
            let mut v = info_sample();
            v["data"]["project"]["print_status"] = ps;
            rig.apply(v);
            assert_eq!(rig.state.job.as_ref().unwrap().print_status, Some(1));
        }
        // 鍵が無くても同じ
        let mut v = info_sample();
        v["data"]["project"]
            .as_object_mut()
            .unwrap()
            .remove("print_status");
        rig.apply(v);
        assert_eq!(rig.state.job.as_ref().unwrap().print_status, Some(1));
        // project の鍵が無い info は、ジョブを動かさない
        let mut v = info_sample();
        v["data"].as_object_mut().unwrap().remove("project");
        rig.apply(v);
        assert!(rig.state.job.is_some());
        // project = null はジョブなし
        let mut v = info_sample();
        v["data"]["project"] = json!(null);
        rig.apply(v);
        assert_eq!(rig.state.job, None);
        assert!(rig.state.last_job.is_some());
        // print_status = 0 が最初から続くジョブ(前の値が無い)は None のまま
        let mut v = info_sample();
        v["data"]["project"]["print_status"] = json!(0);
        rig.apply(v);
        assert_eq!(rig.state.job.as_ref().unwrap().print_status, None);
    }

    #[test]
    fn job_end_detection() {
        let end = |state: &str, ps: i64| {
            let mut rig = Rig::new();
            let mut v = info_sample();
            v["data"]["project"]["state"] = json!(state);
            v["data"]["project"]["print_status"] = json!(ps);
            rig.apply(v);
            rig.state.job.unwrap().end
        };
        for s in ["finished", "FINISHED"] {
            assert_eq!(end(s, 1), Some(JobEnd::Finished));
        }
        for s in ["stopped", "stoped", "canceled", "cancelled"] {
            assert_eq!(end(s, 1), Some(JobEnd::Stopped), "{s}");
        }
        assert_eq!(end("failed", 1), Some(JobEnd::Failed));
        assert_eq!(end("printing", 2), Some(JobEnd::Finished));
        assert_eq!(end("printing", 3), Some(JobEnd::Stopped));
        assert_eq!(end("printing", 1), None);
        assert_eq!(end("paused", 1), None);
        assert_eq!(end("printing", 0), None);
        assert_eq!(end("downloading", 4), None);
        // 一時停止
        let mut rig = Rig::new();
        let mut v = info_sample();
        v["data"]["project"]["pause"] = json!(1);
        rig.apply(v);
        assert!(rig.state.job.unwrap().paused);
        assert!(state_is_done("done") && state_is_done("success") && !state_is_done("failed"));
    }

    // ---- AC2 ----

    #[test]
    fn ace_partial_updates_keep_other_values() {
        let mut rig = Rig::new();
        rig.apply(box_sample());
        let full = rig.state.ace.clone();

        // autoUpdateInfo: id と loaded_slot だけ
        rig.apply(
            json!({"type": "multiColorBox", "action": "autoUpdateInfo", "code": 200,
            "data": {"multi_color_box": [{"id": 0, "loaded_slot": 3}]}}),
        );
        let b = &rig.state.ace[0];
        assert_eq!(b.loaded_slot, Some(3));
        assert_eq!(
            (b.temp, b.slots.len(), b.drying),
            (full[0].temp, 4, full[0].drying)
        );
        assert_eq!(b.slots, full[0].slots);

        // autoUpdateDryStatus: temp と drying_status だけ。drying_status は鍵ごと
        rig.apply(json!({"type": "multiColorBox", "action": "autoUpdateDryStatus", "code": 200,
            "data": {"multi_color_box": [{"id": 0, "temp": 45, "drying_status": {"status": 1, "remain_time": 90}}]}}));
        let b = &rig.state.ace[0];
        assert_eq!(b.temp, Some(45));
        assert_eq!(
            b.drying,
            Drying {
                status: Some(1),
                target_temp: Some(0),
                duration_min: Some(0),
                remain_min: Some(90)
            }
        );
        assert_eq!(b.loaded_slot, Some(3));
        assert_eq!(b.slots, full[0].slots);

        // feedFilament: loaded_slot と feed_status。-1 は「給紙中なし」
        rig.apply(json!({"type": "multiColorBox", "action": "feedFilament", "code": 200,
            "data": {"multi_color_box": [{"id": 0, "loaded_slot": -1, "feed_status": {"code": 200}}]}}));
        let b = &rig.state.ace[0];
        assert_eq!(b.loaded_slot, None);
        assert_eq!(b.temp, Some(45));
        assert_eq!(b.drying.remain_min, Some(90));

        // スロットの一部だけ(index で合成。材質だけ・色だけ)
        rig.apply(
            json!({"type": "multiColorBox", "data": {"multi_color_box": [{"id": 0, "slots": [
            {"index": 2, "type": "ABS"}, {"index": 1, "color": [1, 2, 3]}]}]}}),
        );
        let b = &rig.state.ace[0];
        assert_eq!(b.slots.len(), 4);
        assert_eq!(
            (b.slots[2].material.as_deref(), b.slots[2].color),
            (Some("ABS"), Some([33, 39, 33]))
        );
        assert_eq!(
            (b.slots[1].material.as_deref(), b.slots[1].color),
            (Some("PETG"), Some([1, 2, 3]))
        );
        assert_eq!(b.slots[0], full[0].slots[0]);
        assert_eq!(b.slots[3], full[0].slots[3]);

        // 箱が data そのものの形・箱が 1 つのオブジェクトの形
        rig.apply(json!({"type": "multiColorBox", "action": "autoUpdateInfo", "data": {"id": 0, "loaded_slot": 0}}));
        assert_eq!(rig.state.ace[0].loaded_slot, Some(0));
        rig.apply(json!({"type": "multiColorBox", "data": {"multi_color_box": {"id": 0, "loaded_slot": 2}}}));
        assert_eq!(rig.state.ace[0].loaded_slot, Some(2));

        // 範囲外・型違いの鍵は捨てるだけ(値を消さない)。id が無い・範囲外の箱は読まない
        rig.apply(json!({"type": "multiColorBox", "data": {"multi_color_box": [
            {"id": 0, "loaded_slot": 99, "temp": "hot", "drying_status": {"remain_time": -1, "status": "x"},
             "slots": [{"index": 8, "type": "PLA"}, {"index": 99999999999i64}, {"index": 0, "color": [256, 0, 0]}, 7, null]},
            {"loaded_slot": 1}, {"id": 300, "loaded_slot": 1}, {"id": -1}, 5]}}));
        let b = &rig.state.ace[0];
        assert_eq!(b.loaded_slot, Some(2));
        assert_eq!(b.temp, Some(45));
        assert_eq!(b.drying.remain_min, Some(90));
        assert_eq!(b.slots.len(), 4);
        assert_eq!(b.slots[0].color, Some([255, 255, 255]));
        assert_eq!(rig.state.ace.len(), 1);
    }

    #[test]
    fn ace_boxes_are_capped_and_sorted_by_id() {
        let mut rig = Rig::new();
        let boxes: Vec<Value> = [7, 3, 5, 1, 2, 0]
            .iter()
            .map(|i| json!({"id": i, "temp": 20}))
            .collect();
        rig.apply(json!({"type": "multiColorBox", "data": {"multi_color_box": boxes}}));
        let ids: Vec<u8> = rig.state.ace.iter().map(|b| b.id).collect();
        assert_eq!(
            ids,
            [3, 5, 7, 1]
                .iter()
                .copied()
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
        );
        assert_eq!(ids.len(), 4);
        // 既にある箱の更新は、4 つ埋まっていても通る
        rig.apply(
            json!({"type": "multiColorBox", "data": {"multi_color_box": [{"id": 7, "temp": 30}]}}),
        );
        assert_eq!(
            rig.state.ace.iter().find(|b| b.id == 7).unwrap().temp,
            Some(30)
        );
    }

    // ---- エラー ----

    #[test]
    fn errors_open_close_and_number_occurrences() {
        let mut rig = Rig::new();
        let err = |code: Value| json!({"type": "info", "code": code, "msg": "oops", "data": {"state": "busy"}});

        let a = applied(rig.apply(err(json!(1234))));
        assert_eq!(a.opened, [1]);
        assert_eq!(rig.state.errors.len(), 1);
        let e = &rig.state.errors[0];
        assert_eq!(
            (e.source, e.code, e.msg.as_str(), e.occurrence),
            (ErrorSource::Report(ReportKind::Info), 1234, "oops", 1)
        );
        // 同じコードが続いても、発生番号はそのまま
        let a = applied(rig.apply(err(json!(1234))));
        assert!(a.opened.is_empty() && a.closed.is_empty());
        assert_eq!(rig.state.errors[0].occurrence, 1);
        // 変な code(真偽値・小数・文字列・null・無し)は無いものとして扱う: 開かず、閉じもしない
        for c in [
            json!(true),
            json!(false),
            json!(12.5),
            json!(200.0),
            json!("5"),
            json!(null),
        ] {
            let a = applied(rig.apply(err(c)));
            assert!(a.opened.is_empty() && a.closed.is_empty());
        }
        rig.apply(json!({"type": "info", "msg": "x", "data": {}}));
        assert_eq!(rig.state.errors.len(), 1);
        // コードが変わったら、閉じて新しい発生
        let a = applied(rig.apply(err(json!(77))));
        assert_eq!((a.closed.clone(), a.opened.clone()), (vec![1], vec![2]));
        assert_eq!(rig.state.errors.len(), 1);
        assert_eq!(rig.state.errors[0].occurrence, 2);
        // 別の元は別の発生
        let a = applied(rig.apply(json!({"type": "tempature", "code": -2, "msg": "", "data": {}})));
        assert_eq!(a.opened, [3]);
        assert_eq!(rig.state.errors.len(), 2);
        // 200 で閉じる(元ごと)
        let a = applied(rig.apply(err(json!(200))));
        assert_eq!(a.closed, [2]);
        assert_eq!(rig.state.errors.len(), 1);
        let a = applied(rig.apply(json!({"type": "tempature", "code": 0, "data": {}})));
        assert_eq!(a.closed, [3]);
        assert!(rig.state.errors.is_empty());
        // 閉じたあとに同じコードで開き直したら、新しい発生番号
        let a = applied(rig.apply(err(json!(1234))));
        assert_eq!(a.opened, [4]);
        // print レポートも元の 1 つ
        let a = applied(rig.apply(json!({"type": "print", "code": 5, "msg": "jam", "data": {}})));
        assert_eq!(a.opened, [5]);
        // カウンタは呼び出し側のもの(新しい状態でも戻らない)
        let mut fresh = PrinterState::default();
        let ctx = ApplyCtx {
            redactor: &rig.redactor,
            occurrences: &rig.counter,
            now: SystemTime::UNIX_EPOCH,
        };
        let a = applied(apply_report(
            &mut fresh,
            err(json!(9)).to_string().as_bytes(),
            &ctx,
        ));
        assert_eq!(a.opened, [6]);
        // 巨大な code
        let a = applied(rig.apply(err(json!(i64::MAX))));
        assert_eq!(a.opened.len(), 1);
        let a = applied(rig.apply(err(json!(u64::MAX))));
        assert!(a.opened.is_empty()); // i64 に入らない整数は無いものとして扱う
    }

    #[test]
    fn job_failed_opens_until_the_next_job_or_project_null() {
        let mut rig = Rig::new();
        let job = |state: &str, ps: i64, file: &str| {
            let mut v = info_sample();
            v["data"]["project"]["state"] = json!(state);
            v["data"]["project"]["print_status"] = json!(ps);
            v["data"]["project"]["filename"] = json!(file);
            v
        };
        rig.apply(job("printing", 1, "a.gcode.3mf"));
        assert!(rig.state.errors.is_empty());
        let a = applied(rig.apply(job("failed", 1, "a.gcode.3mf")));
        assert_eq!(a.opened, [1]);
        let e = &rig.state.errors[0];
        assert_eq!(
            (e.source, e.code),
            (ErrorSource::JobFailed, JOB_FAILED_CODE)
        );
        // failed が続く間は同じ発生
        let a = applied(rig.apply(job("failed", 1, "a.gcode.3mf")));
        assert!(a.opened.is_empty() && a.closed.is_empty());
        // 次のジョブ(同じ名前の再印刷でも、print_status = 0 でも、終わっていない)で閉じる。
        // 前のジョブの状態(failed)を持ち越さない
        let a = applied(rig.apply(job("printing", 0, "a.gcode.3mf")));
        assert_eq!(a.closed, [1]);
        let j = rig.state.job.as_ref().unwrap();
        assert_eq!((j.end, j.print_status), (None, None));
        assert!(rig.state.errors.is_empty());
        // project = null でも閉じる
        rig.apply(job("failed", 1, "b.gcode.3mf"));
        assert_eq!(rig.state.errors.len(), 1);
        let mut v = info_sample();
        v["data"]["project"] = json!(null);
        let a = applied(rig.apply(v));
        assert_eq!(a.closed, [2]);
        // 前のジョブが終わっていた(finished = 2)あとの print_status = 0 の新ジョブにも持ち越さない
        rig.apply(job("finished", 2, "c.gcode.3mf"));
        assert_eq!(rig.state.job.as_ref().unwrap().end, Some(JobEnd::Finished));
        rig.apply(job("printing", 0, "c.gcode.3mf"));
        let j = rig.state.job.as_ref().unwrap();
        assert_eq!((j.end, j.print_status), (None, None));
    }

    #[test]
    fn ace_feed_error_is_one_source() {
        let mut rig = Rig::new();
        let feed = |codes: &[i64]| {
            let boxes: Vec<Value> = codes
                .iter()
                .enumerate()
                .map(|(i, c)| json!({"id": i, "feed_status": {"code": c}}))
                .collect();
            json!({"type": "multiColorBox", "code": 200, "msg": "", "data": {"multi_color_box": boxes}})
        };
        let a = applied(rig.apply(feed(&[200, 1010])));
        assert_eq!(a.opened, [1]);
        assert_eq!(
            (rig.state.errors[0].source, rig.state.errors[0].code),
            (ErrorSource::AceFeed, 1010)
        );
        // 箱が 2 つ同時にエラーでも、元は 1 つ(最初のもの)
        let a = applied(rig.apply(feed(&[1010, 1011])));
        assert!(a.opened.is_empty());
        assert_eq!(rig.state.errors.len(), 1);
        // feed_status の無い更新では動かない
        rig.apply(json!({"type": "multiColorBox", "action": "autoUpdateInfo", "data": {"multi_color_box": [{"id": 0, "loaded_slot": 1}]}}));
        assert_eq!(rig.state.errors.len(), 1);
        // 200 で閉じる
        let a = applied(rig.apply(feed(&[200, 200])));
        assert_eq!(a.closed, [1]);
        assert!(rig.state.errors.is_empty());
        // レポート自体の code と ACE の feed code は別の元
        let mut v = feed(&[1010]);
        v["code"] = json!(55);
        let a = applied(rig.apply(v));
        assert_eq!(a.opened.len(), 2);
        assert_eq!(rig.state.errors.len(), 2);
    }

    #[test]
    fn peripherie_reports_the_camera() {
        let mut rig = Rig::new();
        let mut cam =
            |v: Value| applied(rig.apply(json!({"type": "peripherie", "data": v}))).camera_present;
        assert_eq!(cam(json!({"camera": 1})), Some(true));
        assert_eq!(cam(json!({"camera": 0})), Some(false));
        assert_eq!(cam(json!({"peripherie": {"camera": 1}})), Some(true));
        assert_eq!(cam(json!({"camera": "yes"})), None);
        assert_eq!(cam(json!({})), None);
        assert_eq!(cam(json!(5)), None);
    }

    // ---- AC12(取り込み時) ----

    fn all_text(s: &PrinterState) -> String {
        format!("{s:?}")
    }

    fn assert_clean(s: &str) {
        for secret in [
            TOKEN,
            DEVICE_ID,
            USER,
            PASS,
            IP,
            "aa:bb:cc:dd:ee:ff",
            "198.51.100.7",
            "evil.example",
        ] {
            assert!(!s.contains(secret), "{secret} が残った: {s}");
        }
    }

    #[test]
    fn secrets_mixed_into_strings_do_not_reach_the_state() {
        let mut rig = Rig::new();
        let dirty = format!(
            "{TOKEN} {USER}/{PASS} dev={DEVICE_ID} ip={IP} mac=aa:bb:cc:dd:ee:ff other=198.51.100.7 \
             url=http://evil.example/up?k=1 ftp://x rtsp://{IP}:8554/live"
        );
        let mut v = info_sample();
        v["msg"] = json!(dirty);
        v["code"] = json!(321);
        v["data"]["project"]["filename"] = json!(format!("{USER}-{TOKEN}-{DEVICE_ID}.gcode.3mf"));
        v["data"]["project"]["state"] = json!(format!("printing {PASS}"));
        v["data"]["model"] = json!(format!("Kobra {USER}"));
        v["data"]["printerName"] = json!(format!("Kobra {IP}"));
        v["data"]["version"] = json!(format!("2.4.6.7 {IP}"));
        v["data"]["state"] = json!(format!("busy {DEVICE_ID}"));
        v["data"]["urls"] = json!({"x": "http://evil.example/secret"});
        v["data"]["ip"] = json!(IP);
        v["data"]["last_project"]["filename"] = json!(format!("{IP}.gcode"));
        rig.apply(v);
        let mut b = box_sample();
        b["data"]["multi_color_box"][0]["slots"][0]["type"] = json!(format!("PLA{TOKEN}"));
        b["data"]["multi_color_box"][0]["slots"][1]["type"] = json!(format!("PETG {IP}"));
        b["data"]["multi_color_box"][0]["slots"][2]["type"] = json!("PLA\u{200b}+");
        rig.apply(b);
        let s = &rig.state;
        assert_clean(&all_text(s));
        // 機種名・材質は、混ぜ物があれば「不明」(None)
        assert_eq!(s.model_name, None);
        assert_eq!(s.firmware, None);
        let slots = &s.ace[0].slots;
        assert_eq!(slots[0].material, None);
        assert_eq!(slots[1].material, None);
        assert_eq!(slots[2].material.as_deref(), Some("PLA+")); // ゼロ幅文字は除かれる
        // ファイル名・msg は伏せた形で残る
        let e = &s.errors[0];
        assert!(e.msg.contains(MASK) && e.msg.chars().count() <= MAX_MSG_CHARS);
        assert!(
            s.job
                .as_ref()
                .unwrap()
                .filename
                .as_deref()
                .unwrap()
                .contains(MASK)
        );
        assert!(
            s.job
                .as_ref()
                .unwrap()
                .state
                .as_deref()
                .unwrap()
                .contains(MASK)
        );
        assert!(s.printer_state.as_deref().unwrap().contains(MASK));
        assert!(
            s.last_job
                .as_ref()
                .unwrap()
                .filename
                .as_deref()
                .unwrap()
                .contains(MASK)
        );
    }

    #[test]
    fn shape_redaction_and_clean_order() {
        let r = Redactor::without_secrets();
        let c = |s: &str| r.clean(s, 200);
        // IPv4・IPv6・MAC・URL・長い英数字
        assert_eq!(c("at 203.0.113.9 now"), "at *** now");
        assert_eq!(c("v 1.2.3.4.5"), "v ***.5");
        assert_eq!(c("version 1.2.3"), "version 1.2.3");
        assert_eq!(c("1234.5.6.7"), "1234.5.6.7");
        assert_eq!(c("[2001:db8::1] x"), "[***] x");
        assert_eq!(c("fe80:0:0:0:1:2:3:4"), "***");
        assert_eq!(c("::1"), "***");
        assert_eq!(c("time 12:34:56 ok"), "time 12:34:56 ok");
        assert_eq!(c("mac AA:BB:CC:DD:EE:FF!"), "mac ***!");
        assert_eq!(c("mac aa-bb-cc-dd-ee-ff"), "mac ***");
        assert_eq!(c("mac aabb.ccdd.eeff"), "mac ***");
        assert_eq!(c("see http://h.example/p?q=1 and more"), "see *** and more");
        assert_eq!(c("a file:///etc/x"), "a ***");
        assert_eq!(c("key abcdefghijklmnop1 end"), "key *** end");
        assert_eq!(c("key abcdefghijklmno end"), "key abcdefghijklmno end"); // 15 文字
        assert_eq!(c("日本語のエラー 123"), "日本語のエラー 123");
        // 制御文字・双方向・ゼロ幅を除いてから伏せる(秘密を途中で割って逃がせない)
        assert_eq!(c("ab\u{0}c\nd\te"), "abcde");
        assert_eq!(
            c("a\u{202e}b\u{2066}c\u{200b}d\u{feff}e\u{2028}f"),
            "abcdef"
        );
        assert_eq!(c("0123456789\u{200b}abcdefgh"), "***");
        let with = redactor();
        assert_eq!(
            with.clean(&format!("T\u{200b}ES\nT{}", &TOKEN[4..]), 50),
            "***"
        );
        // 伏せてから切る(切る位置で秘密が半分残らない)
        let s = format!("{}{}", "x".repeat(8), TOKEN);
        let out = with.clean(&s, 10);
        assert_eq!(out, "xxxxxxxx**");
        assert_clean(&out);
        // 長さで切る
        assert_eq!(r.clean(&"あ".repeat(300), 255).chars().count(), 255);
        // 短い秘密は一致では伏せない(4 文字から)
        assert_eq!(
            Redactor::new(["ab", "abc", "abcd"]).clean("ab abc abcd", 50),
            "ab abc ***"
        );
        assert!(format!("{with:?}").contains("Redactor") && !format!("{with:?}").contains(TOKEN));
    }

    #[test]
    fn identifier_and_firmware_rules() {
        let r = redactor();
        assert_eq!(
            r.identifier("Anycubic Kobra 3", 64).as_deref(),
            Some("Anycubic Kobra 3")
        );
        assert_eq!(r.identifier("PLA+", 16).as_deref(), Some("PLA+"));
        assert_eq!(
            r.identifier("PLA-CF_v1.2", 16).as_deref(),
            Some("PLA-CF_v1.2")
        );
        assert_eq!(r.identifier("", 16), None);
        assert_eq!(r.identifier("   ", 16), None);
        assert_eq!(r.identifier("PLA/PETG", 16), None);
        assert_eq!(r.identifier("PLA<b>", 16), None);
        assert_eq!(r.identifier("ＰＬＡ", 16), None);
        assert_eq!(r.identifier("PLA 192.0.2.99", 64), None); // IPv4 の形
        assert_eq!(r.identifier("2.4.6.7", 64), None); // 機種名・材質では IPv4 の形を伏せる
        assert_eq!(
            r.identifier("a very long material name", 16).as_deref(),
            Some("a very long mate")
        );
        // ファームウェア: IPv4 の形の版は残す。知っている IP と一致すれば None
        assert_eq!(r.firmware("2.4.6.7").as_deref(), Some("2.4.6.7"));
        assert_eq!(
            r.firmware("V3.1.4+build-5").as_deref(),
            Some("V3.1.4+build-5")
        );
        assert_eq!(r.firmware(IP), None);
        assert_eq!(r.firmware(&format!("1.0 {IP}")), None);
        assert_eq!(r.firmware("fe80::1"), None);
        assert_eq!(r.firmware("http://x/y"), None);
        assert_eq!(r.firmware("ver abcdefghijklmnopq"), None);
        assert_eq!(r.firmware("1.0/x"), None);
        assert_eq!(r.firmware("aa:bb:cc:dd:ee:ff"), None);
    }

    #[test]
    fn debug_of_the_state_never_contains_the_secrets() {
        let mut rig = Rig::new();
        for v in [info_sample(), tempature_sample(), box_sample()] {
            rig.apply(v);
        }
        let mut v = info_sample();
        v["code"] = json!(5);
        v["msg"] = json!(format!("{TOKEN}{PASS}"));
        rig.apply(v);
        let dbg = format!("{:?} {:?}", rig.state, rig.redactor);
        assert_clean(&dbg);
        assert!(!dbg.contains("urls"));
    }

    #[test]
    fn eta_overflow_is_checked() {
        let job = Job {
            filename: None,
            state: None,
            print_status: None,
            progress: None,
            curr_layer: None,
            total_layers: None,
            print_time_min: None,
            remain_time_min: Some(u32::MAX),
            paused: false,
            end: None,
        };
        // 範囲外の値は読み込みで落ちるが、型として大きな値を渡されても panic しない
        assert!(job.eta(SystemTime::UNIX_EPOCH).is_some());
        assert_eq!(
            job.eta(SystemTime::UNIX_EPOCH + Duration::from_secs(u64::MAX / 2)),
            None
        );
    }
}
