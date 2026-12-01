//! プリンタのレポートの解析と、`PrinterState` への合成。
//!
//! - 1 つのレポートを鍵ごとに独立して読む。型違い・範囲外の値は、その鍵だけ捨てる(ほかの鍵は残す)。
//! - 文字列は、ここで**1 回だけ**掃除する。順番は (1) 制御文字・双方向の制御文字・ゼロ幅の文字を除く →
//!   (2) 掃除した元の文字列から、知っている秘密との一致と形での一致の範囲を全部集め、重なる範囲をまとめて
//!   一度に伏せる → (3) 長さで切る。`PrinterState` には掃除したあとの値だけを入れる。探索の文書・`info.urls`・
//!   `info.ip` は読まない。
//! - 数: `id`・`index`・ステータス・層・RGB・`print_status`・`pause` は整数としてだけ読む(小数は捨てる)。
//!   小数を許す項目(温度・`progress`・時間)は、元の値で範囲を確かめてから丸める。
//! - エラーの開閉と発生番号: レポートの `code` が整数で 0 / 200 以外のとき開き、同じ元から 0 / 200 が届くと閉じる。
//!   発生番号は呼び出し側が持つカウンタ(`&AtomicU64`)から 1 から振る(やり直しでも戻さない)。
//!
//! ACE の部分更新(`autoUpdateInfo`・`autoUpdateDryStatus`・`feedFilament`・`setInfo`・`refresh`)は、届いた鍵だけを
//! 箱の id・スロットの index ごとに合成する(`action` は見ない)。想定する形は `data.multi_color_box` が箱の配列
//! (または 1 つの箱)。`id` が無い更新は、今わかっている箱が 1 つだけで、そのレポートの箱もその 1 つだけのときに
//! その箱へ当て、対象が一意に決まらなければ捨てる。実機で確かめるまで、この形は PoC の資料(鍵の名前だけ)
//! からの推定。給紙のエラー(`AceFeed`)は、箱ごとの直近の `feed_status.code` を持ち、合成した結果から決める。

use super::model3mf::ModelName;
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// 伏せた部分の置き換え。
pub const MASK: &str = "***";

const MAX_FILENAME_CHARS: usize = 255;
const MAX_MSG_CHARS: usize = 200;
const MAX_MATERIAL_CHARS: usize = 16;
const MAX_TEXT_CHARS: usize = 64;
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
    /// 掃除前の値と、入力と同じ掃除(制御文字などを除く)をした値(空でないものだけ)
    secrets: Vec<Vec<char>>,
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

fn strip(s: &str) -> String {
    s.chars().filter(|c| !is_stripped(*c)).collect()
}

/// 文字の範囲 `[start, end)`。
type Range = (usize, usize);

impl Redactor {
    /// `secrets`: 知っている秘密の値(`handshake::known_secrets`)。空の値だけ使わない
    /// (1 文字でも照合する)。入力と同じ掃除をした値でも照合する。
    pub fn new<I, S>(secrets: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut v: Vec<Vec<char>> = Vec::new();
        for s in secrets {
            let raw = s.as_ref();
            for candidate in [raw.to_string(), strip(raw)] {
                if !candidate.is_empty() {
                    v.push(candidate.chars().collect());
                }
            }
        }
        v.sort();
        v.dedup();
        Self { secrets: v }
    }

    /// 秘密を持たない掃除(形での一致だけ)。
    pub fn without_secrets() -> Self {
        Self {
            secrets: Vec::new(),
        }
    }

    /// 掃除した文字列(制御文字を除く → 伏せる → `max_chars` で切る)。伏せて切ったあとの値に、知っている秘密が
    /// まだ含まれるとき(`*` のような記号だけの秘密は、伏せ字 `***` にも含まれる)は、その欄ごと捨てて空の
    /// 文字列を返す(呼び出し側は、空を「値が無い」として扱う)。
    pub fn clean(&self, s: &str, max_chars: usize) -> String {
        self.clean_inner(s, max_chars, true)
    }

    /// 形と秘密の一致の範囲を全部集め、重なる範囲をまとめて一度に伏せてから、長さで切る(先に置き換えて、
    /// あとの形の検出が崩れることがない)。範囲は、受信した文字列(制御文字を含む)と、制御文字を除いた文字列の
    /// 両方で探す。除いた文字が区切りになって見えていた形(`error\nAA:BB:…` の MAC)も、除いたあとにつながって
    /// 見える形(`ab\u{200B}cd…` の長い英数字)も外さない。除いたあとの文字列で探すときは、除いた文字があった位置を
    /// 語の境界として扱う(直前が英数字でも、そこに除いた文字があれば語の始まり。`x\nAA:\u{200B}BB:…` のように
    /// 手前と内部の両方に除いた文字があっても外さない)。受信側の範囲は、除いたあとの文字位置に写して結合する。
    fn clean_inner(&self, s: &str, max_chars: usize, ipv4_shape: bool) -> String {
        let orig: Vec<char> = s.chars().collect();
        // `to_kept[i]`: 受信の `i` 文字目より前に残る文字の数(= 除いたあとの文字位置)
        let mut to_kept: Vec<usize> = Vec::with_capacity(orig.len() + 1);
        let mut chars: Vec<char> = Vec::with_capacity(orig.len());
        // `cuts[k]`: 除いたあとの `k` 文字目の手前(`k == chars.len()` は末尾)に、除いた文字があった
        let mut cuts: Vec<bool> = vec![false; orig.len() + 1];
        for &c in &orig {
            to_kept.push(chars.len());
            if is_stripped(c) {
                if let Some(cut) = cuts.get_mut(chars.len()) {
                    *cut = true;
                }
            } else {
                chars.push(c);
            }
        }
        to_kept.push(chars.len());

        let mut ranges: Vec<Range> = Vec::new();
        self.secret_ranges(&chars, &mut ranges);
        shape_ranges(&chars, &cuts, ipv4_shape, &mut ranges);
        if chars.len() != orig.len() {
            let mut raw: Vec<Range> = Vec::new();
            self.secret_ranges(&orig, &mut raw);
            // 受信の文字列には、除く前の文字が全部ある(境界にする除去はない)
            shape_ranges(&orig, &[], ipv4_shape, &mut raw);
            for (a, b) in raw {
                if let (Some(&a), Some(&b)) = (to_kept.get(a), to_kept.get(b))
                    && a < b
                {
                    ranges.push((a, b));
                }
            }
        }
        let out = apply_ranges(&chars, ranges, max_chars);
        if self.contains_secret(&out) {
            return String::new();
        }
        out
    }

    /// 知っている秘密の一致。開始位置ごとに、いちばん遠い終わりだけを持つ(一時メモリは本文の長さに比例する)。
    /// 比較の最悪時間は「本文の長さ × 秘密の長さの合計」(各位置で秘密ごとに先頭から最大その長さ分比べる。
    /// 秘密は数個で、本文は上限があるので、実用上の問題にならない)。隣り合う・重なる一致は 1 つの範囲に
    /// まとめて出す。
    fn secret_ranges(&self, chars: &[char], out: &mut Vec<Range>) {
        // `farthest[i]`: `i` から始まる一致の終わりのうち最大(0 は一致なし)
        let mut farthest: Vec<usize> = vec![0; chars.len()];
        for sec in &self.secrets {
            let m = sec.len();
            if m == 0 || m > chars.len() {
                continue;
            }
            for (i, w) in chars.windows(m).enumerate() {
                if w == &sec[..]
                    && let Some(f) = farthest.get_mut(i)
                {
                    *f = (*f).max(i + m);
                }
            }
        }
        let mut cur: Option<Range> = None;
        for (i, &end) in farthest.iter().enumerate() {
            if end == 0 {
                continue;
            }
            match cur.as_mut() {
                Some(c) if i <= c.1 => c.1 = c.1.max(end),
                _ => {
                    out.extend(cur.take());
                    cur = Some((i, end));
                }
            }
        }
        out.extend(cur);
    }

    /// `s`(掃除して伏せたあとの値)に、知っている秘密が含まれるか。
    fn contains_secret(&self, s: &str) -> bool {
        let chars: Vec<char> = s.chars().collect();
        self.secrets
            .iter()
            .any(|sec| !sec.is_empty() && chars.windows(sec.len()).any(|w| w == &sec[..]))
    }

    /// 機種名・材質など、`[A-Za-z0-9 ._+-]` だけでできているときだけ使う値。違えば `None`(「不明」)。
    pub fn identifier(&self, s: &str, max_chars: usize) -> Option<String> {
        self.identifier_inner(s, max_chars, false)
    }

    /// ファームウェアの版。受信した欄全体が版の形(数字 1〜4 桁を `.` でつないだ 2〜3 個。`2.4`・`2.4.6`)か、
    /// 対象機種で確認済みの版([`KNOWN_FIRMWARE`]。4 個だが IPv4 ではないと確かめてある)と完全に一致するときだけ、
    /// IPv4 の形での一致を使わない(2〜3 個の中に 4 組の IPv4 は入らない)。それ以外の 4 個以上(`2.4.6.8`・
    /// `192.168.0.5.1`)は IPv4 の形の検査を通すので、IPv4 と区別できない部分があれば「不明」になる。どの場合も、
    /// 知っている秘密(IP を含む)との一致・ほかの形・文字の制限は同じに効く。
    pub fn firmware(&self, s: &str) -> Option<String> {
        self.identifier_inner(s, MAX_TEXT_CHARS, true)
    }

    /// 文字種の検査は、長さで切る前の値に対して行う(上限より後ろの禁止文字を見逃さない)。伏せたあとの値でも
    /// もう一度確かめる(秘密や形が混ざっていれば `***` が入って落ちる)。
    fn identifier_inner(&self, s: &str, max_chars: usize, firmware: bool) -> Option<String> {
        let stripped = strip(s);
        if stripped.trim().is_empty() || !stripped.bytes().all(is_identifier_byte) {
            return None;
        }
        // 版の形かどうかは、受信した値そのもの(制御文字を除く前)で見る。除くと版の形になる値
        // (`2.4\n192.168.0.5`)に例外を使わない
        let ipv4_shape = !(firmware
            && (is_version_shape_without_ipv4(s.trim()) || KNOWN_FIRMWARE.contains(&s.trim())));
        let cleaned = self.clean_inner(s, max_chars, ipv4_shape);
        let t = cleaned.trim();
        let ok = !t.is_empty() && t.bytes().all(is_identifier_byte);
        ok.then(|| t.to_string())
    }
}

fn is_identifier_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b' ' | b'.' | b'_' | b'+' | b'-')
}

/// 対象機種(Kobra 3)の実機で確認済みの版(docs/poc/POC-009.md 付録 A)。数字のかたまりが 4 つで IPv4 の形だが、
/// 版そのものなので、完全に一致したときだけ IPv4 の形の検査を外す(知っている秘密との照合は外さない)。
const KNOWN_FIRMWARE: &[&str] = &["2.4.6.7"];

/// `^\d{1,4}(\.\d{1,4}){1,2}$`(数字のかたまりが 2〜3 個。4 組の IPv4 を含みえない版の形)。
fn is_version_shape_without_ipv4(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    (2..=3).contains(&parts.len())
        && parts
            .iter()
            .all(|p| (1..=4).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
}

/// 範囲(重なる・接する範囲はまとめる)を `MASK` に置き換え、`max_chars` で切る。
fn apply_ranges(chars: &[char], mut ranges: Vec<Range>, max_chars: usize) -> String {
    ranges.sort_unstable();
    let mut merged: Vec<Range> = Vec::with_capacity(ranges.len());
    for (s, e) in ranges {
        match merged.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => merged.push((s, e)),
        }
    }
    let mut out = String::new();
    let mut count = 0usize;
    let mut pos = 0usize;
    let push = |c: char, out: &mut String, count: &mut usize| {
        if *count < max_chars {
            out.push(c);
            *count += 1;
        }
    };
    for (s, e) in merged {
        for &c in &chars[pos..s] {
            push(c, &mut out, &mut count);
        }
        for c in MASK.chars() {
            push(c, &mut out, &mut count);
        }
        pos = e;
        if count >= max_chars {
            return out;
        }
    }
    for &c in &chars[pos..] {
        push(c, &mut out, &mut count);
    }
    out
}

/// 形での一致の範囲: `://` を含む語 → MAC → IPv6 → IPv4 → 英数字が 16 文字以上続く部分。
/// `cuts[k]` が真なら、`c` の `k` 文字目の手前に、除いた文字があった。その位置は語の境界として扱う
/// (直前・直後が英数字や数字でも、そこで語が切れている形も検出する)。除去のない文字列には空でよい。
fn shape_ranges(c: &[char], cuts: &[bool], ipv4: bool, out: &mut Vec<Range>) {
    url_word_ranges(c, out);
    mac_ranges(c, cuts, out);
    ipv6_ranges(c, out);
    if ipv4 {
        ipv4_ranges(c, cuts, out);
    }
    long_alnum_ranges(c, out);
}

fn is_cut(cuts: &[bool], i: usize) -> bool {
    cuts.get(i).copied().unwrap_or(false)
}

fn url_word_ranges(c: &[char], out: &mut Vec<Range>) {
    let mut start = 0usize;
    let flush = |s: usize, e: usize, out: &mut Vec<Range>| {
        if c[s..e].windows(3).any(|w| w == [':', '/', '/']) {
            out.push((s, e));
        }
    };
    for (i, ch) in c.iter().enumerate() {
        if ch.is_whitespace() {
            flush(start, i, out);
            start = i + 1;
        }
    }
    flush(start, c.len(), out);
}

fn is_hex2(c: &[char], i: usize) -> bool {
    c.get(i).is_some_and(char::is_ascii_hexdigit)
        && c.get(i + 1).is_some_and(char::is_ascii_hexdigit)
}

/// `i` から始まる MAC(`aa:bb:cc:dd:ee:ff`・`aa-bb-…`・`aabb.ccdd.eeff`)の長さ。前後が英数字なら MAC とみなさない。
fn mac_len_at(c: &[char], cuts: &[bool], i: usize) -> Option<usize> {
    if i > 0 && !is_cut(cuts, i) && c.get(i - 1).is_some_and(char::is_ascii_alphanumeric) {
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
    if !is_cut(cuts, i + len) && c.get(i + len).is_some_and(char::is_ascii_alphanumeric) {
        return None;
    }
    Some(len)
}

fn mac_ranges(c: &[char], cuts: &[bool], out: &mut Vec<Range>) {
    let mut i = 0;
    while i < c.len() {
        if let Some(n) = mac_len_at(c, cuts, i) {
            out.push((i, i + n));
            i += n;
        } else {
            i += 1;
        }
    }
}

/// IPv6: 16 進・`:`・`.` の連続のうち、`::` を含む、または `:` が 7 つ以上ある、または IPv4 混在の完全な形
/// (`:` が 6 つと `.` を含む)もの(時刻 `12:34:56` は伏せない)。`::ffff:192.0.2.1` のような IPv4 混在の表記も、
/// 連続の全体を 1 つの範囲にする。
fn ipv6_ranges(c: &[char], out: &mut Vec<Range>) {
    let in_run = |ch: char| ch.is_ascii_hexdigit() || ch == ':' || ch == '.';
    let mut i = 0;
    while i < c.len() {
        if !in_run(c[i]) {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < c.len() && in_run(c[j]) {
            j += 1;
        }
        let run = &c[i..j];
        let colons = run.iter().filter(|ch| **ch == ':').count();
        let has_digit = run.iter().any(char::is_ascii_hexdigit);
        let double = run.windows(2).any(|w| w == [':', ':']);
        let has_dot = run.contains(&'.');
        if has_digit && colons >= 2 && (double || colons >= 7 || (colons >= 6 && has_dot)) {
            out.push((i, j));
        }
        i = j;
    }
}

/// `i` から始まる IPv4 の形(1〜3 桁の数字 4 つを `.` でつないだもの)の長さ。直前が数字なら始めない
/// (ただし、そこに除いた文字があれば始められる)。最後の数字の並びは、直後が数字でない位置か、除いた文字の
/// ある位置で終えられる(いちばん長いもの)。
fn ipv4_len_at(c: &[char], cuts: &[bool], i: usize) -> Option<usize> {
    if i > 0 && !is_cut(cuts, i) && c.get(i - 1).is_some_and(char::is_ascii_digit) {
        return None;
    }
    let mut p = i;
    for _ in 0..3 {
        let start = p;
        while c.get(p).is_some_and(char::is_ascii_digit) && p - start < 3 {
            p += 1;
        }
        if p == start || c.get(p) != Some(&'.') {
            return None;
        }
        p += 1;
    }
    let start = p;
    let mut end = None;
    while c.get(p).is_some_and(char::is_ascii_digit) && p - start < 3 {
        p += 1;
        if is_cut(cuts, p) || !c.get(p).is_some_and(char::is_ascii_digit) {
            end = Some(p);
        }
    }
    end.map(|e| e - i)
}

fn ipv4_ranges(c: &[char], cuts: &[bool], out: &mut Vec<Range>) {
    let mut i = 0;
    while i < c.len() {
        if c[i].is_ascii_digit()
            && let Some(n) = ipv4_len_at(c, cuts, i)
        {
            out.push((i, i + n));
            i += n;
            continue;
        }
        i += 1;
    }
}

fn long_alnum_ranges(c: &[char], out: &mut Vec<Range>) {
    let mut i = 0;
    while i < c.len() {
        if c[i].is_ascii_alphanumeric() {
            let mut j = i;
            while j < c.len() && c[j].is_ascii_alphanumeric() {
                j += 1;
            }
            if j - i >= 16 {
                out.push((i, j));
            }
            i = j;
        } else {
            i += 1;
        }
    }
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

/// ジョブの `state` を、伏せる前の受信値から固定の列挙値に変換したもの(終了の判定に使う)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    /// 予熱中(`preheating`。実機: 印刷の準備で 2 回出る)
    Preheating,
    /// 自動レベリング中(`auto_leveling`)
    AutoLeveling,
    Printing,
    Paused,
    Finished,
    Stopped,
    Failed,
    Canceled,
    /// 文字列だが、知っている語ではない
    Other,
}

impl JobState {
    fn from_raw(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "preheating" => Self::Preheating,
            "auto_leveling" => Self::AutoLeveling,
            "printing" => Self::Printing,
            "paused" => Self::Paused,
            "finished" => Self::Finished,
            // プリンタの綴り(`stoped`)も同じ
            "stopped" | "stoped" => Self::Stopped,
            "failed" => Self::Failed,
            "canceled" | "cancelled" => Self::Canceled,
            _ => Self::Other,
        }
    }

    /// 終わった状態か(Finished / Stopped / Failed / Canceled)。
    #[allow(dead_code)] // T1 で作ったが呼び手が無い(終わりの判定は `job_end` が行う)。最後の整理で要否を決める
    fn is_end(self) -> bool {
        matches!(
            self,
            Self::Finished | Self::Stopped | Self::Failed | Self::Canceled
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub filename: Option<String>,
    /// ローカルのファイルの照合専用の名前(伏せる前に検証した、ファイル名の最後の要素)。表示・ログ・stats・パネルには
    /// 出さない(型で分けてあり、`Debug` は伏せる)。3D の検索(`ModelLink::request`)だけが使う
    pub model_name: Option<ModelName>,
    /// プリンタの原文(掃除したもの。表示用。判定には使わない)
    pub state: Option<String>,
    /// `state` を伏せる前の値から変換したもの。文字列でなければ `None`
    pub state_kind: Option<JobState>,
    pub task_id: Option<i64>,
    /// 既知の値(1〜7・9)だけ。0 や不明は前の値のまま(同じジョブの間)
    pub print_status: Option<u8>,
    pub progress: Option<u8>,
    pub curr_layer: Option<u32>,
    pub total_layers: Option<u32>,
    /// 分
    pub print_time_min: Option<u32>,
    pub remain_time_min: Option<u32>,
    pub paused: bool,
    /// 再開の途中(`info.project.pause` = 3。`paused` も立てて、表示は一時停止に準じる)
    pub resuming: bool,
    /// `None` なら終わっていない
    pub end: Option<JobEnd>,
}

impl Job {
    /// 終了予定。`now` に残り時間(分)を足す。計算が溢れたら `None`。
    #[allow(dead_code)] // 画面(T4 以降)が使う
    pub fn eta(&self, now: SystemTime) -> Option<SystemTime> {
        let secs = u64::from(self.remain_time_min?).checked_mul(60)?;
        now.checked_add(Duration::from_secs(secs))
    }

    /// 層の進み(0〜1)。`total_layers` が 0・不明なら `None`。
    #[allow(dead_code)] // 3D(T6)が使う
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
    /// 直近の `feed_status.code`(`AceFeed` のエラーの元。部分更新を合成しても残る)
    pub feed_code: Option<i64>,
    /// 使用中のスロット。`-1`(無し)は `None`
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

/// エラーが開いた時点の、表示用の値(そのレポートを反映したあとの状態から、掃除して伏せた値だけを写す)。
/// カードは、あとでジョブや温度が変わっても、発生したときの値を出す。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ErrorContext {
    pub filename: Option<String>,
    pub progress: Option<u8>,
    pub layer: Option<u32>,
    pub total_layers: Option<u32>,
    pub nozzle: Option<i32>,
    pub bed: Option<i32>,
}

impl ErrorContext {
    fn of(state: &PrinterState) -> Self {
        let job = state.job.as_ref();
        Self {
            filename: job.and_then(|j| j.filename.clone()),
            progress: job.and_then(|j| j.progress),
            layer: job.and_then(|j| j.curr_layer),
            total_layers: job.and_then(|j| j.total_layers),
            nozzle: state.nozzle.current,
            bed: state.bed.current,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrinterError {
    pub source: ErrorSource,
    pub code: i64,
    /// プリンタの原文(掃除して伏せたもの。200 文字まで)
    pub msg: String,
    pub occurrence: u64,
    pub opened_at: SystemTime,
    /// 開いたときのジョブ・温度(同じ発生が続く間は変えない)
    pub at_open: ErrorContext,
}

/// 失敗したジョブを見分ける値(ファイル名と task_id)。次のジョブの開始を確かめるのに使う。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobIdent {
    pub filename: Option<String>,
    pub task_id: Option<i64>,
}

impl JobIdent {
    fn of(j: &Job) -> Self {
        Self {
            filename: j.filename.clone(),
            task_id: j.task_id,
        }
    }

    /// 別のジョブと確かめられるか(ファイル名か task_id が、両方わかっていて違う)。
    fn differs(&self, j: &Job) -> bool {
        let name = matches!((&self.filename, &j.filename), (Some(a), Some(b)) if a != b);
        let task = matches!((self.task_id, j.task_id), (Some(a), Some(b)) if a != b);
        name || task
    }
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
    /// 開いている `JobFailed` の元のジョブ(閉じると `None`)
    pub failed_job: Option<JobIdent>,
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
    /// 「有効な `info`」(STALE の起点・状態が取れた印): `data` がオブジェクトで、`state`(文字列)・`project`
    /// (null かオブジェクト)・`temp`(値が 1 つでも有効)の少なくとも 1 つが有効に読めたもの。空の `data` や、
    /// 全部不正な `data` は有効としない
    pub valid_info: bool,
    /// `peripherie` の `camera == 1` か(届かなければ `None`)
    pub camera_present: Option<bool>,
    /// このレポートで開いたエラーの発生番号
    pub opened: Vec<u64>,
    /// このレポートで閉じたエラーの発生番号
    pub closed: Vec<u64>,
    /// このレポートで「いま開いている」と確かめられたエラーの発生番号(開いたものと、同じ元・同じコードの続き)。
    /// つなぎ直したあとの「未確認」を確かめるのに使う
    pub confirmed: Vec<u64>,
    /// レポートの `code` が整数で読めて、エラーの開閉をその `code` で決められた。`print` の 10401(`用户发起`)は
    /// 開閉に使わないので、整数でも `false`(つなぎ直したあとの確かめ直し・解消の根拠にしない。受信の件数には数える)
    pub code_read: bool,
    /// `info` の `project` に、有効な `remain_time` があった(終了予定の基準の時刻を更新する)
    pub remain_read: bool,
    /// `info` の `project` が読めた(null か、有効な項目のあるオブジェクト)。ジョブの失敗の開閉の根拠
    pub project_read: bool,
    /// `multiColorBox` の `getInfo` の返事で、箱を 1 つ以上合成できた(箱全体の状態がわかる応答)。部分更新
    /// (`autoUpdateInfo` など)や、箱が読めなかったものは含めない
    pub ace_whole: bool,
    /// このレポートで `feed_status.code` を読めた箱の `id`
    pub feed_seen: Vec<u8>,
    /// このレポートで開いた(続いた)給紙のエラーのうち、この接続でまだ `feed_status.code` が届いていない箱の
    /// 古い値に頼るもの。確かめられたことにせず、未確認のまま持つ(`confirmed` には入れない)
    pub unverified: Vec<u64>,
}

/// 合成に要るもの。
pub struct ApplyCtx<'a> {
    pub redactor: &'a Redactor,
    /// 発生番号のカウンタ(呼び出し側が持つ。やり直しでも戻さない)。最初の発生は 1
    pub occurrences: &'a AtomicU64,
    pub now: SystemTime,
    /// つなぎ直したあと、まだ確かめられていないエラーの発生番号(給紙のエラーの確かめ直しに使う)
    pub unconfirmed: &'a BTreeSet<u64>,
    /// この接続のレポートで `feed_status.code` が届いた箱(古い接続の値を確かめたことにしない)
    pub fresh_feed: &'a BTreeSet<u8>,
}

/// 整数だけ(小数・文字列・真偽値は `None`)。`id`・`index`・ステータス・層・RGB・エラーの `code` に使う。
fn strict_int(v: &Value) -> Option<i64> {
    let Value::Number(n) = v else {
        return None;
    };
    n.as_i64()
        .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok()))
}

fn int_in(v: Option<&Value>, lo: i64, hi: i64) -> Option<i64> {
    v.and_then(strict_int).filter(|n| (lo..=hi).contains(n))
}

/// 小数を許す項目(温度・`progress`・時間)。範囲は元の値で確かめてから丸める(`100.4` は 100 にならず捨てる)。
fn num_in(v: Option<&Value>, lo: i64, hi: i64) -> Option<i64> {
    let Value::Number(n) = v? else {
        return None;
    };
    if let Some(i) = strict_int(v?) {
        return (lo..=hi).contains(&i).then_some(i);
    }
    let f = n.as_f64()?;
    (f.is_finite() && f >= lo as f64 && f <= hi as f64).then(|| f.round() as i64)
}

fn u8_in(v: Option<&Value>, lo: i64, hi: i64) -> Option<u8> {
    int_in(v, lo, hi).and_then(|n| u8::try_from(n).ok())
}

fn u32_in(v: Option<&Value>, hi: i64) -> Option<u32> {
    int_in(v, 0, hi).and_then(|n| u32::try_from(n).ok())
}

/// 時間(分)。小数でも読む。
fn minutes(v: Option<&Value>) -> Option<u32> {
    num_in(v, 0, 100_000).and_then(|n| u32::try_from(n).ok())
}

fn temp_value(v: Option<&Value>) -> Option<i32> {
    num_in(v, -50, 500).and_then(|n| i32::try_from(n).ok())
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

/// ジョブの終わりの判定(POC-009 §3.2)。`state`(伏せる前の値から変換した列挙値)が終わりの語、または
/// `print_status` が 2 / 3。
fn job_end(kind: Option<JobState>, print_status: Option<u8>) -> Option<JobEnd> {
    match kind {
        Some(JobState::Finished) => return Some(JobEnd::Finished),
        Some(JobState::Stopped | JobState::Canceled) => return Some(JobEnd::Stopped),
        Some(JobState::Failed) => return Some(JobEnd::Failed),
        _ => {}
    }
    match print_status {
        Some(2) => Some(JobEnd::Finished),
        Some(3) => Some(JobEnd::Stopped),
        _ => None,
    }
}

/// `v`(ジョブのオブジェクト)から読む。有効な項目(ファイル名・`state`・`task_id`・`print_status`・`progress`・層・
/// 時間・`pause`)が 1 つも読めなければ `None`(`{}` や全項目が型違い・範囲外のオブジェクトで、前のジョブを
/// 空のジョブに置き換えない)。
fn parse_job(v: &Value, prev: Option<&Job>, r: &Redactor) -> Option<Job> {
    let o = v.as_object()?;
    let filename = text(o.get("filename"), r, MAX_FILENAME_CHARS);
    // 表示用の伏せ(英数字 16 文字以上を `***`)は、実機の長いファイル名の照合を壊す。照合用には、伏せる前の値の
    // 最後の要素を、文字の規則で確かめて持つ(出口は `ModelName` の型の中だけ)
    let model_name = match o.get("filename") {
        Some(Value::String(raw)) => ModelName::new(raw),
        _ => None,
    };
    let state = text(o.get("state"), r, MAX_TEXT_CHARS);
    // 終わりの判定は、伏せる前の受信値を固定の列挙値にしたもので行う(伏せ字のあとの文字列では判定しない)
    let state_kind = match o.get("state") {
        // 制御文字・ゼロ幅を除いた値(伏せる前)で変換する。表示の文字列と判定が食い違わない
        Some(Value::String(s)) => Some(JobState::from_raw(&strip(s))),
        _ => None,
    };
    // 0 や不明な値は「前の値のまま」。ただし同じジョブで、前のジョブが終わっていない間だけ
    // (終わったジョブの値を、次のジョブに持ち越さない)
    let known = int_in(o.get("print_status"), 1, 9)
        .filter(|n| *n != 8)
        .and_then(|n| u8::try_from(n).ok());
    let task_id = o.get("task_id").and_then(strict_int);
    // 前のジョブと今回の `task_id` が両方わかっていて違えば、別のジョブ(同名でも引き継がない)
    let print_status = known.or_else(|| {
        prev.filter(|p| {
            p.end.is_none()
                && p.filename == filename
                && !matches!((p.task_id, task_id), (Some(a), Some(b)) if a != b)
        })
        .and_then(|p| p.print_status)
    });
    // 0 = 動作中、1 = 一時停止、3 = 再開の途中(実機、POC-009 付録 B)。2 などほかの値は意味が分からないので捨てる
    let pause = int_in(o.get("pause"), 0, 3).filter(|n| *n != 2);
    let resuming = pause == Some(3);
    let paused = matches!(pause, Some(1 | 3)) || state_kind == Some(JobState::Paused);
    let end = job_end(state_kind, print_status);
    let job = Job {
        filename,
        model_name,
        state,
        state_kind,
        task_id,
        print_status,
        progress: num_in(o.get("progress"), 0, 100).and_then(|n| u8::try_from(n).ok()),
        curr_layer: u32_in(o.get("curr_layer"), 1_000_000),
        total_layers: u32_in(o.get("total_layers"), 1_000_000),
        print_time_min: minutes(o.get("print_time")),
        remain_time_min: minutes(o.get("remain_time")),
        paused,
        resuming,
        end,
    };
    // 前の値の持ち越し(`print_status`)は数えない。このレポートの値で読めたものだけ。`state` は、伏せたあとの
    // 文字列(表示用)ではなく、受信した値(制御文字と前後の空白を除いたもの)で見る
    let state_read =
        matches!(o.get("state"), Some(Value::String(s)) if !strip(s).trim().is_empty());
    let read_any = job.filename.is_some()
        || state_read
        || job.task_id.is_some()
        || known.is_some()
        || job.progress.is_some()
        || job.curr_layer.is_some()
        || job.total_layers.is_some()
        || job.print_time_min.is_some()
        || job.remain_time_min.is_some()
        || pause.is_some();
    read_any.then_some(job)
}

/// 戻りは、値が 1 つでも有効に読めたか。
fn merge_temp(t: &mut Temp, cur: Option<&Value>, target: Option<&Value>) -> bool {
    let mut read = false;
    if let Some(v) = temp_value(cur) {
        t.current = Some(v);
        read = true;
    }
    if let Some(v) = temp_value(target) {
        t.target = Some(v);
        read = true;
    }
    read
}

fn merge_temps(state: &mut PrinterState, o: &Map<String, Value>) -> bool {
    let nozzle = merge_temp(
        &mut state.nozzle,
        o.get("curr_nozzle_temp"),
        o.get("target_nozzle_temp"),
    );
    let bed = merge_temp(
        &mut state.bed,
        o.get("curr_hotbed_temp"),
        o.get("target_hotbed_temp"),
    );
    nozzle || bed
}

/// 戻りは、`state`(文字列)か `temp`(値が 1 つでも有効)が有効に読めたか(`project` は呼び出し側が見る)。
fn merge_info(state: &mut PrinterState, d: &Map<String, Value>, r: &Redactor) -> bool {
    let mut valid = false;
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
    // 有効かどうかは受信した値で決める(伏せた結果が空になっても、読めたことは変わらない)
    if let Some(Value::String(raw)) = d.get("state")
        && !strip(raw).is_empty()
    {
        valid = true;
        if let Some(s) = text(d.get("state"), r, MAX_TEXT_CHARS) {
            state.printer_state = Some(s);
        }
    }
    if let Some(Value::Object(t)) = d.get("temp") {
        valid |= merge_temps(state, t);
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
    valid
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
    if let Some(n) = minutes(o.get("duration")) {
        dst.duration_min = Some(n);
    }
    if let Some(n) = minutes(o.get("remain_time")) {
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

/// 箱 1 つを合成する。`id` の鍵が無い(または null の)箱は、`sole` が真(そのレポートの箱がこの 1 つだけ)で、
/// 今わかっている箱がちょうど 1 つのときだけ、その箱に当てる。それ以外は対象が一意に決まらないので捨てる。
/// `id` があって範囲外・型違いのものも捨てる。
fn merge_box(ace: &mut Vec<AceBox>, v: &Value, r: &Redactor, sole: bool, merged: &mut Merged) {
    let Some(o) = v.as_object() else {
        return;
    };
    let id = match o.get("id") {
        None | Some(Value::Null) => match (sole, ace.as_slice()) {
            (true, [only]) => only.id,
            _ => return,
        },
        Some(id) => {
            let Some(id) = u8_in(Some(id), 0, 255) else {
                return;
            };
            id
        }
    };
    let pos = match ace.iter().position(|b| b.id == id) {
        Some(p) => p,
        None => {
            if ace.len() >= MAX_BOXES {
                return;
            }
            ace.push(AceBox {
                id,
                feed_code: None,
                loaded_slot: None,
                temp: None,
                drying: Drying::default(),
                slots: Vec::new(),
            });
            ace.len() - 1
        }
    };
    let Some(b) = ace.get_mut(pos) else {
        return;
    };
    merged.boxes += 1;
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
    if let Some(code) = o
        .get("feed_status")
        .and_then(Value::as_object)
        .and_then(|f| f.get("code"))
        .and_then(strict_int)
    {
        b.feed_code = Some(code);
        merged.feed_seen.push(b.id);
    }
}

/// `merge_ace` が合成した箱の数と、`feed_status.code` を読めた箱の `id`。
#[derive(Default)]
struct Merged {
    boxes: usize,
    feed_seen: Vec<u8>,
}

const BOX_KEYS: [&str; 5] = [
    "loaded_slot",
    "feed_status",
    "drying_status",
    "temp",
    "slots",
];

/// `data` から箱を取り出して合成する(箱は id 順に並べる)。
fn merge_ace(ace: &mut Vec<AceBox>, data: &Value, r: &Redactor) -> Merged {
    let mut merged = Merged::default();
    let Some(o) = data.as_object() else {
        return merged;
    };
    match o.get("multi_color_box") {
        Some(Value::Array(boxes)) => {
            let sole = boxes.len() == 1;
            for b in boxes.iter().take(MAX_BOXES * 2) {
                merge_box(ace, b, r, sole, &mut merged);
            }
        }
        Some(b @ Value::Object(_)) => merge_box(ace, b, r, true, &mut merged),
        // 箱が `data` そのものの形(部分の鍵だけ。`id` はあってもなくてもよい)
        _ if BOX_KEYS.iter().any(|k| o.contains_key(*k)) => {
            merge_box(ace, data, r, true, &mut merged);
        }
        _ => {}
    }
    ace.sort_by_key(|b| b.id);
    merged
}

/// 箱ごとの直近の `feed_status.code` を合成した結果から、`AceFeed` の元の code を決める。エラーの code があれば、
/// この接続で届いた箱(`fresh`)のうち id が最小のもの、無ければ前の接続の古い値のうち id が最小のもの
/// (`ace` は id 順。届いた配列の順には依らない)。エラーが無くて OK の code だけなら 200、どの箱にも code が無ければ
/// `None`(動かさない)。まとめる前に、この接続の値を古い値より先に選ぶ(古い箱の異常で、届いた異常が隠れない)。
fn ace_feed_code(ace: &[AceBox], fresh: &BTreeSet<u8>) -> Option<i64> {
    let is_error = |c: &i64| !matches!(c, 0 | 200);
    ace.iter()
        .filter(|b| fresh.contains(&b.id))
        .filter_map(|b| b.feed_code)
        .find(is_error)
        .or_else(|| {
            ace.iter()
                .filter(|b| !fresh.contains(&b.id))
                .filter_map(|b| b.feed_code)
                .find(is_error)
        })
        .or_else(|| ace.iter().any(|b| b.feed_code.is_some()).then_some(200))
}

/// 給紙のエラー(`AceFeed`)の元の箱(エラーの code を持つ箱。`ace_feed_code` と同じ選び方: 届いた箱が先)。
fn ace_error_box<'a>(ace: &'a [AceBox], fresh: &BTreeSet<u8>) -> Option<&'a AceBox> {
    let is_error = |b: &&AceBox| b.feed_code.is_some_and(|c| !matches!(c, 0 | 200));
    ace.iter()
        .filter(|b| fresh.contains(&b.id))
        .find(is_error)
        .or_else(|| ace.iter().find(is_error))
}

/// 給紙のエラーの合成と、つなぎ直したあとの確かめ直しを 1 か所で行う(`multiColorBox` のレポートごとに 1 回)。
/// まとめる前に、確かめられない古い値を取り除く。
///
/// - この接続で `feed_status.code` が届いた箱(`ctx.fresh_feed` とこのレポートで届いた箱)の値が、エラーを
///   確かめる根拠になり、まとめるときも前の接続の古い値より先に選ぶ。届いていない箱の値は、前の接続の古い値
/// - 箱を 1 つ以上読めた `getInfo` の返事は箱全体の状態なので、今のエラーの確認状態にかかわらず、返事に値の無かった
///   箱の古い値は捨ててからまとめる(未確認の給紙のエラーがあれば、まとめてエラーが無いとき閉じる。返事に給紙の
///   エラーが無い)
/// - 未確認の給紙のエラーがあるとき、部分更新(`getInfo` 以外・箱が読めなかった返事)の正常値(0 / 200)では閉じない
///   (閉じるのは `getInfo` だけ)。別のコードのエラーが読めたときは、まとめた結果のとおりに開き直す
/// - エラーの元の箱が、この接続で値を届けていない箱なら、確かめられたことにしない(`unverified`)
fn settle_ace_feed(state: &mut PrinterState, ctx: &ApplyCtx<'_>, out: &mut Applied) {
    let fresh: BTreeSet<u8> = ctx
        .fresh_feed
        .iter()
        .chain(out.feed_seen.iter())
        .copied()
        .collect();
    let was_unconfirmed = state
        .errors
        .iter()
        .any(|e| e.source == ErrorSource::AceFeed && ctx.unconfirmed.contains(&e.occurrence));
    if out.ace_whole {
        for b in &mut state.ace {
            if !fresh.contains(&b.id) {
                b.feed_code = None;
            }
        }
    }
    let mut feed = ace_feed_code(&state.ace, &fresh);
    if was_unconfirmed {
        if out.ace_whole {
            // 返事に給紙のエラーが無い(箱は読めた): 確かめられなかったエラーは閉じる
            feed = feed.or(Some(200));
        } else if matches!(feed, Some(0 | 200)) {
            feed = None;
        }
    }
    update_error(state, ErrorSource::AceFeed, feed, "", ctx, out);
    if let Some(e) = state
        .errors
        .iter()
        .find(|e| e.source == ErrorSource::AceFeed)
        && !ace_error_box(&state.ace, &fresh).is_some_and(|b| fresh.contains(&b.id))
    {
        let o = e.occurrence;
        out.confirmed.retain(|c| *c != o);
        if !out.unverified.contains(&o) {
            out.unverified.push(o);
        }
    }
}

// エラーの開閉

/// `print` の `code` 10401(`用户发起`。一時停止の理由)。エラーとして扱わない。
pub const PRINT_USER_PAUSE_CODE: i64 = 10401;
/// `print` の `code` 10107(`Filament is runout`。フィラメント切れ)。
pub const PRINT_FILAMENT_RUNOUT_CODE: i64 = 10107;

/// 発生番号を 1 つ進めて返す。`u64::MAX` に達したら新しく振らない(`None`)。
/// (`fetch_update` はこのツールチェーンで `try_update` に名前が変わった)
fn next_occurrence(counter: &AtomicU64) -> Option<u64> {
    counter
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .ok()
        .map(|prev| prev + 1)
}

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
    // 同じ元・同じコードは続き(発生番号はそのまま。原文だけ最新にする)
    if let Some(p) = pos
        && state.errors.get(p).is_some_and(|e| e.code == code)
    {
        if let Some(e) = state.errors.get_mut(p) {
            if !msg.is_empty() {
                e.msg = msg.to_string();
            }
            out.confirmed.push(e.occurrence);
        }
        return;
    }
    // 番号を振れなければ(上限)、開かない。今のエラーもそのまま残す
    let Some(occurrence) = next_occurrence(ctx.occurrences) else {
        return;
    };
    // 同じ元でコードが変わったら、閉じて新しい発生として開く
    if let Some(p) = pos {
        out.closed.push(state.errors.remove(p).occurrence);
    }
    state.errors.push(PrinterError {
        source,
        code,
        msg: msg.to_string(),
        occurrence,
        opened_at: ctx.now,
        at_open: ErrorContext::default(),
    });
    out.opened.push(occurrence);
    out.confirmed.push(occurrence);
}

/// ジョブの `failed` の開閉。開くのは、届いたジョブの `state` が failed のとき(伏せる前の値から変換した列挙値)。
/// 閉じるのは、`project` が null になったとき(呼び出し側)か、次のジョブの開始を確かめたとき
/// (ファイル名か task_id が別で、合成後のジョブが終わっておらず、`state` が printing / paused か `print_status`
/// が印刷中・準備中)だけ。`project: {}` や `state` の型違い・空白・知らない語・完了や取消の別ジョブ・同じジョブの
/// 続きでは動かさない。
fn track_job_failed(state: &mut PrinterState, j: &Job, ctx: &ApplyCtx<'_>, out: &mut Applied) {
    let different = state.failed_job.as_ref().is_some_and(|id| id.differs(j));
    if j.state_kind == Some(JobState::Failed) {
        if different {
            // 別のジョブがまた失敗した: 前の発生を閉じて、新しい発生にする
            close_job_failed(state, ctx, out);
        }
        if state.failed_job.is_none() {
            state.failed_job = Some(JobIdent::of(j));
        }
        update_error(
            state,
            ErrorSource::JobFailed,
            Some(JOB_FAILED_CODE),
            "",
            ctx,
            out,
        );
    } else if different && j.end.is_none() && is_running_or_preparing(j) {
        close_job_failed(state, ctx, out);
    }
}

/// 印刷中・準備中と確かめられるか: `state` が printing / paused、または `print_status` が 1(印刷中)・4〜7・
/// 9(準備中)。空白・知らない語(`Other`)・`print_status` 0 / 2 / 3 / 8 だけでは確かめられない。
fn is_running_or_preparing(j: &Job) -> bool {
    matches!(j.state_kind, Some(JobState::Printing | JobState::Paused))
        || matches!(j.print_status, Some(1 | 4..=7 | 9))
}

fn close_job_failed(state: &mut PrinterState, ctx: &ApplyCtx<'_>, out: &mut Applied) {
    state.failed_job = None;
    update_error(state, ErrorSource::JobFailed, Some(0), "", ctx, out);
}

/// 本文を JSON として読む。読めなかったときだけ、`f64` に収まらない数(`1e400` など。serde_json はこれで
/// 全体の読み取りに失敗する)の字句を `false` に置き換えてもう一度読む。該当の鍵だけが捨てられ(`false` は
/// 数・文字列・オブジェクト・配列のどれとしても読まれず、`project: null`・`id: null` のような「無い」の意味も
/// 持たない)、残りの温度・進捗などは失われない。この読み取りは真偽値を受け付ける欄を持たない。
fn parse_payload(payload: &[u8]) -> Option<Value> {
    serde_json::from_slice::<Value>(payload)
        .ok()
        .or_else(|| serde_json::from_slice::<Value>(&replace_out_of_range_numbers(payload)?).ok())
}

/// JSON の数の字句が、文法どおりで `f64` に収まらない(無限大になる)か。
fn is_out_of_range_number(lexeme: &str) -> bool {
    let b = lexeme.as_bytes();
    let mut i = 0;
    if b.get(i) == Some(&b'-') {
        i += 1;
    }
    let digits = |i: &mut usize| {
        let start = *i;
        while b.get(*i).is_some_and(u8::is_ascii_digit) {
            *i += 1;
        }
        *i - start
    };
    // 整数部: 0 か、0 で始まらない数字の並び
    match b.get(i) {
        Some(b'0') => i += 1,
        Some(b'1'..=b'9') => {
            digits(&mut i);
        }
        _ => return false,
    }
    if b.get(i) == Some(&b'.') {
        i += 1;
        if digits(&mut i) == 0 {
            return false;
        }
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(b.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        if digits(&mut i) == 0 {
            return false;
        }
    }
    i == b.len() && lexeme.parse::<f64>().is_ok_and(f64::is_infinite)
}

/// 範囲外の数の字句だけを `false` に置き換えた本文(`null` にはしない。`null` は `project`・`last_project`・
/// ACE の `id` で別の意味を持つ)。文字列の中(エスケープも)は触らない。置き換えるものが無ければ `None`。
fn replace_out_of_range_numbers(payload: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(payload.len());
    let mut replaced = false;
    let mut i = 0;
    let mut in_string = false;
    while let Some(&c) = payload.get(i) {
        if in_string {
            out.push(c);
            i += 1;
            match c {
                b'\\' => {
                    if let Some(&n) = payload.get(i) {
                        out.push(n);
                        i += 1;
                    }
                }
                b'"' => in_string = false,
                _ => {}
            }
        } else if c == b'"' {
            in_string = true;
            out.push(c);
            i += 1;
        } else if c == b'-' || c.is_ascii_digit() {
            let start = i;
            while payload.get(i).is_some_and(|b| {
                b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'.' | b'e' | b'E')
            }) {
                i += 1;
            }
            let lexeme = payload.get(start..i).unwrap_or(&[]);
            if std::str::from_utf8(lexeme).is_ok_and(is_out_of_range_number) {
                out.extend_from_slice(b"false");
                replaced = true;
            } else {
                out.extend_from_slice(lexeme);
            }
        } else {
            out.push(c);
            i += 1;
        }
    }
    replaced.then_some(out)
}

/// 1 つのレポート(MQTT の PUBLISH の本文)を `state` に合成する。
/// ack(`{"msgid":""}`)と `type` が空・無いものは捨てる。
pub fn apply_report(state: &mut PrinterState, payload: &[u8], ctx: &ApplyCtx<'_>) -> Outcome {
    let Some(root) = parse_payload(payload) else {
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
        confirmed: vec![],
        code_read: code.is_some(),
        remain_read: false,
        project_read: false,
        ace_whole: false,
        feed_seen: vec![],
        unverified: vec![],
    };

    match report {
        ReportType::Info => {
            if let Some(Value::Object(d)) = data {
                let mut valid = merge_info(state, d, r);
                match d.get("project") {
                    Some(Value::Null) => {
                        valid = true;
                        out.project_read = true;
                        state.job = None;
                        close_job_failed(state, ctx, &mut out);
                    }
                    // 有効な項目が 1 つも読めない `project`(`{}`・全項目が型違い)は、ジョブもエラーも動かさず、
                    // 有効な `info` にも数えない
                    Some(v @ Value::Object(_)) => {
                        if let Some(j) = parse_job(v, state.job.as_ref(), r) {
                            valid = true;
                            out.project_read = true;
                            out.remain_read = j.remain_time_min.is_some();
                            track_job_failed(state, &j, ctx, &mut out);
                            state.job = Some(j);
                        }
                    }
                    // `project` の鍵が無い・型が違うときは、ジョブもエラーも動かさない
                    _ => {}
                }
                out.valid_info = valid;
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
            if let Some(d) = data {
                let merged = merge_ace(&mut state.ace, d, r);
                out.ace_whole = merged.boxes > 0
                    && obj.get("action").and_then(Value::as_str) == Some("getInfo");
                out.feed_seen = merged.feed_seen;
            }
            update_error(
                state,
                ErrorSource::Report(ReportKind::MultiColorBox),
                code,
                &msg,
                ctx,
                &mut out,
            );
            settle_ace_feed(state, ctx, &mut out);
        }
        ReportType::Print => {
            // ジョブの正は `info.project` なので、エラーの `code` だけ見る。
            // 10401(`用户发起`)は一時停止の理由で、エラーではない(手で一時停止しても届く)。開かず、
            // 開いている 10107(フィラメント切れ)も閉じない・開き直さない(POC-009 付録 B)
            let code = code.filter(|c| *c != PRINT_USER_PAUSE_CODE);
            // 10401 は開閉の根拠にしない。`code_read` も立てず、`Collector::settle` が「print の code を読めた」として
            // 切断前の 10107 や他の print のエラーを閉じないようにする
            out.code_read = code.is_some();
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
                    .and_then(strict_int);
                out.camera_present = cam.map(|n| n == 1);
            }
        }
        ReportType::Other => {}
    }
    // このレポートで開いたエラーに、レポートを反映したあとのジョブ・温度を残す
    if !out.opened.is_empty() {
        let at_open = ErrorContext::of(state);
        for e in state
            .errors
            .iter_mut()
            .filter(|e| out.opened.contains(&e.occurrence))
        {
            e.at_open = at_open.clone();
        }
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
        /// この接続で `feed_status.code` が届いた箱(`Collector` と同じ。1 つの Rig は 1 つの接続)
        fresh_feed: BTreeSet<u8>,
    }

    impl Rig {
        fn new() -> Self {
            Self {
                state: PrinterState::default(),
                redactor: redactor(),
                counter: AtomicU64::new(0),
                fresh_feed: BTreeSet::new(),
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
                unconfirmed: &BTreeSet::new(),
                fresh_feed: &self.fresh_feed,
            };
            let out = apply_report(&mut self.state, b, &ctx);
            if let Outcome::Applied(a) = &out {
                self.fresh_feed.extend(a.feed_seen.iter().copied());
            }
            out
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
        // 4 つの数字の版は IPv4 と区別できないので「不明」にするが、実機で確認済みの版 `2.4.6.7` だけは残す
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

        // feedFilament: loaded_slot と feed_status。-1 は「使用中なし」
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

    /// 開いたエラーは、そのレポートを反映したあとのジョブ・温度(掃除して伏せたあとの値)を持つ。
    /// 同じ発生が続く間・別の元のレポートが届いても、その値は変えない。
    #[test]
    fn an_opened_error_keeps_the_job_and_temperatures_after_that_report() {
        let mut rig = Rig::new();
        let info = |code: Value, file: &str, progress: u32, nozzle: i32| {
            json!({"type": "info", "code": code, "msg": "oops", "data": {
                "state": "busy",
                "project": {"filename": file, "progress": progress, "curr_layer": 3,
                            "total_layers": 9, "state": "printing", "print_status": 1, "task_id": 1},
                "temp": {"curr_nozzle_temp": nozzle, "curr_hotbed_temp": 60}
            }})
        };
        // 開くレポート自身の値(エラーより前に合成された値)が入る
        rig.apply(info(json!(1234), "a.gcode", 42, 215));
        let want = ErrorContext {
            filename: Some("a.gcode".to_string()),
            progress: Some(42),
            layer: Some(3),
            total_layers: Some(9),
            nozzle: Some(215),
            bed: Some(60),
        };
        assert_eq!(rig.state.errors[0].at_open, want);
        // 同じコードが続いて、ジョブも温度も変わっても、発生時の値のまま
        rig.apply(info(json!(1234), "b.gcode", 7, 30));
        rig.apply(json!({"type": "tempature", "code": 200, "data": {"curr_nozzle_temp": 31}}));
        assert_eq!(rig.state.errors[0].at_open, want);
        assert_eq!(rig.state.nozzle.current, Some(31));
        // 別の元(tempature)のエラーは、その時点の値
        rig.apply(json!({"type": "tempature", "code": -2, "data": {"curr_nozzle_temp": 32}}));
        let e = rig.state.errors.iter().find(|e| e.code == -2).unwrap();
        assert_eq!(e.at_open.filename.as_deref(), Some("b.gcode"));
        assert_eq!((e.at_open.progress, e.at_open.nozzle), (Some(7), Some(32)));
        // コードが変わった新しい発生は、新しい値
        rig.apply(info(json!(77), "c.gcode", 9, 40));
        let e = rig.state.errors.iter().find(|e| e.code == 77).unwrap();
        assert_eq!(e.at_open.filename.as_deref(), Some("c.gcode"));
        assert_eq!((e.at_open.progress, e.at_open.nozzle), (Some(9), Some(40)));
    }

    /// 発生時の値は、`report.rs` の掃除・伏せたあとのファイル名だけを写す(秘密は入らない)。
    #[test]
    fn the_error_context_holds_only_redacted_values() {
        let mut rig = Rig::new();
        rig.apply(json!({"type": "info", "code": 5, "msg": "x", "data": {
            "state": "busy",
            "project": {"filename": format!("job-{TOKEN}.gcode"), "progress": 1, "state": "printing"}
        }}));
        let at = &rig.state.errors[0].at_open;
        assert_eq!(
            at.filename,
            rig.state.job.as_ref().and_then(|j| j.filename.clone())
        );
        assert!(!format!("{at:?}").contains(TOKEN));
    }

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
            unconfirmed: &BTreeSet::new(),
            fresh_feed: &BTreeSet::new(),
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

    fn job_report(state: &str, ps: i64, file: &str) -> Value {
        let mut v = info_sample();
        v["data"]["project"]["state"] = json!(state);
        v["data"]["project"]["print_status"] = json!(ps);
        v["data"]["project"]["filename"] = json!(file);
        v
    }

    fn info_project(project: Value) -> Value {
        json!({"type": "info", "code": 200, "data": {"project": project}})
    }

    #[test]
    fn job_failed_opens_until_the_next_job_or_project_null() {
        let mut rig = Rig::new();
        let job = job_report;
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
        // 同じ名前・同じ task_id の再開は「次のジョブ」と確かめられないので、閉じない。
        // 前のジョブの状態(failed)は持ち越さない
        let a = applied(rig.apply(job("printing", 0, "a.gcode.3mf")));
        assert!(a.closed.is_empty());
        assert_eq!(rig.state.errors.len(), 1);
        let j = rig.state.job.as_ref().unwrap();
        assert_eq!((j.end, j.print_status), (None, None));
        // 別のファイル名で、終わっていない state なら、次のジョブの開始(閉じる)
        let a = applied(rig.apply(job("printing", 1, "b.gcode.3mf")));
        assert_eq!(a.closed, [1]);
        assert!(rig.state.errors.is_empty());
        assert_eq!(rig.state.failed_job, None);
        // project = null でも閉じる
        rig.apply(job("failed", 1, "c.gcode.3mf"));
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
    fn job_failed_is_not_closed_by_empty_or_malformed_projects() {
        let mut rig = Rig::new();
        rig.apply(job_report("failed", 1, "a.gcode.3mf"));
        assert_eq!(rig.state.errors.len(), 1);
        let still_open = |rig: &Rig| {
            rig.state.errors.len() == 1 && rig.state.errors[0].source == ErrorSource::JobFailed
        };
        // 空の project・state の型違い・state が無い・project の型違い・project の鍵が無い
        for project in [
            json!({}),
            json!({"state": 5, "filename": "b.gcode.3mf"}),
            json!({"state": null, "filename": "b.gcode.3mf", "task_id": 9}),
            json!({"state": ["printing"], "filename": "b.gcode.3mf"}),
            json!({"filename": "b.gcode.3mf"}),
            // 別のジョブでも、終わっている state(finished / stopped など)は「開始」ではない
            json!({"state": "finished", "filename": "b.gcode.3mf"}),
            json!({"state": "canceled", "filename": "b.gcode.3mf"}),
            // 開始でも、ファイル名も task_id も無ければ、別のジョブと確かめられない
            json!({"state": "printing"}),
            // 同じファイル名で、task_id も同じ(または無い)
            json!({"state": "printing", "filename": "a.gcode.3mf", "task_id": -1}),
            json!({"state": "printing", "filename": 5}),
            json!(5),
            json!([]),
        ] {
            let a = applied(rig.apply(info_project(project.clone())));
            assert!(a.closed.is_empty(), "{project}");
            assert!(still_open(&rig), "{project}");
        }
        rig.apply(json!({"type": "info", "code": 200, "data": {"state": "busy"}}));
        assert!(still_open(&rig));
        // 別の task_id で、終わっていない state なら、次のジョブの開始
        let mut rig = Rig::new();
        let mut v = job_report("failed", 1, "a.gcode.3mf");
        v["data"]["project"]["task_id"] = json!(5);
        rig.apply(v);
        assert_eq!(rig.state.errors.len(), 1);
        let a = applied(rig.apply(info_project(
            json!({"state": "printing", "filename": "a.gcode.3mf", "task_id": 6}),
        )));
        assert_eq!(a.closed, [1]);
        // 別のジョブがまた失敗したら、前の発生を閉じて新しい発生にする
        let mut rig = Rig::new();
        rig.apply(job_report("failed", 1, "a.gcode.3mf"));
        let a = applied(rig.apply(job_report("failed", 1, "b.gcode.3mf")));
        assert_eq!((a.closed, a.opened), (vec![1], vec![2]));
        // state が Other(知らない語)・空白の別のジョブは、開始と確かめられない(閉じない)
        for project in [
            json!({"state": "downloading", "filename": "c.gcode.3mf"}),
            json!({"state": " ", "filename": "c.gcode.3mf"}),
            json!({"state": "\n\t", "filename": "c.gcode.3mf", "task_id": 3}),
            json!({"state": "", "filename": "c.gcode.3mf"}),
        ] {
            let a = applied(rig.apply(info_project(project.clone())));
            assert!(a.closed.is_empty(), "{project}");
            assert_eq!(rig.state.errors.len(), 1, "{project}");
        }
    }

    #[test]
    fn job_failed_closes_only_for_a_running_or_preparing_next_job() {
        let opened = || {
            let mut rig = Rig::new();
            rig.apply(job_report("failed", 1, "a.gcode.3mf"));
            assert_eq!(rig.state.errors.len(), 1);
            rig
        };
        // 別のファイルでも、完了・取消(state か print_status)・知らない値・空白では閉じない
        for project in [
            json!({"state": "printing", "print_status": 2, "filename": "b.gcode.3mf"}),
            json!({"state": "printing", "print_status": 3, "filename": "b.gcode.3mf"}),
            json!({"state": "paused", "print_status": 2, "filename": "b.gcode.3mf"}),
            json!({"state": "finished", "print_status": 1, "filename": "b.gcode.3mf"}),
            json!({"state": "stopped", "print_status": 4, "filename": "b.gcode.3mf"}),
            json!({"state": "canceled", "filename": "b.gcode.3mf"}),
            json!({"state": "cancelled", "filename": "b.gcode.3mf"}),
            json!({"print_status": 2, "filename": "b.gcode.3mf"}),
            json!({"print_status": 3, "filename": "b.gcode.3mf"}),
            json!({"print_status": 0, "filename": "b.gcode.3mf"}),
            json!({"print_status": 8, "filename": "b.gcode.3mf"}),
            json!({"print_status": 10, "filename": "b.gcode.3mf"}),
            json!({"state": "idle", "print_status": 8, "filename": "b.gcode.3mf"}),
            json!({"state": " ", "filename": "b.gcode.3mf"}),
            json!({"state": "unknown", "filename": "b.gcode.3mf"}),
            json!({"state": "unknown", "print_status": 0, "filename": "b.gcode.3mf"}),
        ] {
            let mut rig = opened();
            let a = applied(rig.apply(info_project(project.clone())));
            assert!(a.closed.is_empty(), "{project}");
            assert_eq!(rig.state.errors.len(), 1, "{project}");
            assert!(rig.state.failed_job.is_some(), "{project}");
        }
        // 別のファイルで、printing / paused か、print_status が 1・4〜7・9(state が無い・知らない語でも)なら閉じる
        for project in [
            json!({"state": "printing", "filename": "b.gcode.3mf"}),
            json!({"state": " Paused ", "filename": "b.gcode.3mf"}),
            json!({"print_status": 1, "filename": "b.gcode.3mf"}),
            json!({"print_status": 4, "filename": "b.gcode.3mf"}),
            json!({"print_status": 5, "filename": "b.gcode.3mf"}),
            json!({"print_status": 6, "filename": "b.gcode.3mf"}),
            json!({"print_status": 7, "filename": "b.gcode.3mf"}),
            json!({"print_status": 9, "filename": "b.gcode.3mf"}),
            json!({"state": "downloading", "print_status": 9, "filename": "b.gcode.3mf"}),
            json!({"state": "printing", "filename": "a.gcode.3mf", "task_id": 8}),
        ] {
            let mut rig = opened();
            // 最後の例は、ファイル名が同じで task_id だけ別(前のジョブの task_id を足しておく)
            if project["task_id"].is_i64() {
                let mut rig2 = Rig::new();
                let mut v = job_report("failed", 1, "a.gcode.3mf");
                v["data"]["project"]["task_id"] = json!(5);
                rig2.apply(v);
                rig = rig2;
            }
            let a = applied(rig.apply(info_project(project.clone())));
            assert_eq!(a.closed, [1], "{project}");
            assert!(rig.state.errors.is_empty(), "{project}");
        }
    }

    #[test]
    fn job_end_is_decided_from_the_raw_state_not_the_masked_text() {
        // `failed` / `finished` / `printing` が知っている秘密に入っていて、表示の文字列が *** になっても、
        // 終了の判定は受信した値で行う
        let mut rig = Rig::new();
        rig.redactor = Redactor::new(["failed", "finished", "printing"]);
        rig.apply(job_report("failed", 1, "a.gcode.3mf"));
        let j = rig.state.job.as_ref().unwrap();
        assert_eq!(j.state.as_deref(), Some(MASK));
        assert_eq!(
            (j.state_kind, j.end),
            (Some(JobState::Failed), Some(JobEnd::Failed))
        );
        assert_eq!(rig.state.errors.len(), 1);
        rig.apply(job_report("finished", 1, "a.gcode.3mf"));
        assert_eq!(rig.state.job.as_ref().unwrap().end, Some(JobEnd::Finished));
        // 空白・大文字は受信した値の段で畳む。制御文字・ゼロ幅は除いてから変換する(表示と判定が食い違わない)
        let kind = |state: &str| {
            let mut rig = Rig::new();
            rig.apply(job_report(state, 0, "x"));
            rig.state.job.unwrap().state_kind
        };
        assert_eq!(kind(" FAILED "), Some(JobState::Failed));
        assert_eq!(kind("Printing"), Some(JobState::Printing));
        assert_eq!(kind("paused"), Some(JobState::Paused));
        assert_eq!(kind("preheating"), Some(JobState::Preheating));
        assert_eq!(kind("Auto_Leveling"), Some(JobState::AutoLeveling));
        assert_eq!(kind("stoped"), Some(JobState::Stopped));
        assert_eq!(kind("cancelled"), Some(JobState::Canceled));
        assert_eq!(kind("fai\u{200b}led"), Some(JobState::Failed));
        assert_eq!(kind("fai led"), Some(JobState::Other));
        assert_eq!(kind("done"), Some(JobState::Other));
        let mut rig = Rig::new();
        let mut v = info_sample();
        v["data"]["project"]["state"] = json!(5);
        rig.apply(v);
        assert_eq!(rig.state.job.as_ref().unwrap().state_kind, None);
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
    fn ace_feed_error_is_composed_from_the_last_code_of_every_box() {
        let report = |boxes: &[(u8, i64)]| {
            let boxes: Vec<Value> = boxes
                .iter()
                .map(|(id, c)| json!({"id": id, "feed_status": {"code": c}}))
                .collect();
            json!({"type": "multiColorBox", "code": 200, "data": {"multi_color_box": boxes}})
        };
        let feed_error = |rig: &Rig| {
            rig.state
                .errors
                .iter()
                .find(|e| e.source == ErrorSource::AceFeed)
                .map(|e| (e.code, e.occurrence))
        };
        let mut rig = Rig::new();
        let a = applied(rig.apply(report(&[(0, 1010), (1, 200)])));
        assert_eq!(a.opened, [1]);
        // 別の箱だけの部分更新(OK)でも、箱 0 のエラーは閉じない
        let a = applied(rig.apply(report(&[(1, 200)])));
        assert!(a.closed.is_empty() && a.opened.is_empty());
        assert_eq!(feed_error(&rig), Some((1010, 1)));
        // 箱 1 もエラーになっても、箱の id が小さい方(箱 0)の code のまま
        let a = applied(rig.apply(report(&[(1, 1011)])));
        assert!(a.closed.is_empty() && a.opened.is_empty());
        assert_eq!(feed_error(&rig), Some((1010, 1)));
        // 箱 0 が直ると、箱 1 のエラーに切り替わる(閉じて新しい発生)
        let a = applied(rig.apply(report(&[(0, 200)])));
        assert_eq!((a.closed, a.opened), (vec![1], vec![2]));
        assert_eq!(feed_error(&rig), Some((1011, 2)));
        // feed_status の無い更新・型違いの code では動かない
        rig.apply(json!({"type": "multiColorBox", "action": "autoUpdateInfo",
            "data": {"multi_color_box": [{"id": 0, "loaded_slot": 1}, {"id": 1, "feed_status": {"code": "x"}}]}}));
        assert_eq!(feed_error(&rig), Some((1011, 2)));
        // 全部の箱が OK になったら閉じる
        let a = applied(rig.apply(report(&[(1, 200)])));
        assert_eq!(a.closed, [2]);
        assert_eq!(feed_error(&rig), None);
        // 入力の配列の順に依らない
        let mut a = Rig::new();
        let mut b = Rig::new();
        a.apply(report(&[(0, 1010), (1, 1011), (2, 1012)]));
        b.apply(report(&[(2, 1012), (1, 1011), (0, 1010)]));
        assert_eq!(feed_error(&a).map(|e| e.0), Some(1010));
        assert_eq!(feed_error(&b).map(|e| e.0), Some(1010));
        assert_eq!(a.state.ace, b.state.ace);
        // 1 つの箱ごとに別の報告で届いても、同じ
        let mut c = Rig::new();
        c.apply(report(&[(2, 1012)]));
        c.apply(report(&[(1, 1011)]));
        assert_eq!(feed_error(&c).map(|e| e.0), Some(1011));
        c.apply(report(&[(0, 1010)]));
        assert_eq!(feed_error(&c).map(|e| e.0), Some(1010));
    }

    #[test]
    fn ace_updates_without_an_id_go_to_the_only_known_box() {
        let msg = |action: &str, boxes: Value| {
            json!({"type": "multiColorBox", "action": action, "code": 200,
                   "data": {"multi_color_box": boxes}})
        };
        let mut rig = Rig::new();
        rig.apply(box_sample());
        let full = rig.state.ace.clone();
        // autoUpdateInfo(id と loaded_slot)・id なし
        rig.apply(msg("autoUpdateInfo", json!([{"loaded_slot": 3}])));
        assert_eq!(rig.state.ace[0].loaded_slot, Some(3));
        // autoUpdateDryStatus(temp と drying_status)
        rig.apply(msg(
            "autoUpdateDryStatus",
            json!([{"temp": 50, "drying_status": {"status": 1, "remain_time": 30}}]),
        ));
        let b = &rig.state.ace[0];
        assert_eq!(
            (b.temp, b.drying.status, b.drying.remain_min),
            (Some(50), Some(1), Some(30))
        );
        assert_eq!(b.drying.target_temp, Some(0));
        // feedFilament(loaded_slot と feed_status)
        rig.apply(msg(
            "feedFilament",
            json!([{"loaded_slot": -1, "feed_status": {"code": 1010}}]),
        ));
        assert_eq!(rig.state.ace[0].loaded_slot, None);
        assert_eq!(rig.state.ace[0].feed_code, Some(1010));
        assert_eq!(rig.state.errors.len(), 1);
        assert_eq!(rig.state.errors[0].source, ErrorSource::AceFeed);
        // setInfo / refresh(slots を更新した箱)
        rig.apply(msg(
            "setInfo",
            json!([{"slots": [{"index": 1, "type": "ABS", "color": [9, 9, 9]}]}]),
        ));
        let b = &rig.state.ace[0];
        assert_eq!(b.slots.len(), 4);
        assert_eq!(b.slots[1].material.as_deref(), Some("ABS"));
        assert_eq!(b.slots[1].color, Some([9, 9, 9]));
        assert_eq!(b.slots[0], full[0].slots[0]);
        rig.apply(msg(
            "refresh",
            json!([{"slots": [{"index": 0, "type": "PLA"}]}]),
        ));
        assert_eq!(rig.state.ace[0].slots[0].material.as_deref(), Some("PLA"));
        assert_eq!(rig.state.ace.len(), 1);
        // 箱が 1 つのオブジェクト・data そのものの形・id が null
        rig.apply(msg("autoUpdateInfo", json!({"loaded_slot": 2})));
        assert_eq!(rig.state.ace[0].loaded_slot, Some(2));
        rig.apply(json!({"type": "multiColorBox", "data": {"loaded_slot": 1}}));
        assert_eq!(rig.state.ace[0].loaded_slot, Some(1));
        rig.apply(msg(
            "autoUpdateInfo",
            json!([{"id": null, "loaded_slot": 0}]),
        ));
        assert_eq!(rig.state.ace[0].loaded_slot, Some(0));

        // 対象が一意に決まらないときは捨てる: 箱を 2 つ知っている
        let mut rig = Rig::new();
        rig.apply(msg(
            "getInfo",
            json!([{"id": 0, "loaded_slot": 1}, {"id": 1, "loaded_slot": 2}]),
        ));
        let before = rig.state.ace.clone();
        rig.apply(msg("autoUpdateInfo", json!([{"loaded_slot": 3}])));
        rig.apply(msg("autoUpdateInfo", json!({"loaded_slot": 3})));
        rig.apply(json!({"type": "multiColorBox", "data": {"temp": 99}}));
        assert_eq!(rig.state.ace, before);
        // 箱を 1 つ知っていても、レポートに箱が 2 つ以上ある・id のある箱が一緒にある
        let mut rig = Rig::new();
        rig.apply(box_sample());
        let before = rig.state.ace.clone();
        rig.apply(msg(
            "autoUpdateInfo",
            json!([{"loaded_slot": 3}, {"loaded_slot": 2}]),
        ));
        rig.apply(msg(
            "autoUpdateInfo",
            json!([{"id": 0, "temp": 30}, {"loaded_slot": 2}]),
        ));
        assert_eq!(rig.state.ace[0].loaded_slot, before[0].loaded_slot);
        assert_eq!(rig.state.ace[0].temp, Some(30)); // id のある箱は通る
        // id があって範囲外・型違いなら、箱が 1 つでも当てない
        for id in [json!(300), json!(-1), json!("0"), json!(0.0), json!(true)] {
            rig.apply(msg("autoUpdateInfo", json!([{"id": id, "loaded_slot": 7}])));
            assert_eq!(rig.state.ace[0].loaded_slot, before[0].loaded_slot);
        }
        // 箱を 1 つも知らないときは、作らない
        let mut rig = Rig::new();
        rig.apply(msg("autoUpdateInfo", json!([{"loaded_slot": 3}])));
        rig.apply(msg("setInfo", json!([{"slots": [{"index": 0}]}])));
        assert!(rig.state.ace.is_empty());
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
        assert_eq!(cam(json!({"camera": 1.0})), None); // 整数だけ(小数は捨てる)
        assert_eq!(cam(json!({"camera": 0.6})), None);
        assert_eq!(cam(json!({})), None);
        assert_eq!(cam(json!(5)), None);
    }

    // ---- 範囲と丸め ----

    fn project_with(key: &str, value: Value) -> Job {
        let mut rig = Rig::new();
        let mut v = info_sample();
        v["data"]["project"][key] = value;
        rig.apply(v);
        rig.state.job.unwrap()
    }

    #[test]
    fn integer_fields_drop_fractions_and_float_fields_check_the_range_before_rounding() {
        // progress / 時間: 小数を許す。範囲は元の値で確かめてから丸める
        assert_eq!(project_with("progress", json!(100.4)).progress, None);
        assert_eq!(project_with("progress", json!(99.6)).progress, Some(100));
        assert_eq!(project_with("progress", json!(100.0)).progress, Some(100));
        assert_eq!(project_with("progress", json!(-0.4)).progress, None);
        assert_eq!(project_with("progress", json!(0.4)).progress, Some(0));
        assert_eq!(
            project_with("remain_time", json!(5.4)).remain_time_min,
            Some(5)
        );
        assert_eq!(
            project_with("print_time", json!(100_000.4)).print_time_min,
            None
        );
        // 整数だけ: 層・print_status・pause・task_id
        assert_eq!(project_with("curr_layer", json!(231.5)).curr_layer, None);
        assert_eq!(project_with("curr_layer", json!(231)).curr_layer, Some(231));
        assert_eq!(
            project_with("total_layers", json!(712.0)).total_layers,
            None
        );
        assert_eq!(project_with("print_status", json!(2.0)).print_status, None);
        assert_eq!(project_with("print_status", json!(2)).print_status, Some(2));
        assert!(!project_with("pause", json!(1.0)).paused);
        assert!(project_with("pause", json!(1)).paused);
        assert_eq!(project_with("task_id", json!(7.0)).task_id, None);
        assert_eq!(project_with("task_id", json!(7)).task_id, Some(7));
        // 温度
        let temp = |key: &str, v: Value| {
            let mut rig = Rig::new();
            let mut j = info_sample();
            j["data"]["temp"][key] = v;
            rig.apply(j);
            rig.state.nozzle
        };
        assert_eq!(temp("curr_nozzle_temp", json!(500.4)).current, None);
        assert_eq!(temp("curr_nozzle_temp", json!(239.6)).current, Some(240));
        assert_eq!(temp("curr_nozzle_temp", json!(-50.4)).current, None);
        assert_eq!(temp("curr_nozzle_temp", json!(-49.6)).current, Some(-50));
        assert_eq!(temp("target_nozzle_temp", json!(1e300)).target, None);

        // ACE: id・index・ステータス・RGB は整数だけ。温度・時間は小数を許す
        let mut rig = Rig::new();
        let boxes = |b: Value| json!({"type": "multiColorBox", "data": {"multi_color_box": [b]}});
        rig.apply(boxes(json!({"id": 0.0, "loaded_slot": 1})));
        assert!(rig.state.ace.is_empty());
        rig.apply(boxes(json!({"id": 0, "loaded_slot": 1.5, "temp": 27.4, "status": 1.0,
            "drying_status": {"status": 1.0, "target_temp": 45.4, "duration": 60.4, "remain_time": 30.6},
            "slots": [{"index": 7.4, "type": "PLA"}, {"index": 7.0}, {"index": 0, "color": [255.0, 0, 0], "status": 5.0, "type": "PLA"}]})));
        let b = &rig.state.ace[0];
        assert_eq!((b.loaded_slot, b.temp), (None, Some(27)));
        assert_eq!(
            b.drying,
            Drying {
                status: None,
                target_temp: Some(45),
                duration_min: Some(60),
                remain_min: Some(31)
            }
        );
        assert_eq!(b.slots.len(), 1); // index 7.4・7.0 は捨てる。0 は材質だけ読めた
        assert_eq!((b.slots[0].color, b.slots[0].status), (None, None));
        rig.apply(boxes(
            json!({"id": 0, "slots": [{"index": 7, "type": "PETG"}]}),
        ));
        assert_eq!(rig.state.ace[0].slots.len(), 2);
        assert_eq!(rig.state.ace[0].slots[1].index, 7);
        assert_eq!(temp_value(Some(&json!(500.4))), None);
        assert_eq!(temp_value(Some(&json!(500.0))), Some(500));
    }

    // ---- valid_info ----

    #[test]
    fn valid_info_needs_a_readable_state_project_or_temp() {
        let valid = |data: Value| {
            let mut rig = Rig::new();
            applied(rig.apply(json!({"type": "info", "code": 200, "data": data}))).valid_info
        };
        // 空・全部不正・コードだけ
        for data in [
            json!({}),
            json!({"model": "Anycubic Kobra 3", "version": "1.2.3"}),
            json!({"state": 5, "project": 5, "temp": 5}),
            json!({"state": "", "project": [], "temp": {}}),
            // 有効な項目が 1 つも読めない project(空・全項目が型違い・範囲外)
            json!({"project": {}}),
            json!({"project": {"filename": 5, "state": ["x"], "progress": "50", "curr_layer": -3}}),
            json!({"project": {"print_status": 0, "pause": 7, "task_id": 1.5}}),
            json!({"temp": {"curr_nozzle_temp": "hot", "curr_hotbed_temp": 9999}}),
            json!({"project": "x"}),
            json!(null),
            json!([1]),
        ] {
            assert!(!valid(data.clone()), "{data}");
        }
        // 有効に読めた部分応答
        for data in [
            json!({"state": "free"}),
            json!({"state": "busy", "project": 5}),
            json!({"project": null}),
            json!({"project": {"filename": "a.gcode.3mf"}}),
            json!({"project": {"progress": 12.4, "state": 5}}),
            json!({"temp": {"curr_nozzle_temp": 20}}),
            json!({"temp": {"target_hotbed_temp": 60.2, "curr_nozzle_temp": "x"}}),
        ] {
            assert!(valid(data.clone()), "{data}");
        }
        let mut rig = Rig::new();
        assert!(applied(rig.apply(info_sample())).valid_info);
    }

    // ---- 発生番号 ----

    #[test]
    fn occurrence_counter_stops_at_the_maximum() {
        let mut rig = Rig::new();
        rig.counter.store(u64::MAX - 1, Ordering::Relaxed);
        let err = |code: i64| json!({"type": "info", "code": code, "msg": "x", "data": {"state": "busy"}});
        let a = applied(rig.apply(err(5)));
        assert_eq!(a.opened, [u64::MAX]);
        assert_eq!(rig.counter.load(Ordering::Relaxed), u64::MAX);
        // 上限に達したら、新しく振らない(0 や既出の番号に戻らない)。今のエラーはそのまま残す
        let a = applied(rig.apply(err(6)));
        assert!(a.opened.is_empty() && a.closed.is_empty());
        assert_eq!(rig.state.errors.len(), 1);
        assert_eq!(
            (rig.state.errors[0].code, rig.state.errors[0].occurrence),
            (5, u64::MAX)
        );
        let a = applied(rig.apply(json!({"type": "tempature", "code": -2, "data": {}})));
        assert!(a.opened.is_empty());
        assert_eq!(rig.state.errors.len(), 1);
        assert_eq!(rig.counter.load(Ordering::Relaxed), u64::MAX);
        // 閉じるのは番号が要らないので通る
        let a = applied(rig.apply(err(200)));
        assert_eq!(a.closed, [u64::MAX]);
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

    /// 照合用のファイル名(`Job::model_name`)は、表示用に伏せる前の値から作る。実機の長いファイル名
    /// (英数字 16 文字以上)は、表示では `***` になっても、照合用には残る。規則に合わないものは持たない。
    /// `Debug` は中身を出さない(秘密と同じ形の値が残っても、`{:?}` に出ない)。
    #[test]
    fn the_match_name_keeps_a_long_real_file_name_but_never_shows_it() {
        const LONG: &str = "AnodizedWidgetBracketLong_v2_with_support_plate1.gcode.3mf";
        assert!(LONG.len() > 40);
        let mut rig = Rig::new();
        let mut v = info_sample();
        v["data"]["project"]["filename"] = json!(format!("/sdcard/model/{LONG}"));
        rig.apply(v);
        let job = rig.state.job.as_ref().unwrap();
        // 表示用は伏せる(英数字 16 文字以上が `***`)
        let shown = job.filename.as_deref().unwrap();
        assert!(shown.contains(MASK), "{shown}");
        assert!(!shown.contains("AnodizedWidget"));
        // 照合用は最後の要素がそのまま残る
        let name = job.model_name.as_ref().expect("照合用の名前");
        assert_eq!(name, &ModelName::new(LONG).unwrap());
        // Debug に出ない(Job・PrinterState の Debug にも)
        assert_eq!(format!("{name:?}"), "ModelName(..)");
        let dbg = format!("{:?}", rig.state);
        assert!(!dbg.contains("AnodizedWidget"), "{dbg}");
        // 秘密と同じ形の名前: 表示は伏せ、照合用には残り、Debug には出ない
        let mut v = info_sample();
        v["data"]["project"]["filename"] = json!(format!("{TOKEN}.gcode.3mf"));
        rig.apply(v);
        let job = rig.state.job.as_ref().unwrap();
        assert!(!job.filename.as_deref().unwrap_or("").contains(TOKEN));
        assert_eq!(
            job.model_name,
            ModelName::new(&format!("{TOKEN}.gcode.3mf"))
        );
        assert!(!format!("{:?}", rig.state).contains(TOKEN));
        // 規則に合わないもの(`..`・制御文字・許さない文字・先頭の `.`・長すぎる)は持たない
        for bad in [
            "/a/..",
            "a..b.gcode",
            ".hidden.gcode",
            "a\nb.gcode",
            "a;b.gcode",
            "a$(b).gcode",
            "",
        ] {
            let mut v = info_sample();
            v["data"]["project"]["filename"] = json!(bad);
            rig.apply(v);
            assert_eq!(
                rig.state.job.as_ref().and_then(|j| j.model_name.clone()),
                None,
                "{bad:?}"
            );
        }
        let mut v = info_sample();
        v["data"]["project"]["filename"] = json!("a".repeat(300));
        rig.apply(v);
        assert_eq!(rig.state.job.as_ref().unwrap().model_name, None);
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
        let s = format!("{} {}", "x".repeat(8), TOKEN);
        let out = with.clean(&s, 10);
        assert_eq!(out, "xxxxxxxx *");
        assert_clean(&out);
        // 英数字が秘密につながっていれば、長い英数字の形と秘密の範囲がまとまって 1 つになる
        assert_eq!(
            with.clean(&format!("{}{}", "x".repeat(8), TOKEN), 10),
            "***"
        );
        // 長さで切る
        assert_eq!(r.clean(&"あ".repeat(300), 255).chars().count(), 255);
        // 空でない秘密は、1〜3 文字でも全部照合する(重なる一致はまとめて 1 つ)
        assert_eq!(
            Redactor::new(["ab", "abc", "abcd"]).clean("ab abc abcd", 50),
            "*** *** ***"
        );
        assert_eq!(
            Redactor::new(["a", "ab", "abc"]).clean("banana abc", 50),
            "b***n***n*** ***"
        );
        // 空の秘密は使わない
        assert_eq!(Redactor::new([""]).clean("abc", 50), "abc");
        assert!(format!("{with:?}").contains("Redactor") && !format!("{with:?}").contains(TOKEN));
    }

    #[test]
    fn secrets_are_also_matched_after_the_same_cleaning_as_the_input() {
        // 秘密に制御文字・ゼロ幅が入っていても、掃除した値で照合する
        assert_eq!(
            Redactor::new(["pa\u{200b}ss"]).clean("my pass here", 50),
            "my *** here"
        );
        assert_eq!(Redactor::new(["pa\nss"]).clean("my pass", 50), "my ***");
        // 掃除前の値(制御文字つき)とも矛盾しない
        assert_eq!(
            Redactor::new(["pa\u{200b}ss"]).clean("my pa\u{200b}ss", 50),
            "my ***"
        );
        // 制御文字だけの秘密は、掃除すると空になるので何も伏せない
        assert_eq!(Redactor::new(["\u{200b}\n"]).clean("abc", 50), "abc");
        // 1 文字の秘密も効く
        let r = Redactor::new(["x"]);
        assert_eq!(r.clean("axbxc", 50), "a***b***c");
        assert_eq!(r.identifier("PLAx", 16), None);
        // 秘密は 1〜3 文字でも、状態の中の文字列に残らない
        let mut rig = Rig::new();
        rig.redactor = Redactor::new(["TES"]);
        let mut v = info_sample();
        v["msg"] = json!("xx TES yy");
        v["code"] = json!(5);
        rig.apply(v);
        assert_eq!(rig.state.errors[0].msg, "xx *** yy");
    }

    #[test]
    fn known_secrets_and_shapes_are_collected_from_the_cleaned_original_and_masked_once() {
        // パスワードが URL の `https://` と同じでも、URL の形の検出が崩れない
        let r = Redactor::new(["https://"]);
        assert_eq!(r.clean("go https://evil.example/x now", 200), "go *** now");
        assert_eq!(
            Redactor::new(["://"]).clean("a http://h/p b", 200),
            "a *** b"
        );
        // IPv4 の一部が秘密でも、IPv4 の形の全体を伏せる(残りの `.1` が出ない)
        assert_eq!(
            Redactor::new(["192.0.2"]).clean("ip 192.0.2.1 ok", 200),
            "ip *** ok"
        );
        // MAC・IPv6 の一部が秘密でも同じ
        assert_eq!(
            Redactor::new(["aa:bb"]).clean("m aa:bb:cc:dd:ee:ff e", 200),
            "m *** e"
        );
        assert_eq!(
            Redactor::new(["ffff"]).clean("x ::ffff:192.0.2.1 y", 200),
            "x *** y"
        );
        // 長い英数字の途中に秘密があっても、全体を 1 つで伏せる
        assert_eq!(
            Redactor::new(["CDEF"]).clean("k ABCDEFGHIJKLMNOPQRSTU z", 200),
            "k *** z"
        );
        // 重なる 2 つの秘密(`abcd` と `cdef`)は 1 つにまとまり、残りが出ない
        assert_eq!(
            Redactor::new(["abcd", "cdef"]).clean("1 abcdef 2", 200),
            "1 *** 2"
        );
        // 伏せたあとで長さを切る
        assert_eq!(
            Redactor::new(["https://"]).clean("xxxxx https://evil.example/aaaa", 8),
            "xxxxx **"
        );
        // IPv6 の IPv4 混在表記
        let r = Redactor::without_secrets();
        for t in [
            "::ffff:192.0.2.1",
            "64:ff9b::192.0.2.1",
            "1:2:3:4:5:6:192.0.2.1",
            "::ffff:c000:201",
            "2001:db8::192.0.2.33",
        ] {
            assert_eq!(
                r.clean(&format!("addr {t} end"), 200),
                "addr *** end",
                "{t}"
            );
        }
        assert_eq!(r.clean("[::ffff:192.0.2.1]:8080", 200), "[***]:8080");
        assert_eq!(r.clean("at 12:34:56.789 ok", 200), "at 12:34:56.789 ok");
        // 取り込み: 状態に入る文字列でも同じ
        let mut rig = Rig::new();
        let mut v = info_sample();
        v["code"] = json!(5);
        v["msg"] = json!("peer ::ffff:192.0.2.1 and 64:ff9b::192.0.2.1");
        rig.apply(v);
        assert_eq!(rig.state.errors[0].msg, "peer *** and ***");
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
        // ファームウェア: 数字のかたまりが 4 つの版は IPv4 と区別できないので「不明」。それ以外は残す。
        // 知っている IP と一致すれば None
        assert_eq!(r.firmware("2.4.6.7").as_deref(), Some("2.4.6.7")); // 確認済みの版は完全一致だけ残す
        assert_eq!(r.firmware(" 2.4.6.7 ").as_deref(), Some("2.4.6.7"));
        assert_eq!(r.firmware("2.4.6.8"), None);
        assert_eq!(r.firmware("12.4.6.7"), None);
        assert_eq!(r.firmware("2.4.6").as_deref(), Some("2.4.6"));
        assert_eq!(r.firmware("2.4.6.7.1"), None); // 5 個は IPv4 の形の検査を通す(先頭の 4 組が IPv4 の形)
        assert_eq!(r.firmware("192.168.0.5.1"), None);
        assert_eq!(r.firmware("2.4").as_deref(), Some("2.4"));
        assert_eq!(r.firmware("2.4\n192.168.0.5"), None); // 改行を除くと版の形になっても、除く前の値で見る
        assert_eq!(r.firmware("2.4\u{200b}.6.7"), None);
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
        // IPv4 の例外は、欄全体が版の形(数字 1〜4 桁を `.` でつないだ 2〜5 個で、4 個ではない)のときだけ
        assert_eq!(r.firmware("1.2.3.4.5"), None);
        assert_eq!(r.firmware(" 1.2.3.4 "), None);
        assert_eq!(r.firmware(" 1.2.3 ").as_deref(), Some("1.2.3"));
        // 4 桁のかたまりを含む 4 個は IPv4 の形ではない(先頭が語の途中)ので、IPv4 の検査を通しても残る
        assert_eq!(r.firmware("1234.5.6.7").as_deref(), Some("1234.5.6.7"));
        assert_eq!(r.firmware("1.2.3.4.5.6"), None); // 6 個は版の形ではない
        assert_eq!(r.firmware("12345.1.2.3.4"), None);
        assert_eq!(r.firmware("v1.2.3.4"), None); // 欄全体が数字とドットではない
        assert_eq!(r.firmware("2.4.6.7 beta"), None);
        assert_eq!(r.firmware("2.4.6.7-rc1"), None);
        // 版の形でも、知っている秘密(IP を含む)との一致は伏せる
        assert_eq!(r.firmware("192.0.2.10"), None);
        assert_eq!(Redactor::new(["6.7"]).firmware("2.4.6.7"), None);
        assert_eq!(Redactor::new(["2.4.6.7"]).firmware("2.4.6.7"), None); // 確認済みの版でも、秘密との一致は伏せる
        assert_eq!(Redactor::new(["4.6"]).firmware("2.4.6"), None);
        assert_eq!(Redactor::new(["4"]).firmware("2.4.6"), None);
        // 文字種の検査は、長さで切る前の値に対して行う(上限より後ろの禁止文字も見逃さない)
        assert_eq!(r.identifier(&format!("{}<", "a ".repeat(20)), 16), None);
        assert_eq!(r.identifier(&format!("{}/x", "a ".repeat(40)), 64), None);
        assert_eq!(r.firmware(&format!("{}<", "a ".repeat(40))), None);
        assert!(r.identifier(&"a ".repeat(20), 16).is_some());
        // 伏せたあとの値にも禁止文字が入らない(秘密が混ざれば不明)
        assert_eq!(r.identifier("PLA TESTUSER", 64), None);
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
            model_name: None,
            state: None,
            state_kind: None,
            task_id: None,
            print_status: None,
            progress: None,
            curr_layer: None,
            total_layers: None,
            print_time_min: None,
            remain_time_min: Some(u32::MAX),
            paused: false,
            resuming: false,
            end: None,
        };
        // 範囲外の値は読み込みで落ちるが、型として大きな値を渡されても panic しない
        assert!(job.eta(SystemTime::UNIX_EPOCH).is_some());
        assert_eq!(
            job.eta(SystemTime::UNIX_EPOCH + Duration::from_secs(u64::MAX / 2)),
            None
        );
    }

    // ---- 再レビューの指摘 ----

    #[test]
    fn shapes_next_to_removed_control_characters_are_still_masked() {
        let r = Redactor::without_secrets();
        let c = |s: &str| r.clean(s, 200);
        // 改行・タブ・ゼロ幅・行区切りの直後・直前にある形(除いたあとは英数字につながって見える)
        assert_eq!(c("error\nAA:BB:CC:DD:EE:FF"), "error***");
        assert_eq!(c("error\tAA:BB:CC:DD:EE:FF"), "error***");
        assert_eq!(c("error\u{200b}AA:BB:CC:DD:EE:FF"), "error***");
        assert_eq!(c("error\u{2028}aa-bb-cc-dd-ee-ff"), "error***");
        assert_eq!(c("AA:BB:CC:DD:EE:FF\nerror"), "***error");
        assert_eq!(c("AA:BB:CC:DD:EE:FF\u{200b}xyz"), "***xyz");
        // 日本語(複数バイト)のあとでも、除いたあとの位置に正しく写る
        assert_eq!(c("日本\nAA:BB:CC:DD:EE:FF 語"), "日本*** 語");
        // IPv4: 直前の数字につながって見える
        assert_eq!(c("x1\n192.168.0.1"), "x1***");
        assert_eq!(c("192.168.0.1\nx"), "***x");
        assert_eq!(c("ip\u{200b}203.0.113.9"), "ip***");
        // URL・長い英数字
        assert!(!c("see\nhttp://h.example/p").contains("h.example"));
        assert!(!c("a\u{200b}http://h.example/p").contains("h.example"));
        assert_eq!(c("abc\nabcdefghijklmnopqrstu"), "***");
        assert_eq!(c("abcdefgh\u{200b}ijklmnopq"), "***");
        // 秘密(受信の形のままの値)も、除いた文字のそばで一致を失わない
        let with = Redactor::new(["TE\nST"]);
        assert_eq!(with.clean("xTE\nSTy", 50), "x***y");
        assert_eq!(with.clean("xTESTy", 50), "x***y");
        // 識別子も同じ(除くと区切りが消えて IPv4 の形が現れる)
        assert_eq!(r.identifier("Kobra\n192.168.0.5", 64), None);
        // 状態に入った値にも残らない
        let mut rig = Rig::new();
        rig.apply(json!({"type": "info", "code": 200, "data": {"project": {
            "filename": "x\nAA:BB:CC:DD:EE:FF\t192.0.2.55\u{200b}", "state": "e\r203.0.113.9"
        }, "model": "K\n192.168.0.5"}}));
        let t = all_text(&rig.state);
        for leaked in ["AA:BB", "192.0.2.55", "203.0.113.9", "192.168.0.5"] {
            assert!(!t.contains(leaked), "{leaked} が残った: {t}");
        }
        assert_eq!(rig.state.model_name, None);
    }

    #[test]
    fn symbol_only_secrets_drop_the_whole_field() {
        for (secret, dirty) in [("*", "x*y"), ("**", "x**y"), ("***", "x***y")] {
            let r = Redactor::new([secret]);
            // 伏せたあとの値(`***`)にも秘密が残るので、欄ごと捨てる
            assert_eq!(r.clean(dirty, 200), "", "{secret}");
            // 秘密を含まない値は、そのまま
            assert_eq!(r.clean("abc", 200), "abc", "{secret}");
        }
        // `.` は伏せ字に含まれないので、伏せて残る
        assert_eq!(Redactor::new(["."]).clean("a.b", 200), "a***b");
        assert_eq!(Redactor::new(["**"]).clean("a**b", 200), "");
        assert_eq!(Redactor::new(["***"]).clean("a***b", 200), "");
        assert_eq!(Redactor::new(["*"]).clean("***", 200), "");
        assert_eq!(Redactor::new(["."]).clean("3.14", 200), "3***14");
        // 識別子にもならない
        assert_eq!(Redactor::new(["*"]).identifier("a*b", 64), None);
        // 状態にも入らない(欄ごと捨てて、ほかの欄は残る)
        let mut rig = Rig::new();
        rig.redactor = Redactor::new(["*"]);
        rig.apply(json!({"type": "info", "code": 5, "msg": "bad * value", "data": {
            "state": "busy", "project": {"filename": "a*b.gcode.3mf", "progress": 40, "state": "printing"}
        }}));
        let j = rig.state.job.as_ref().unwrap();
        assert_eq!((j.filename.as_deref(), j.progress), (None, Some(40)));
        assert_eq!(j.state.as_deref(), Some("printing"));
        assert_eq!(rig.state.errors[0].msg, "");
        assert!(!all_text(&rig.state).contains('*'), "{:?}", rig.state);
    }

    #[test]
    fn secret_matches_stay_linear_for_short_secrets() {
        // 短い秘密で一致が本文の全位置に出ても、結果は 1 つの伏せ字(上限の 256 KiB でも一時メモリは本文の長さ程度)。
        // 本文は、形の検査では伏せられない `_` の連続にして、秘密の一致だけで伏せられることを確かめる
        let body = "_".repeat(256 * 1024);
        let r = Redactor::new(["_", "__"]);
        assert_eq!(Redactor::without_secrets().clean(&body, 200).len(), 200);
        assert_eq!(r.clean(&body, 200), "***");
        assert_eq!(r.clean(&format!("{body} b"), 200), "*** b");
        // 重なる一致は、開始位置ごとにいちばん遠い終わりでまとまる
        assert_eq!(Redactor::new(["abab", "bab"]).clean("xababx", 50), "x***x");
        assert_eq!(Redactor::new(["ab", "ba"]).clean("xababy", 50), "x***y");
        // 離れた一致は別の範囲
        assert_eq!(Redactor::new(["ab"]).clean("ab--ab", 50), "***--***");
    }

    #[test]
    fn out_of_range_numbers_drop_only_their_keys() {
        // serde_json は f64 に収まらない数で全体の読み取りに失敗する(ここから先がその回避の対象)
        assert!(serde_json::from_slice::<Value>(b"[1e400]").is_err());
        let mut rig = Rig::new();
        let body = r#"{"type":"info","code":200,"msg":"1e400 \" -1e999","data":{
            "state":"busy",
            "project":{"filename":"x-1e400\\\"2e999.3mf","progress":42,"remain_time":1e400,
                       "print_time":-1e400,"supplies_usage":123456789012345678901234567890,
                       "curr_layer":7,"total_layers":1E+999,"task_id":-1E-999},
            "temp":{"curr_nozzle_temp":210,"target_nozzle_temp":1.5e+9999,"curr_hotbed_temp":60}
        }}"#;
        let a = applied(rig.apply_bytes(body.as_bytes()));
        assert!(a.valid_info);
        let j = rig.state.job.as_ref().unwrap();
        assert_eq!(j.progress, Some(42));
        assert_eq!(j.curr_layer, Some(7));
        assert_eq!(
            (j.remain_time_min, j.print_time_min, j.total_layers),
            (None, None, None)
        );
        assert_eq!(j.filename.as_deref(), Some("x-1e400\\\"2e999.3mf"));
        assert_eq!(rig.state.printer_state.as_deref(), Some("busy"));
        assert_eq!(
            (
                rig.state.nozzle.current,
                rig.state.nozzle.target,
                rig.state.bed.current
            ),
            (Some(210), None, Some(60))
        );
        // 桁の長い整数だけでも、ほかの鍵は残る
        let mut rig = Rig::new();
        rig.apply_bytes(
            br#"{"type":"tempature","code":200,"data":{"curr_nozzle_temp":123456789012345678901234567890,"curr_hotbed_temp":55}}"#,
        );
        assert_eq!(
            (rig.state.nozzle.current, rig.state.bed.current),
            (None, Some(55))
        );
        // 400 桁の整数(f64 に収まらない)も同じ
        let huge = "9".repeat(400);
        let mut rig = Rig::new();
        rig.apply_bytes(
            format!(r#"{{"type":"tempature","code":200,"data":{{"curr_nozzle_temp":{huge},"curr_hotbed_temp":55}}}}"#)
                .as_bytes(),
        );
        assert_eq!(
            (rig.state.nozzle.current, rig.state.bed.current),
            (None, Some(55))
        );
        // 文法に合わない字句は置き換えない(壊れた JSON は壊れたまま捨てる)
        for bad in [
            &b"{\"type\":\"info\",\"data\":{\"x\":1e400,}}"[..],
            b"{\"type\":\"info\",\"x\":01e400}",
            b"{\"type\":\"info\",\"x\":1e}",
            b"{\"type\":\"info\",\"x\":-}",
            b"{\"type\":\"info\"",
        ] {
            assert_eq!(
                Rig::new().apply_bytes(bad),
                Outcome::Dropped,
                "{}",
                String::from_utf8_lossy(bad)
            );
        }
        // 置き換えるものが無ければ何もしない。文字列の中は触らない
        assert_eq!(
            replace_out_of_range_numbers(br#"{"a":"1e400","b":1.5e3}"#),
            None
        );
        assert_eq!(
            replace_out_of_range_numbers(br#"{"a":"1e400","b":-1e400,"c":[2e999,3]}"#).as_deref(),
            Some(&br#"{"a":"1e400","b":false,"c":[false,3]}"#[..])
        );
    }

    // ---- 3 回目の再レビューの指摘 ----

    #[test]
    fn out_of_range_numbers_are_not_read_as_null() {
        let info = |data: &str| format!(r#"{{"type":"info","code":200,"data":{data}}}"#);
        // `project: 1e400` は「ジョブなし」(null)ではない。ジョブも失敗のアラートも残り、有効な info にも数えない
        let mut rig = Rig::new();
        let mut v = job_report("failed", 1, "a.gcode.3mf");
        v["data"]["last_project"] = json!({"filename": "b.gcode.3mf", "state": "finished"});
        rig.apply(v);
        assert_eq!(rig.state.errors.len(), 1);
        assert!(rig.state.job.is_some() && rig.state.last_job.is_some());
        let before = rig.state.clone();
        let a = applied(rig.apply_bytes(info(r#"{"project":1e400}"#).as_bytes()));
        assert!(!a.valid_info && a.closed.is_empty() && a.opened.is_empty());
        assert_eq!(rig.state, before);
        // `last_project: 1e400` でも、前回のジョブは残る(null は消す)
        let a = applied(rig.apply_bytes(info(r#"{"last_project":-1e400}"#).as_bytes()));
        assert!(!a.valid_info);
        assert_eq!(rig.state, before);
        // 比べ: null なら消える
        rig.apply_bytes(info(r#"{"last_project":null}"#).as_bytes());
        assert_eq!(rig.state.last_job, None);
        // ACE の箱の `id: 1e400` は、`id: null`(= 既知の 1 つの箱への更新)ではない
        let mut rig = Rig::new();
        rig.apply(box_sample());
        let before = rig.state.clone();
        let boxes = |id: &str| {
            format!(
                r#"{{"type":"multiColorBox","code":200,"data":{{"multi_color_box":[{{"id":{id},"temp":99,"loaded_slot":3}}]}}}}"#
            )
        };
        rig.apply_bytes(boxes("1e400").as_bytes());
        assert_eq!(rig.state, before);
        rig.apply_bytes(boxes("-1E999").as_bytes());
        assert_eq!(rig.state, before);
        // 比べ: null なら、既知の 1 つの箱への更新
        rig.apply_bytes(boxes("null").as_bytes());
        assert_eq!(rig.state.ace[0].temp, Some(99));
        // 温度・進捗の欄だけ捨てる動きは変わらない
        let mut rig = Rig::new();
        let a = applied(rig.apply_bytes(
            info(r#"{"temp":{"curr_nozzle_temp":1e400,"curr_hotbed_temp":60},"project":{"progress":5e999,"curr_layer":3}}"#)
                .as_bytes(),
        ));
        assert!(a.valid_info);
        assert_eq!(rig.state.nozzle.current, None);
        assert_eq!(rig.state.bed.current, Some(60));
        let j = rig.state.job.as_ref().unwrap();
        assert_eq!((j.progress, j.curr_layer), (None, Some(3)));
    }

    #[test]
    fn shapes_with_removed_characters_on_both_the_boundary_and_the_inside_are_masked() {
        let r = Redactor::without_secrets();
        let c = |s: &str| r.clean(s, 200);
        // MAC: 手前に除く文字があり、内部にもある(手前だけ・内部だけでは外れなかった)
        assert_eq!(c("x\nAA:\u{200B}BB:CC:DD:EE:FF"), "x***");
        assert_eq!(c("x\u{200b}aa-bb-\tcc-dd-ee-ff"), "x***");
        assert_eq!(c("x\nAABB.\u{200B}CCDD.EEFF"), "x***");
        // 後ろ側と、両側
        assert_eq!(c("AA:\u{200B}BB:CC:DD:EE:FF\nxyz"), "***xyz");
        assert_eq!(c("x\nAA:BB:CC:\u{200B}DD:EE:FF\ty"), "x***y");
        // 除く文字が無ければ、英数字につながった形は MAC ではない(誤検出の増加なし)
        assert_eq!(c("xAA:BB:CC:DD:EE:FF"), "xAA:BB:CC:DD:EE:FF");
        // IPv4: 手前が数字で、内部にも除く文字がある
        assert_eq!(c("x1\n192.\u{200B}168.0.1"), "x1***");
        assert_eq!(c("7\u{200b}203.0.1\t13.9"), "7***");
        // 後ろが数字でも、そこに除く文字があれば形は終わる
        assert_eq!(c("192.1\u{200b}68.0.1\n555"), "***555");
        assert_eq!(c("x1\n192.1\u{200b}68.0.1\n555"), "x1***555");
        assert_eq!(c("192.168.0.1555"), "192.168.0.1555");
        // URL: 手前と内部
        let u = c("x\nhtt\u{200B}p://h.example/p");
        assert!(!u.contains("h.example") && !u.contains("p://"), "{u}");
        let u = c("a\u{200b}ht\ttps://\u{200b}h.example/p\nz");
        assert!(!u.contains("h.example"), "{u}");
        // 長い英数字: 手前と内部
        assert_eq!(c("x\nabcdefgh\u{200B}ijklmnopq"), "***");
        assert_eq!(c("abcdefgh\u{200B}ijklmnopq\ty"), "***");
        // 識別子も同じ
        assert_eq!(r.identifier("K\n192.\u{200b}168.0.5", 64), None);
        // 状態に入った値にも残らない
        let mut rig = Rig::new();
        rig.apply(json!({"type": "info", "code": 200, "data": {"project": {
            "filename": "x\nAA:\u{200B}BB:CC:DD:EE:FF", "state": "e1\n203.\u{200b}0.113.9"
        }}}));
        let t = all_text(&rig.state);
        for leaked in ["AA:", "203.0", "EE:FF", "113.9"] {
            assert!(!t.contains(leaked), "{leaked} が残った: {t}");
        }
    }

    #[test]
    fn print_status_is_not_carried_over_to_a_different_task_id() {
        let mut rig = Rig::new();
        let mut v = job_report("failed", 1, "a.gcode.3mf");
        v["data"]["project"]["task_id"] = json!(5);
        rig.apply(v);
        assert_eq!(rig.state.errors.len(), 1);
        // 同じ ID から `print_status: 1` だけが届く(状態なし)
        rig.apply(info_project(
            json!({"filename": "a.gcode.3mf", "task_id": 5, "print_status": 1}),
        ));
        assert_eq!(rig.state.job.as_ref().unwrap().print_status, Some(1));
        // 比べ: 同じ ID なら持ち越す
        rig.apply(info_project(
            json!({"filename": "a.gcode.3mf", "task_id": 5}),
        ));
        assert_eq!(rig.state.job.as_ref().unwrap().print_status, Some(1));
        // 別の ID(同名)が状態もステータスもなく届いても、ID 5 のステータスで開始とみなさない
        let a = applied(rig.apply(info_project(
            json!({"filename": "a.gcode.3mf", "task_id": 6}),
        )));
        assert!(a.closed.is_empty());
        let j = rig.state.job.as_ref().unwrap();
        assert_eq!((j.task_id, j.print_status), (Some(6), None));
        assert_eq!(rig.state.errors.len(), 1);
        assert!(rig.state.failed_job.is_some());
        // 片方の ID がわからなければ、これまでどおり持ち越す(同名の続き)
        let mut rig = Rig::new();
        rig.apply(info_project(
            json!({"filename": "a.gcode.3mf", "state": "printing", "print_status": 4}),
        ));
        rig.apply(info_project(
            json!({"filename": "a.gcode.3mf", "task_id": 9}),
        ));
        assert_eq!(rig.state.job.as_ref().unwrap().print_status, Some(4));
    }

    #[test]
    fn state_validity_and_kind_come_from_the_received_value_not_the_masked_text() {
        // 認証情報に `failed` と `*` がある: `failed` は伏せて `***` になり、`*` を含むので欄ごと捨てられる
        let mut rig = Rig::new();
        rig.redactor = Redactor::new(["failed", "*"]);
        let a = applied(rig.apply(info_project(json!({"state": "failed"}))));
        assert!(a.valid_info);
        let j = rig.state.job.as_ref().unwrap();
        assert_eq!(j.state, None);
        assert_eq!(
            (j.state_kind, j.end),
            (Some(JobState::Failed), Some(JobEnd::Failed))
        );
        assert_eq!(rig.state.errors.len(), 1);
        assert_eq!(rig.state.errors[0].source, ErrorSource::JobFailed);
        // 続く更新(state だけ)も、ジョブとして読まれる
        let a = applied(rig.apply(info_project(json!({"state": " Printing\n"}))));
        assert!(a.valid_info);
        assert_eq!(
            rig.state.job.as_ref().unwrap().state_kind,
            Some(JobState::Printing)
        );
        // 受信した値が空白・制御文字だけなら、読めた項目に数えない
        let mut rig = Rig::new();
        rig.redactor = Redactor::new(["failed", "*"]);
        for state in ["", " ", "\n\t", "\u{200b}", " \u{200b}\r"] {
            let a = applied(rig.apply(info_project(json!({"state": state}))));
            assert!(!a.valid_info, "{state:?}");
            assert_eq!(rig.state.job, None, "{state:?}");
        }
        // 全体の `state` も、受信した値で有効かを決める(表示の値は捨てられても、読めたことは変わらない)
        let mut rig = Rig::new();
        rig.redactor = Redactor::new(["busy", "*"]);
        let a = applied(rig.apply(json!({"type": "info", "code": 200, "data": {"state": "busy"}})));
        assert!(a.valid_info);
        assert_eq!(rig.state.printer_state, None);
        let a = applied(rig.apply(json!({"type": "info", "code": 200, "data": {"state": "\n"}})));
        assert!(!a.valid_info);
    }

    // ---- 実機のフィラメント切れ(POC-009 付録 B) ----

    fn print_pause(code: i64, msg: &str) -> Value {
        json!({"type": "print", "action": "pause", "state": "paused", "code": code, "msg": msg,
               "data": {"progress": 38}})
    }

    /// 10107 のあとの 10401(`用户发起`)は、エラーとして開かず、開いている 10107 も閉じない・開き直さない。
    /// 再開の `print` `resume` の 200 で 10107 が閉じる。
    #[test]
    fn filament_runout_survives_the_user_pause_code_and_closes_on_resume() {
        let mut rig = Rig::new();
        rig.apply(info_sample());
        let a = applied(rig.apply(print_pause(10107, "Filament is runout")));
        assert_eq!(a.opened, [1]);
        assert_eq!(rig.state.errors[0].code, PRINT_FILAMENT_RUNOUT_CODE);
        let before = rig.state.errors.clone();
        // 10401: 何も動かさない(開かない・閉じない・確かめたことにもしない)
        let a = applied(rig.apply(print_pause(10401, "用户发起")));
        assert!(a.opened.is_empty() && a.closed.is_empty() && a.confirmed.is_empty());
        assert!(
            !a.code_read,
            "10401 は開閉の根拠にしない(確かめ直し・解消の根拠から外す)"
        );
        assert_eq!(rig.state.errors, before, "発生番号・コード・原文はそのまま");
        // 再開の途中の info(pause = 3)でも動かさない
        let mut v = info_sample();
        v["data"]["project"]["pause"] = json!(3);
        rig.apply(v);
        assert_eq!(rig.state.errors, before);
        // 再開: print resume の 200 で閉じる
        let a = applied(rig.apply(
            json!({"type": "print", "action": "resume", "state": "resuming", "code": 200, "msg": "done"}),
        ));
        assert_eq!(a.closed, [1]);
        assert!(rig.state.errors.is_empty());
        // 10401 だけ(手の一時停止)ではエラーが無い
        let mut rig = Rig::new();
        rig.apply(info_sample());
        let a = applied(rig.apply(print_pause(10401, "用户发起")));
        assert!(a.opened.is_empty() && a.closed.is_empty());
        assert!(rig.state.errors.is_empty());
        // 10401 は printer 以外の元では普通のコード(info の 10401 はエラー)
        let a = applied(rig.apply(json!({"type": "info", "code": 10401, "msg": "x"})));
        assert_eq!(a.opened.len(), 1);
    }

    /// `info.project.pause` = 3 は再開の途中(一時停止に準じて、`resuming` も立てる)。0・1 はこれまでどおりで、
    /// 3 以外の範囲外(2・7)は捨てる。
    #[test]
    fn pause_three_means_resuming_and_is_not_discarded() {
        let pause = |n: i64| {
            let mut rig = Rig::new();
            let mut v = info_sample();
            v["data"]["project"]["pause"] = json!(n);
            rig.apply(v);
            let j = rig.state.job.unwrap();
            (j.paused, j.resuming)
        };
        assert_eq!(pause(0), (false, false));
        assert_eq!(pause(1), (true, false));
        assert_eq!(pause(3), (true, true));
        assert_eq!(pause(2), (false, false), "意味が分からない値は捨てる");
        assert_eq!(pause(7), (false, false));
        // pause だけの project も、有効な項目として読める
        let mut rig = Rig::new();
        let a = applied(
            rig.apply(json!({"type": "info", "code": 200, "data": {"project": {"pause": 3}}})),
        );
        assert!(a.valid_info);
        assert!(rig.state.job.unwrap().resuming);
    }
}
