//! .gcode.3mf の読み込み(上限つき)と、読み込みのスレッド(Issue #105 T6、設計は docs/printer/design.md「3D」)。
//!
//! 中身は ZIP で、`3D/3dmodel.model`(`<build><item>` と、メッシュ本体か `<components>` の参照)・
//! `3D/Objects/*.model`(メッシュ)・`Metadata/plate_1.png`(サムネイル)を読む。ファイルは外から来る入力なので、
//! 次の上限で守る(どれも `Limits::PRODUCTION`)。
//!
//! - ファイル名は `job.filename` の最後の要素だけを使い、文字の規則に合うものだけを探す(`candidate_names`)。
//!   `model_dir` の直下だけを見て、`safe_file::open_regular_nofollow`(リンクをたどらない・FIFO で止まらない)で開く。
//!   報告された名前が `.gcode` でも `.gcode` そのものは開かず、`.gcode.3mf` → `.3mf` を探す
//! - ファイルの大きさ 200 MiB は最初の `fstat` の値で見て、その大きさだけを同じ FD から**1 回で**メモリに読む
//!   (`snapshot`。確保は大きさちょうど。途中で大きさが変わっていたら拒否)。以後の EOCD・中央ディレクトリの検査も
//!   zip crate への入力(`Cursor<&[u8]>`)も、そのバイト列だけを使う。ファイルはその後読まないので、同じ inode への
//!   書き込みで検査と読み取りの間がずれない
//! - ZIP の項目の数 1 万: 末尾の EOCD を自分で検証して(コメントの長さがファイルの末尾に一致・ディスク番号 0・ZIP64
//!   なし・中央ディレクトリが EOCD の直前に収まる)、中央ディレクトリの実際のレコードを数えて件数と一致させる。
//!   検証した 1 つのディレクトリだけを zip crate に読ませ、開いたあとに開始位置と件数をもう一度突き合わせ、
//!   ローカルヘッダと中央ディレクトリの整合(名前・方式・大きさ・重複)を `validate_header_consistency` で確かめる
//! - 読むのは無圧縮と deflate だけ。暗号化は読まない。展開後の大きさは**実際に読んだバイト**で数える
//!   (XML の項目 1 つ 64 MiB・合計 256 MiB、PNG 8 MiB。ZIP の見出しの `size` は信用しない)
//! - XML は DOM を作らず、quick-xml のイベントを 1 つずつ読む(`parse_model`)。DOCTYPE は拒否し、深さ・要素の数・
//!   属性の数(1 つの要素と全体)・読む属性値の長さ(組み込みの実体と数値文字参照を解決する前と後)・頂点・参照の数を
//!   読みながら制限する。`transform` は 12 個と
//!   余分の有無だけ読む。`.model` は 1 つずつ読んで、頂点と三角形だけを残す
//! - 参照を展開したあとの三角形は 30 万まで。三角形ごとに必要な頂点だけを変換する(未使用の頂点は触らない)。
//!   components の深さは 4 まで、循環は拒否。頂点の番号の範囲外・非有限の座標や行列も拒否
//! - PNG は IHDR を先に読んで、幅・高さが 2048 以下のときだけデコードし(テキスト・ICC は無視、デコーダの確保は
//!   32 MiB まで)、中央の枠の大きさに縮める
//! - 読み込みの途中でも、新しい要求・終了の印が来たら打ち切る(`cancel`)
//!
//! 戻り先(設計の表): ファイルが無い・名前が規則に合わない・開けない・ZIP が壊れている・項目の数の上限超え →
//! `OpenError`(元の案 2)。3MF の XML だけ読めない(`Loaded::mesh` が `Err`)ならサムネイル、それも無ければ元の案 2。
//! サムネイルだけ壊れている(`Loaded::thumbnail` が `Err`)なら 3D だけ。
//!
//! 返すエラーは種類だけで、ファイル名・パス・zip や quick-xml のエラー文は含めない。
use crate::safe_file::{self, SafeFileError};
use miharashi_render::Pixmap;
use quick_xml::events::{BytesStart, Event};
use quick_xml::reader::Reader;
use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, TryLockError};
use zip::read::{ArchiveOffset, Config};
use zip::result::ZipError;
use zip::{CompressionMethod, ZipArchive};

/// 読み込みの上限。本番は `PRODUCTION`、試験は小さい値で同じ道を通す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// ファイルの大きさ
    pub file_bytes: u64,
    /// ZIP の項目の数
    pub entries: usize,
    /// XML の項目 1 つの展開後の大きさ
    pub xml_entry_bytes: usize,
    /// XML の項目の展開後の大きさの合計
    pub xml_total_bytes: usize,
    /// サムネイルの PNG の大きさ
    pub png_bytes: usize,
    /// 読み込み全体で読む XML の要素の数(開始タグと空要素)
    pub xml_nodes: u32,
    /// 参照を展開したあとの三角形の数(読んでいる途中の `<triangle>` の数にも使う)
    pub triangles: usize,
    /// components の深さ
    pub component_depth: usize,
    /// サムネイルの幅・高さ
    pub png_dim: u32,
    /// 参照をたどる回数(展開が爆発しないよう、三角形とは別に数える)
    pub walk_steps: usize,
    /// XML の入れ子の深さ
    pub xml_depth: usize,
    /// 1 つの要素の属性の数
    pub xml_attrs_per_element: usize,
    /// 読み込み全体で数える属性の数
    pub xml_attrs: u64,
    /// 読む属性値(座標・番号・`transform`・`p:path`)の長さ
    pub xml_attr_bytes: usize,
    /// 読み込み全体で読む頂点の数(読み込み済みの `.model` のキャッシュの大きさを決める)
    pub vertices: usize,
    /// 読み込み全体で持つ物体・参照(`<object>`・`<component>`・`<item>`)の数
    pub xml_refs: usize,
    /// PNG のデコーダが確保してよいバイト数
    pub png_decode_bytes: usize,
}

impl Limits {
    pub const PRODUCTION: Limits = Limits {
        file_bytes: 200 * 1024 * 1024,
        entries: 10_000,
        xml_entry_bytes: 64 * 1024 * 1024,
        xml_total_bytes: 256 * 1024 * 1024,
        png_bytes: 8 * 1024 * 1024,
        xml_nodes: 2_000_000,
        triangles: 300_000,
        component_depth: 4,
        png_dim: 2048,
        walk_steps: 100_000,
        xml_depth: 32,
        xml_attrs_per_element: 64,
        xml_attrs: 8_000_000,
        xml_attr_bytes: 4096,
        vertices: 1_000_000,
        xml_refs: 20_000,
        png_decode_bytes: 32 * 1024 * 1024,
    };
}

/// サムネイルを縮める先(中央の枠の最大。映像の最大と同じ)。
pub const THUMB_FIT: (u32, u32) = (1280, 720);

const ROOT_MODEL: &str = "3D/3dmodel.model";
const OBJECTS_DIR: &str = "3D/Objects/";
const THUMB_NAMES: [&str; 2] = ["Metadata/plate_1.png", "Metadata/thumbnail.png"];

/// ファイルとして読めなかった理由(元の案 2 に戻る)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenError {
    /// ファイル名が規則に合わない
    BadName,
    /// ファイルが無い
    Missing,
    /// 開けない(リンク・FIFO・権限・通常のファイルではない)
    Unopenable,
    /// ファイルが大きすぎる
    TooLarge,
    /// ZIP として壊れている
    BrokenZip,
    /// ZIP の項目が多すぎる(ZIP64 を含む)
    TooManyEntries,
    /// 読んでいる途中で、新しい要求か終了の印が来た(結果は捨てられる)
    Cancelled,
}

/// 3D の形が読めなかった理由(サムネイルか元の案 2 に戻る)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MeshError {
    /// `3D/3dmodel.model` が無い
    NoModel,
    /// XML の項目が大きすぎる(1 つ、または合計)
    TooLarge,
    /// 項目を読めない(圧縮の方式・暗号化・壊れた圧縮)
    Unreadable,
    /// XML が読めない(DTD・ノードの数・形式)
    Xml,
    /// `<build>` に `<item>` が無い
    NoBuild,
    /// 座標・行列・番号の値が不正(非有限・頂点の番号の範囲外・数でない)
    BadValue,
    /// 参照先の物体・ファイルが無い、パスが規則に合わない
    BadReference,
    /// components が循環している
    Cycle,
    /// components が深すぎる
    TooDeep,
    /// 三角形(または参照をたどる回数)が上限を超えた
    TooMany,
    /// 描ける三角形が 1 つも無い
    Empty,
    /// 読んでいる途中で、新しい要求か終了の印が来た
    Cancelled,
}

/// サムネイルが読めなかった理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThumbError {
    Missing,
    TooLarge,
    BadPng,
    /// 幅か高さが上限を超えた
    Dimensions,
}

/// 3D の形。頂点は三角形ごとに 3 つ、1 頂点が (位置 3 + 面の法線 3) の f32。
#[derive(Clone, PartialEq)]
pub struct Mesh {
    pub vertices: Vec<f32>,
    pub bbox: Bbox,
    pub triangles: usize,
}

impl std::fmt::Debug for Mesh {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mesh")
            .field("triangles", &self.triangles)
            .field("bbox", &self.bbox)
            .finish_non_exhaustive()
    }
}

/// 位置の最小・最大(ZIP の中の座標のまま。単位は 3MF の `unit`)。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bbox {
    pub min: [f32; 3],
    pub max: [f32; 3],
}

impl Bbox {
    pub const EMPTY: Bbox = Bbox {
        min: [0.0; 3],
        max: [0.0; 3],
    };

    pub fn center(&self) -> [f32; 3] {
        std::array::from_fn(|i| (self.min[i] + self.max[i]) * 0.5)
    }

    /// 対角線の半分(回しても収まる球の半径)。
    pub fn radius(&self) -> f32 {
        let d: f32 = (0..3)
            .map(|i| {
                let e = (self.max[i] - self.min[i]) * 0.5;
                e * e
            })
            .sum();
        d.sqrt()
    }
}

/// ファイルの中身の読み取り結果。3D とサムネイルは別々に成否を持つ。
#[derive(Debug)]
pub struct Loaded {
    pub mesh: Result<Mesh, MeshError>,
    pub thumbnail: Result<Pixmap, ThumbError>,
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// 画面と GL の場面が使う結果。`id` は読み込みごとに変わる(GL は `id` が変わったら転送し直す)。
/// どちらも読めないときは作らない(元の案 2)。
pub struct ModelData {
    pub id: u64,
    /// 位置 3 + 面の法線 3 を 3 頂点ずつ。3D が読めなかったときは空
    pub vertices: Vec<f32>,
    pub bbox: Bbox,
    pub thumbnail: Option<Arc<Pixmap>>,
}

impl std::fmt::Debug for ModelData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelData")
            .field("id", &self.id)
            .field("vertices", &self.vertices.len())
            .field("thumbnail", &self.thumbnail.is_some())
            .finish()
    }
}

impl ModelData {
    pub fn has_3d(&self) -> bool {
        !self.vertices.is_empty()
    }

    /// 試験・見本用: 読めたものから作る。
    pub fn new(mesh: Option<Mesh>, thumbnail: Option<Pixmap>) -> Option<Self> {
        if mesh.is_none() && thumbnail.is_none() {
            return None;
        }
        let (vertices, bbox) = match mesh {
            Some(m) => (m.vertices, m.bbox),
            None => (Vec::new(), Bbox::EMPTY),
        };
        Some(Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            vertices,
            bbox,
            thumbnail: thumbnail.map(Arc::new),
        })
    }
}

impl Loaded {
    /// 設計の戻り先の表: 3D もサムネイルも読めなければ `None`(元の案 2)。
    pub fn into_data(self) -> Option<ModelData> {
        ModelData::new(self.mesh.ok(), self.thumbnail.ok())
    }
}

// ---- 名前 ----

fn is_japanese(c: char) -> bool {
    matches!(c,
        '\u{3040}'..='\u{309F}'   // ひらがな
        | '\u{30A0}'..='\u{30FF}' // カタカナ
        | '\u{4E00}'..='\u{9FFF}' // CJK 統合漢字
        | '\u{FF01}'..='\u{FF5E}' // 全角の英数と記号
    )
}

fn is_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(c, ' ' | '.' | '_' | '(' | ')' | '+' | '-')
        || is_japanese(c)
}

/// ローカルのファイルの照合だけに使う名前。伏せる前の `filename` から、`valid_name` を通った最後の要素を取り出す
/// (表示・ログ用に `***` で伏せた値からは、実機の長い名前の照合ができない)。表示・ログ・stats・パネルには
/// 出さない: `Debug` は中身を出さず、`Display`・`Serialize` は持たない。取り出すのは `ModelLink::request` だけ。
#[derive(Clone, PartialEq, Eq)]
pub struct ModelName(String);

impl ModelName {
    /// 受信した `filename`(伏せる前)から。規則に合わなければ `None`。
    pub fn new(raw: &str) -> Option<Self> {
        valid_name(raw).map(|n| Self(n.to_string()))
    }

    fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for ModelName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ModelName(..)")
    }
}

/// 最後の `/` より後ろだけを見て、規則に合う名前だけを返す(空・NUL・先頭が `.`・`..` を含む・255 バイト超・
/// 許す文字以外を含むものは `None`)。
pub fn valid_name(filename: &str) -> Option<&str> {
    let name = filename.rsplit('/').next().unwrap_or("");
    let ok = !name.is_empty()
        && name.len() <= 255
        && !name.starts_with('.')
        && !name.contains("..")
        && name.chars().all(is_name_char);
    ok.then_some(name)
}

/// 探す名前の順。報告された名前が 3MF(`.gcode.3mf` / `.3mf`)なら同じ名前を先に、もう 1 つの 3MF の名前を後に。
/// `.gcode`(や拡張子なし)は、`.gcode` そのものを開かず、`.gcode.3mf` → `.3mf` の順。
/// (`.gcode` が `.gcode.3mf` と並んで置かれていても、テキストの `.gcode` で ZIP の結果を返さない)
pub fn candidate_names(filename: &str) -> Vec<String> {
    let Some(name) = valid_name(filename) else {
        return Vec::new();
    };
    let lower = name.to_ascii_lowercase();
    let stem_len = [".gcode.3mf", ".3mf", ".gcode"]
        .iter()
        .find(|ext| lower.ends_with(**ext))
        .map_or(name.len(), |ext| name.len() - ext.len());
    let stem = name.get(..stem_len).unwrap_or(name);
    let is_3mf = lower.ends_with(".3mf");
    let mut out = Vec::with_capacity(2);
    if is_3mf {
        out.push(name.to_string());
    }
    for ext in [".gcode.3mf", ".3mf"] {
        let n = format!("{stem}{ext}");
        if !out.contains(&n) && n.len() <= 255 {
            out.push(n);
        }
    }
    out
}

// ---- ファイルを開く ----

/// 読み込みを途中でやめる印を見る関数(新しい要求・終了で真)。
pub type Cancel<'a> = &'a dyn Fn() -> bool;

/// 打ち切りの印を見る間隔(XML の要素・三角形の数)。ロックを取る関数でも、毎回は見ない。
const CANCEL_EVERY: u32 = 4096;

/// `model_dir` の直下から `filename` の .gcode.3mf を探して読む(試験用。本番は打ち切りの印つきの `load_file_with`)。
#[cfg(test)]
pub fn load_file(dir: &str, filename: &str, limits: &Limits) -> Result<Loaded, OpenError> {
    load_file_with(dir, filename, limits, &|| false)
}

/// `load_file` に打ち切りの印を渡す版。
pub fn load_file_with(
    dir: &str,
    filename: &str,
    limits: &Limits,
    cancel: Cancel<'_>,
) -> Result<Loaded, OpenError> {
    let names = candidate_names(filename);
    if names.is_empty() || dir.is_empty() {
        return Err(OpenError::BadName);
    }
    for name in names {
        if cancel() {
            return Err(OpenError::Cancelled);
        }
        let path = Path::new(dir).join(&name);
        let Some(path) = path.to_str() else {
            return Err(OpenError::BadName);
        };
        match safe_file::open_regular_nofollow(path) {
            Ok((file, meta)) => {
                return load_archive_with(file, meta.len(), limits, cancel);
            }
            Err(SafeFileError::Missing) => continue,
            Err(_) => return Err(OpenError::Unopenable),
        }
    }
    Err(OpenError::Missing)
}

/// 読み込みのスレッドが 1 回の要求で出す結果。
pub enum LoadOutcome {
    /// 読めた(3D かサムネイル)
    Model(ModelData),
    /// ファイルはあったが読めなかった(壊れている・大きすぎる・開けない・3D もサムネイルも無い・途中でやめた)。
    /// 同じファイルを読み直さない
    Unreadable,
    /// 名前に当たる通常のファイルが無い。あとから置かれるかもしれないので、画面は同じジョブの間、読み直す
    Missing,
}

/// 読み込みのスレッドが呼ぶ本体。
pub fn load_model(dir: &str, filename: &str, limits: &Limits, cancel: Cancel<'_>) -> LoadOutcome {
    match load_file_with(dir, filename, limits, cancel) {
        Ok(loaded) => loaded
            .into_data()
            .map_or(LoadOutcome::Unreadable, LoadOutcome::Model),
        Err(OpenError::Missing) => LoadOutcome::Missing,
        Err(_) => LoadOutcome::Unreadable,
    }
}

/// ZIP の本体。`size` は読み手の大きさ(最初の `fstat` の値)。ファイルはここで 1 回だけ読み(`snapshot`)、
/// 以後の検査も zip crate への入力も、そのメモリ上のバイト列だけを使う。
pub fn load_archive<R: Read + Seek>(
    reader: R,
    size: u64,
    limits: &Limits,
) -> Result<Loaded, OpenError> {
    load_archive_with(reader, size, limits, &|| false)
}

/// `load_archive` に打ち切りの印を渡す版。`cancel` が真になれば途中でやめる。
pub fn load_archive_with<R: Read + Seek>(
    reader: R,
    size: u64,
    limits: &Limits,
    cancel: Cancel<'_>,
) -> Result<Loaded, OpenError> {
    let bytes = snapshot(reader, size, limits)?;
    // 読み終えたら、ファイルは二度と読まない(同じ inode への書き込みは、ここから先に見えない)
    load_bytes(&bytes, limits, cancel)
}

/// 同じ FD から、最初の `fstat` の大きさ `size` だけを 1 回でメモリに読む。上限を超えるなら読まずに `TooLarge`。
/// 確保は `size` ちょうど(伸ばしながら読まない。ピークは `size` の 1 本分)。途中で大きさが変わっていたら
/// (短い・もう 1 バイト読める)`BrokenZip`。
fn snapshot<R: Read + Seek>(
    mut reader: R,
    size: u64,
    limits: &Limits,
) -> Result<Vec<u8>, OpenError> {
    if size > limits.file_bytes {
        return Err(OpenError::TooLarge);
    }
    let len = usize::try_from(size).map_err(|_| OpenError::TooLarge)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(len)
        .map_err(|_| OpenError::TooLarge)?;
    reader
        .seek(SeekFrom::Start(0))
        .map_err(|_| OpenError::BrokenZip)?;
    let got = (&mut reader)
        .take(size)
        .read_to_end(&mut bytes)
        .map_err(|_| OpenError::BrokenZip)?;
    if got != len {
        return Err(OpenError::BrokenZip);
    }
    // もう 1 バイト読めるなら、読んでいる間に大きくなった
    let mut probe = [0u8; 1];
    match reader.read(&mut probe) {
        Ok(0) => Ok(bytes),
        _ => Err(OpenError::BrokenZip),
    }
}

/// メモリ上の ZIP を読む。EOCD・中央ディレクトリの検査も、zip crate の入力も、この `bytes` だけ。
fn load_bytes(bytes: &[u8], limits: &Limits, cancel: Cancel<'_>) -> Result<Loaded, OpenError> {
    let dir = scan_directory(bytes, limits)?;
    // 検証した EOCD の直前に収まるディレクトリだけを読ませる(`Known(0)`: 先頭からの位置のまま、ほかの候補を探さない)
    let config = Config {
        archive_offset: ArchiveOffset::Known(0),
    };
    let mut archive =
        ZipArchive::with_config(config, Cursor::new(bytes)).map_err(|_| OpenError::BrokenZip)?;
    // ライブラリが採用したディレクトリが、検証したものと同じか
    if archive.central_directory_start() != dir.cd_offset || archive.len() != dir.count {
        return Err(OpenError::BrokenZip);
    }
    // ローカルヘッダと中央ディレクトリの食い違い(名前・方式・大きさ)・重複した名前・未登録のヘッダは読まない
    archive
        .validate_header_consistency()
        .map_err(|_| OpenError::BrokenZip)?;
    if cancel() {
        return Err(OpenError::Cancelled);
    }
    let thumbnail = read_thumbnail(&mut archive, limits);
    if cancel() {
        return Err(OpenError::Cancelled);
    }
    let mesh = read_mesh(&mut archive, limits, cancel);
    if matches!(mesh, Err(MeshError::Cancelled)) || cancel() {
        return Err(OpenError::Cancelled);
    }
    Ok(Loaded { mesh, thumbnail })
}

/// 検証した ZIP のディレクトリ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Directory {
    /// 実際に数えた中央ディレクトリのレコードの数(EOCD の件数と同じ)
    count: usize,
    /// 中央ディレクトリの開始位置
    cd_offset: u64,
}

/// ファイルの末尾の EOCD を検証して、中央ディレクトリを自分で数える。zip crate に渡す前に、項目の数の上限と、
/// 「検査した件数・範囲」と「実際に読む件数・範囲」が同じであることを確かめる。
///
/// - 末尾の EOCD の候補は、最後の署名の 1 つだけ。コメントの長さがファイルの末尾にちょうど届かなければ壊れている
///   (署名がコメントの中にあるなど。zip crate は採用できない候補のとき前の候補を探すので、曖昧なものは渡さない)
/// - ZIP64(件数・大きさ・位置の 0xFFFF / 0xFFFFFFFF の印か、locator)は件数が数えられないので上限超えとして扱う
/// - ディスク番号は 0、このディスクの件数と全体の件数は同じ
/// - 中央ディレクトリは `cd_offset + cd_size == EOCD の位置` に収まり、その中に `PK\x01\x02` のレコードが
///   件数ぶん並んで、最後がちょうどディレクトリの終わりに届く
fn scan_directory(bytes: &[u8], limits: &Limits) -> Result<Directory, OpenError> {
    const EOCD: [u8; 4] = [0x50, 0x4B, 0x05, 0x06];
    const ZIP64_LOCATOR: [u8; 4] = [0x50, 0x4B, 0x06, 0x07];
    const CENTRAL: [u8; 4] = [0x50, 0x4B, 0x01, 0x02];
    // EOCD は 22 バイト + 末尾のコメント(最大 65535 バイト)。locator(20 バイト)も含める
    let tail_start = bytes.len().saturating_sub(22 + 65_535 + 20);
    let tail = bytes.get(tail_start..).ok_or(OpenError::BrokenZip)?;
    let pos = tail
        .windows(4)
        .rposition(|w| w == EOCD)
        .filter(|p| p + 22 <= tail.len())
        .ok_or(OpenError::BrokenZip)?;
    let u16_at = |o: usize| {
        tail.get(pos + o..pos + o + 2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
    };
    let u32_at = |o: usize| {
        tail.get(pos + o..pos + o + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let (Some(disk), Some(cd_disk), Some(on_disk), Some(total)) =
        (u16_at(4), u16_at(6), u16_at(8), u16_at(10))
    else {
        return Err(OpenError::BrokenZip);
    };
    let (Some(cd_size), Some(cd_offset), Some(comment)) = (u32_at(12), u32_at(16), u16_at(20))
    else {
        return Err(OpenError::BrokenZip);
    };
    // コメントがファイルの末尾にちょうど届く(後ろに余分なものがない)
    if pos + 22 + usize::from(comment) != tail.len() {
        return Err(OpenError::BrokenZip);
    }
    if pos >= 20 && tail.get(pos - 20..pos - 16) == Some(&ZIP64_LOCATOR[..]) {
        return Err(OpenError::TooManyEntries);
    }
    if on_disk == u16::MAX || total == u16::MAX || cd_size == u32::MAX || cd_offset == u32::MAX {
        return Err(OpenError::TooManyEntries);
    }
    if usize::from(total) > limits.entries {
        return Err(OpenError::TooManyEntries);
    }
    if disk != 0 || cd_disk != 0 || on_disk != total {
        return Err(OpenError::BrokenZip);
    }
    let eocd_pos = tail_start + pos;
    let (cd_offset, cd_size) = (cd_offset as usize, cd_size as usize);
    let cd_end = cd_offset.checked_add(cd_size).ok_or(OpenError::BrokenZip)?;
    if cd_end != eocd_pos {
        return Err(OpenError::BrokenZip);
    }
    // 中央ディレクトリの実際のレコードを数える(各レコードの先頭を見て、名前・拡張・コメントの長さの分だけ進む)
    let mut at = cd_offset;
    for _ in 0..total {
        if at + 46 > cd_end {
            return Err(OpenError::BrokenZip);
        }
        let head = bytes.get(at..at + 46).ok_or(OpenError::BrokenZip)?;
        if head[..4] != CENTRAL {
            return Err(OpenError::BrokenZip);
        }
        let var = usize::from(u16::from_le_bytes([head[28], head[29]]))
            + usize::from(u16::from_le_bytes([head[30], head[31]]))
            + usize::from(u16::from_le_bytes([head[32], head[33]]));
        at += 46 + var;
        if at > cd_end {
            return Err(OpenError::BrokenZip);
        }
    }
    if at != cd_end {
        return Err(OpenError::BrokenZip);
    }
    Ok(Directory {
        count: usize::from(total),
        cd_offset: cd_offset as u64,
    })
}

// ---- ZIP の項目 ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryError {
    Missing,
    TooLarge,
    Unreadable,
}

/// 項目を `max` バイトまで読む。展開後の大きさは実際に読んだバイトで数える(`size()` は先の足切りだけ)。
fn read_entry<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    name: &str,
    max: usize,
) -> Result<Vec<u8>, EntryError> {
    let file = match archive.by_name(name) {
        Ok(f) => f,
        Err(ZipError::FileNotFound) => return Err(EntryError::Missing),
        Err(_) => return Err(EntryError::Unreadable),
    };
    if file.encrypted()
        || !file.is_file()
        || !matches!(
            file.compression(),
            CompressionMethod::Stored | CompressionMethod::Deflated
        )
    {
        return Err(EntryError::Unreadable);
    }
    if file.size() > max as u64 {
        return Err(EntryError::TooLarge);
    }
    safe_file::read_bounded(file, max).map_err(|e| match e {
        SafeFileError::TooLarge => EntryError::TooLarge,
        _ => EntryError::Unreadable,
    })
}

// ---- サムネイル ----

fn read_thumbnail<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    limits: &Limits,
) -> Result<Pixmap, ThumbError> {
    for name in THUMB_NAMES {
        match read_entry(archive, name, limits.png_bytes) {
            Ok(bytes) => return decode_thumbnail(&bytes, limits),
            Err(EntryError::Missing) => continue,
            Err(EntryError::TooLarge) => return Err(ThumbError::TooLarge),
            Err(EntryError::Unreadable) => return Err(ThumbError::BadPng),
        }
    }
    Err(ThumbError::Missing)
}

/// PNG の IHDR(署名のすぐ後ろ)の幅・高さ。デコードの前に寸法を確かめる。
pub fn png_dimensions(png: &[u8]) -> Option<(u32, u32)> {
    const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if png.len() < 24 || png.get(..8)? != SIGNATURE {
        return None;
    }
    if png.get(8..12)? != [0, 0, 0, 13] || png.get(12..16)? != b"IHDR" {
        return None;
    }
    let be = |b: &[u8]| Some(u32::from_be_bytes(b.try_into().ok()?));
    Some((be(png.get(16..20)?)?, be(png.get(20..24)?)?))
}

fn decode_thumbnail(png: &[u8], limits: &Limits) -> Result<Pixmap, ThumbError> {
    let (w, h) = png_dimensions(png).ok_or(ThumbError::BadPng)?;
    if w == 0 || h == 0 {
        return Err(ThumbError::BadPng);
    }
    if w > limits.png_dim || h > limits.png_dim {
        return Err(ThumbError::Dimensions);
    }
    let pixmap =
        decode_png_bounded(png, limits.png_decode_bytes).map_err(|_| ThumbError::BadPng)?;
    Ok(fit_within(pixmap, THUMB_FIT))
}

/// PNG のデコード。デコーダが確保してよいバイト数(`budget`)を明示し、テキスト(tEXt・zTXt・iTXt)と ICC の
/// チャンクは読まずに捨てる。8 ビットの RGBA(アルファは掛け済み)にして返す(パレット・グレー・16 ビットは展開する)。
fn decode_png_bounded(data: &[u8], budget: usize) -> Result<Pixmap, png::DecodingError> {
    let custom = |msg: &str| png::DecodingError::from(std::io::Error::other(msg.to_string()));
    let mut decoder = png::Decoder::new_with_limits(
        BufReader::new(std::io::Cursor::new(data)),
        png::Limits { bytes: budget },
    );
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info()?;
    let size = reader
        .output_buffer_size()
        .ok_or(png::DecodingError::LimitsExceeded)?;
    if size > budget {
        return Err(png::DecodingError::LimitsExceeded);
    }
    let mut raw = vec![0u8; size];
    let info = reader.next_frame(&mut raw)?;
    if info.bit_depth != png::BitDepth::Eight {
        return Err(custom("8 ビットではない"));
    }
    let mut pixmap = Pixmap::new(info.width, info.height).ok_or_else(|| custom("画像の大きさ"))?;
    let src = raw
        .get(..info.buffer_size())
        .ok_or_else(|| custom("画素の数"))?;
    let bytes_per_pixel = match info.color_type {
        png::ColorType::Rgba => 4,
        png::ColorType::Rgb => 3,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Grayscale => 1,
        png::ColorType::Indexed => return Err(custom("パレットが展開されていない")),
    };
    let premultiply = |c: u8, a: u8| -> u8 {
        let prod = u32::from(c) * u32::from(a) + 128;
        ((prod + (prod >> 8)) >> 8) as u8
    };
    let mut written = 0usize;
    for (dst, px) in pixmap
        .data_mut()
        .chunks_mut(4)
        .zip(src.chunks(bytes_per_pixel))
    {
        let [r, g, b, a] = match (info.color_type, px) {
            (png::ColorType::Rgba, [r, g, b, a]) => [*r, *g, *b, *a],
            (png::ColorType::Rgb, [r, g, b]) => [*r, *g, *b, 255],
            (png::ColorType::GrayscaleAlpha, [y, a]) => [*y, *y, *y, *a],
            (png::ColorType::Grayscale, [y]) => [*y, *y, *y, 255],
            _ => return Err(custom("画素の長さ")),
        };
        if let [d0, d1, d2, d3] = dst {
            (*d0, *d1, *d2, *d3) = (premultiply(r, a), premultiply(g, a), premultiply(b, a), a);
        }
        written += 1;
    }
    if written != (info.width as usize) * (info.height as usize) {
        return Err(custom("画素の数が合わない"));
    }
    Ok(pixmap)
}

/// `(max_w, max_h)` に収まるよう、縦横比を保って縮める(拡大はしない)。画素ごとに元の範囲を平均する。
pub fn fit_within(src: Pixmap, (max_w, max_h): (u32, u32)) -> Pixmap {
    let (sw, sh) = (src.width(), src.height());
    if sw == 0 || sh == 0 || (sw <= max_w && sh <= max_h) {
        return src;
    }
    let scale = (max_w as f64 / sw as f64).min(max_h as f64 / sh as f64);
    let dw = ((sw as f64 * scale).floor() as u32).max(1);
    let dh = ((sh as f64 * scale).floor() as u32).max(1);
    let Some(mut dst) = Pixmap::new(dw, dh) else {
        return src;
    };
    let data = src.data();
    let out = dst.data_mut();
    for y in 0..dh {
        let y0 = (u64::from(y) * u64::from(sh) / u64::from(dh)) as u32;
        let y1 = ((u64::from(y + 1) * u64::from(sh) / u64::from(dh)) as u32).clamp(y0 + 1, sh);
        for x in 0..dw {
            let x0 = (u64::from(x) * u64::from(sw) / u64::from(dw)) as u32;
            let x1 = ((u64::from(x + 1) * u64::from(sw) / u64::from(dw)) as u32).clamp(x0 + 1, sw);
            let mut sum = [0u32; 4];
            for yy in y0..y1 {
                for xx in x0..x1 {
                    let i = (yy as usize * sw as usize + xx as usize) * 4;
                    if let Some(px) = data.get(i..i + 4) {
                        for (s, v) in sum.iter_mut().zip(px) {
                            *s += u32::from(*v);
                        }
                    }
                }
            }
            let n = (y1 - y0) * (x1 - x0);
            let o = (y as usize * dw as usize + x as usize) * 4;
            if let Some(px) = out.get_mut(o..o + 4) {
                for (p, s) in px.iter_mut().zip(sum) {
                    *p = ((s + n / 2) / n) as u8;
                }
            }
        }
    }
    dst
}

// ---- 3D(3MF の XML) ----

/// 行ベクトルの積(`p' = p * M + t`)で使う 3×4 のアフィン変換。3MF の `transform` は
/// `m00 m01 m02 m10 m11 m12 m20 m21 m22 m30 m31 m32`(最後の 3 つが平行移動)。
#[derive(Debug, Clone, Copy, PartialEq)]
struct Affine {
    m: [[f64; 3]; 3],
    t: [f64; 3],
}

impl Affine {
    const IDENTITY: Affine = Affine {
        m: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
        t: [0.0; 3],
    };

    /// 12 個の有限の数だけ。数える入れ物は 12 個で固定し、13 個目があるかだけ見る(属性値の全部を集めない)。
    fn parse(s: &str) -> Result<Self, MeshError> {
        let mut v = [0.0f64; 12];
        let mut tokens = s.split_whitespace();
        for slot in &mut v {
            *slot = tokens
                .next()
                .and_then(|n| n.parse::<f64>().ok())
                .filter(|x| x.is_finite())
                .ok_or(MeshError::BadValue)?;
        }
        if tokens.next().is_some() {
            return Err(MeshError::BadValue);
        }
        let [a, b, c, d, e, f, g, h, i, x, y, z] = v;
        Ok(Affine {
            m: [[a, b, c], [d, e, f], [g, h, i]],
            t: [x, y, z],
        })
    }

    fn apply(&self, p: [f64; 3]) -> [f64; 3] {
        std::array::from_fn(|j| {
            p[0] * self.m[0][j] + p[1] * self.m[1][j] + p[2] * self.m[2][j] + self.t[j]
        })
    }

    /// `self`(内側)を先に、`outer` を後に掛ける。
    fn then(&self, outer: &Affine) -> Affine {
        let mut m = [[0.0; 3]; 3];
        for (i, row) in m.iter_mut().enumerate() {
            for (j, v) in row.iter_mut().enumerate() {
                *v = (0..3).map(|k| self.m[i][k] * outer.m[k][j]).sum();
            }
        }
        let t = std::array::from_fn(|j| {
            self.t[0] * outer.m[0][j]
                + self.t[1] * outer.m[1][j]
                + self.t[2] * outer.m[2][j]
                + outer.t[j]
        });
        Affine { m, t }
    }

    fn det(&self) -> f64 {
        let m = &self.m;
        m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
            - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
            + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
    }
}

struct RawMesh {
    pos: Vec<[f32; 3]>,
    tris: Vec<[u32; 3]>,
}

struct Component {
    id: u32,
    path: Option<String>,
    tf: Affine,
}

enum Object {
    Mesh(RawMesh),
    Components(Vec<Component>),
}

struct Item {
    id: u32,
    path: Option<String>,
    tf: Affine,
}

#[derive(Default)]
struct ParsedModel {
    objects: HashMap<u32, Object>,
    items: Vec<Item>,
}

/// 読み込み全体(すべての `.model`)で数える予算。読み込み済みのキャッシュ(`Builder::models`)の大きさと、
/// XML を読む時間・確保を、ファイルの大きさとは別に抑える。
#[derive(Default)]
struct Budget {
    /// 読んだイベントの全部(要素・文字列・注釈など。打ち切りの確認の間隔を数える)
    events: u64,
    /// 読んだ要素(開始タグと空要素)
    elements: u64,
    /// 読んだ属性
    attrs: u64,
    /// 読んだ頂点
    vertices: usize,
    /// 読んだ `<triangle>`
    triangles: usize,
    /// 持った物体・参照(`<object>`・`<component>`・`<item>`)
    refs: usize,
}

/// 要素の文脈。親からの組み合わせで決める(名前だけで深さを問わず拾わない)。知らない要素は `Other` で、中身は読まない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ctx {
    Model,
    Resources,
    Object,
    Mesh,
    Vertices,
    Triangles,
    Components,
    Build,
    Other,
}

/// 要素の名前(接頭辞を除いた部分)の長さの上限。閉じタグとの照合のために、深さの上限 × この長さだけ持つ。
const MAX_NAME: usize = 64;

/// 開いている要素。`name` は閉じタグとの照合に使う。
struct Frame {
    ctx: Ctx,
    name: [u8; MAX_NAME],
    len: usize,
}

impl Frame {
    fn new(ctx: Ctx, name: &[u8]) -> Result<Self, MeshError> {
        let mut buf = [0u8; MAX_NAME];
        buf.get_mut(..name.len())
            .ok_or(MeshError::Xml)?
            .copy_from_slice(name);
        Ok(Self {
            ctx,
            name: buf,
            len: name.len(),
        })
    }

    fn is(&self, name: &[u8]) -> bool {
        self.name.get(..self.len) == Some(name)
    }
}

/// 読んでいる途中の `<object>`。メッシュと components は最初の 1 つだけを読む(メッシュがあればそちらを使う)。
struct ObjectAcc {
    id: u32,
    mesh_seen: bool,
    mesh: RawMesh,
    comps_seen: bool,
    comps: Vec<Component>,
}

struct ModelParser<'l> {
    limits: &'l Limits,
    budget: &'l mut Budget,
    cancel: Cancel<'l>,
    stack: Vec<Frame>,
    root_seen: bool,
    obj: Option<ObjectAcc>,
    out: ParsedModel,
}

/// 属性値を、読みたい名前(最後の要素名・`p:` などの接頭辞は除いた名前)ごとに集める。数える・重複を見るのは
/// この中だけ(quick-xml の重複の検査は属性の数の二乗の時間なので切って、数は上限で止める)。
/// 読む属性の値は、生の長さを見てから、組み込みの実体(`&amp;` など)と数値文字参照だけを解決し(ほかの実体は
/// 拒否)、解決したあとの長さにも上限を掛ける。
fn pick_attrs<'e, const N: usize>(
    e: &'e BytesStart<'_>,
    names: [&str; N],
    limits: &Limits,
    budget: &mut Budget,
) -> Result<[Option<Cow<'e, str>>; N], MeshError> {
    let mut found: [Option<Cow<'e, str>>; N] = std::array::from_fn(|_| None);
    let mut count = 0usize;
    let mut attrs = e.attributes();
    attrs.with_checks(false);
    for a in attrs {
        let a = a.map_err(|_| MeshError::Xml)?;
        count += 1;
        budget.attrs += 1;
        if count > limits.xml_attrs_per_element || budget.attrs > limits.xml_attrs {
            return Err(MeshError::Xml);
        }
        let key = a.key.local_name();
        let Some(i) = names.iter().position(|n| *n == key.as_ref()) else {
            continue;
        };
        let Cow::Borrowed(raw) = a.value else {
            return Err(MeshError::Xml);
        };
        if raw.len() > limits.xml_attr_bytes {
            return Err(MeshError::Xml);
        }
        let value = quick_xml::escape::unescape(raw).map_err(|_| MeshError::Xml)?;
        if value.len() > limits.xml_attr_bytes {
            return Err(MeshError::Xml);
        }
        if found[i].replace(value).is_some() {
            // 同じ名前の属性が 2 つ(どちらを採るか決められない)
            return Err(MeshError::BadValue);
        }
    }
    Ok(found)
}

fn f32_of(v: Option<&str>) -> Result<f32, MeshError> {
    v.and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|x| x.is_finite())
        .ok_or(MeshError::BadValue)
}

fn u32_of(v: Option<&str>) -> Result<u32, MeshError> {
    v.and_then(|s| s.trim().parse::<u32>().ok())
        .ok_or(MeshError::BadValue)
}

fn transform_of(v: Option<&str>) -> Result<Affine, MeshError> {
    v.map_or(Ok(Affine::IDENTITY), Affine::parse)
}

/// `p:path` は ZIP の中の名前として照合するだけ。255 バイトを超えるものは、どの名前にも合わないので持たない。
fn path_of(v: Option<&str>) -> Result<Option<String>, MeshError> {
    match v {
        Some(p) if p.len() > 255 => Err(MeshError::BadReference),
        Some(p) => Ok(Some(p.to_string())),
        None => Ok(None),
    }
}

impl ModelParser<'_> {
    fn context_of(&self, name: &[u8]) -> Result<Ctx, MeshError> {
        let Some(parent) = self.stack.last() else {
            // 最初の要素は `model` で、ルートは 1 つだけ
            return if !self.root_seen && name == b"model" {
                Ok(Ctx::Model)
            } else {
                Err(MeshError::Xml)
            };
        };
        let first_mesh = self.obj.as_ref().is_some_and(|o| !o.mesh_seen);
        let first_comps = self.obj.as_ref().is_some_and(|o| !o.comps_seen);
        Ok(match (parent.ctx, name) {
            (Ctx::Model, b"resources") => Ctx::Resources,
            (Ctx::Model, b"build") => Ctx::Build,
            (Ctx::Resources, b"object") => Ctx::Object,
            (Ctx::Object, b"mesh") if first_mesh => Ctx::Mesh,
            (Ctx::Object, b"components") if first_comps => Ctx::Components,
            (Ctx::Mesh, b"vertices") => Ctx::Vertices,
            (Ctx::Mesh, b"triangles") => Ctx::Triangles,
            _ => Ctx::Other,
        })
    }

    fn take_ref(&mut self) -> Result<(), MeshError> {
        self.budget.refs += 1;
        if self.budget.refs > self.limits.xml_refs {
            return Err(MeshError::TooMany);
        }
        Ok(())
    }

    /// 開始タグか空要素。`empty` なら、すぐ閉じる。
    fn element(&mut self, e: &BytesStart<'_>, empty: bool) -> Result<(), MeshError> {
        self.budget.elements += 1;
        if self.budget.elements > u64::from(self.limits.xml_nodes) {
            return Err(MeshError::Xml);
        }
        if self.stack.len() >= self.limits.xml_depth {
            return Err(MeshError::Xml);
        }
        let local = e.local_name();
        let name = local.as_ref().as_bytes();
        let ctx = self.context_of(name)?;
        let parent = self.stack.last().map(|f| f.ctx);
        // 属性の数は、どの要素でも数える(読まない要素の分も)
        let (limits, budget) = (self.limits, &mut *self.budget);
        match (parent, name) {
            (Some(Ctx::Vertices), b"vertex") => {
                let [x, y, z] = pick_attrs(e, ["x", "y", "z"], limits, budget)?;
                self.budget.vertices += 1;
                if self.budget.vertices > self.limits.vertices {
                    return Err(MeshError::TooMany);
                }
                let v = [
                    f32_of(x.as_deref())?,
                    f32_of(y.as_deref())?,
                    f32_of(z.as_deref())?,
                ];
                if let Some(o) = self.obj.as_mut() {
                    o.mesh.pos.push(v);
                }
            }
            (Some(Ctx::Triangles), b"triangle") => {
                let [v1, v2, v3] = pick_attrs(e, ["v1", "v2", "v3"], limits, budget)?;
                self.budget.triangles += 1;
                if self.budget.triangles > self.limits.triangles {
                    return Err(MeshError::TooMany);
                }
                let t = [
                    u32_of(v1.as_deref())?,
                    u32_of(v2.as_deref())?,
                    u32_of(v3.as_deref())?,
                ];
                if let Some(o) = self.obj.as_mut() {
                    o.mesh.tris.push(t);
                }
            }
            (Some(Ctx::Components), b"component") => {
                let [id, path, tf] =
                    pick_attrs(e, ["objectid", "path", "transform"], limits, budget)?;
                self.take_ref()?;
                let c = Component {
                    id: u32_of(id.as_deref())?,
                    path: path_of(path.as_deref())?,
                    tf: transform_of(tf.as_deref())?,
                };
                if let Some(o) = self.obj.as_mut() {
                    o.comps.push(c);
                }
            }
            (Some(Ctx::Build), b"item") => {
                let [id, path, tf] =
                    pick_attrs(e, ["objectid", "path", "transform"], limits, budget)?;
                self.take_ref()?;
                self.out.items.push(Item {
                    id: u32_of(id.as_deref())?,
                    path: path_of(path.as_deref())?,
                    tf: transform_of(tf.as_deref())?,
                });
            }
            _ if ctx == Ctx::Object => {
                let [id] = pick_attrs(e, ["id"], limits, budget)?;
                self.take_ref()?;
                self.obj = Some(ObjectAcc {
                    id: u32_of(id.as_deref())?,
                    mesh_seen: false,
                    mesh: RawMesh {
                        pos: Vec::new(),
                        tris: Vec::new(),
                    },
                    comps_seen: false,
                    comps: Vec::new(),
                });
            }
            _ => {
                pick_attrs(e, [], limits, budget)?;
                match (ctx, self.obj.as_mut()) {
                    (Ctx::Mesh, Some(o)) => o.mesh_seen = true,
                    (Ctx::Components, Some(o)) => o.comps_seen = true,
                    _ => {}
                }
            }
        }
        if ctx == Ctx::Model {
            self.root_seen = true;
        }
        self.stack.push(Frame::new(ctx, name)?);
        if empty {
            self.close()?;
        }
        Ok(())
    }

    /// 閉じる(空要素は名前の照合なし)。メッシュは頂点の番号の範囲を確かめ、物体は結果に入れる。
    fn close(&mut self) -> Result<(), MeshError> {
        let Some(frame) = self.stack.pop() else {
            return Err(MeshError::Xml);
        };
        match frame.ctx {
            Ctx::Mesh => {
                if let Some(o) = self.obj.as_ref() {
                    let n = o.mesh.pos.len();
                    if o.mesh.tris.iter().any(|t| {
                        t.iter()
                            .any(|&i| usize::try_from(i).map_or(true, |i| i >= n))
                    }) {
                        return Err(MeshError::BadValue);
                    }
                }
            }
            Ctx::Object => {
                if let Some(o) = self.obj.take() {
                    if o.mesh_seen {
                        self.out.objects.insert(o.id, Object::Mesh(o.mesh));
                    } else if o.comps_seen {
                        self.out.objects.insert(o.id, Object::Components(o.comps));
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn end(&mut self, name: &[u8]) -> Result<(), MeshError> {
        match self.stack.last() {
            Some(f) if f.is(name) => self.close(),
            _ => Err(MeshError::Xml),
        }
    }
}

/// `.model` 1 つ分の XML を、イベントを 1 つずつ読んで取り出す(DOM は作らない)。`budget` は読み込み全体の予算。
fn parse_model(
    text: &str,
    limits: &Limits,
    budget: &mut Budget,
    cancel: Cancel<'_>,
) -> Result<ParsedModel, MeshError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut reader = Reader::from_str(text);
    {
        // 閉じタグの名前の照合は自前でする(深さの上限と名前の長さの上限を自分で持つ)。quick-xml も開いた名前を
        // 持つが、深さが上限を超えた開始タグで止めるので、持つのは上限の深さ + 1 個ぶん(入力の大きさの内)
        let cfg = reader.config_mut();
        cfg.check_end_names = false;
        cfg.expand_empty_elements = false;
    }
    let mut p = ModelParser {
        limits,
        budget,
        cancel,
        stack: Vec::new(),
        root_seen: false,
        obj: None,
        out: ParsedModel::default(),
    };
    loop {
        let event = reader.read_event().map_err(|_| MeshError::Xml)?;
        // 打ち切りの確認は、要素だけでなく全部のイベント(文字列・注釈なども)の数で見る
        p.budget.events += 1;
        if p.budget.events.is_multiple_of(u64::from(CANCEL_EVERY)) && (p.cancel)() {
            return Err(MeshError::Cancelled);
        }
        match event {
            Event::Start(e) => p.element(&e, false)?,
            Event::Empty(e) => p.element(&e, true)?,
            Event::End(e) => p.end(e.local_name().as_ref().as_bytes())?,
            // DTD は読まない(外部実体・展開の爆発)
            Event::DocType(_) => return Err(MeshError::Xml),
            Event::Eof => break,
            _ => {}
        }
    }
    if !p.stack.is_empty() || !p.root_seen {
        return Err(MeshError::Xml);
    }
    Ok(p.out)
}

/// `p:path` を ZIP の中の名前にする(先頭の `/` を 1 つ外し、`3D/Objects/*.model` だけを受ける)。
fn model_path(path: Option<&str>) -> Result<String, MeshError> {
    let Some(p) = path else {
        return Ok(ROOT_MODEL.to_string());
    };
    let p = p.strip_prefix('/').unwrap_or(p);
    let ok = p == ROOT_MODEL
        || (p.starts_with(OBJECTS_DIR)
            && p.ends_with(".model")
            && !p.contains("..")
            && !p.contains('\\')
            && !p.contains('\0')
            && p.len() <= 255);
    if ok {
        Ok(p.to_string())
    } else {
        Err(MeshError::BadReference)
    }
}

/// 参照を展開して頂点を作る。
struct Builder<'a, R: Read + Seek> {
    archive: &'a mut ZipArchive<R>,
    limits: &'a Limits,
    cancel: Cancel<'a>,
    xml_left: usize,
    /// 読み込み全体の予算。`models`(読み込み済みの `.model`)に残る頂点・三角形・参照の合計がこれで決まる
    budget: Budget,
    models: HashMap<String, Rc<ParsedModel>>,
    steps: usize,
    vertices: Vec<f32>,
    triangles: usize,
    min: [f32; 3],
    max: [f32; 3],
}

impl<R: Read + Seek> Builder<'_, R> {
    fn model(&mut self, name: &str) -> Result<Rc<ParsedModel>, MeshError> {
        if let Some(m) = self.models.get(name) {
            return Ok(m.clone());
        }
        if (self.cancel)() {
            return Err(MeshError::Cancelled);
        }
        let max = self.limits.xml_entry_bytes.min(self.xml_left);
        let bytes =
            read_entry(self.archive, name, max).map_err(|e| match (e, name == ROOT_MODEL) {
                (EntryError::Missing, true) => MeshError::NoModel,
                (EntryError::Missing, false) => MeshError::BadReference,
                (EntryError::TooLarge, _) => MeshError::TooLarge,
                (EntryError::Unreadable, _) => MeshError::Unreadable,
            })?;
        self.xml_left = self.xml_left.saturating_sub(bytes.len());
        let text = std::str::from_utf8(&bytes).map_err(|_| MeshError::Xml)?;
        let parsed = Rc::new(parse_model(
            text,
            self.limits,
            &mut self.budget,
            self.cancel,
        )?);
        self.models.insert(name.to_string(), parsed.clone());
        Ok(parsed)
    }

    fn walk(
        &mut self,
        file: &str,
        id: u32,
        tf: Affine,
        depth: usize,
        stack: &mut Vec<(String, u32)>,
    ) -> Result<(), MeshError> {
        self.steps += 1;
        if self.steps > self.limits.walk_steps {
            return Err(MeshError::TooMany);
        }
        if self.steps.is_multiple_of(256) && (self.cancel)() {
            return Err(MeshError::Cancelled);
        }
        if depth > self.limits.component_depth {
            return Err(MeshError::TooDeep);
        }
        if stack.iter().any(|(f, i)| f == file && *i == id) {
            return Err(MeshError::Cycle);
        }
        let model = self.model(file)?;
        let object = model.objects.get(&id).ok_or(MeshError::BadReference)?;
        match object {
            Object::Mesh(mesh) => self.emit(mesh, &tf),
            Object::Components(list) => {
                stack.push((file.to_string(), id));
                for c in list {
                    let next = match &c.path {
                        Some(p) => model_path(Some(p))?,
                        None => file.to_string(),
                    };
                    self.walk(&next, c.id, c.tf.then(&tf), depth + 1, stack)?;
                }
                stack.pop();
                Ok(())
            }
        }
    }

    /// メッシュ 1 つを `tf` で置いて、三角形ごとの頂点(位置 + 面の法線)を足す。変換するのは三角形が参照する
    /// 頂点だけ(未使用の頂点を、参照のたびに全部変換しない)。仕事の量は三角形の上限で決まる。
    fn emit(&mut self, mesh: &RawMesh, tf: &Affine) -> Result<(), MeshError> {
        let total = self
            .triangles
            .checked_add(mesh.tris.len())
            .ok_or(MeshError::TooMany)?;
        if total > self.limits.triangles {
            return Err(MeshError::TooMany);
        }
        let mirrored = tf.det() < 0.0;
        for (i, t) in mesh.tris.iter().enumerate() {
            if i.is_multiple_of(CANCEL_EVERY as usize) && (self.cancel)() {
                return Err(MeshError::Cancelled);
            }
            let at = |k: usize| -> Result<[f64; 3], MeshError> {
                let p = mesh.pos.get(t[k] as usize).ok_or(MeshError::BadValue)?;
                let v = tf.apply([f64::from(p[0]), f64::from(p[1]), f64::from(p[2])]);
                if v.iter().any(|c| !c.is_finite() || c.abs() > 1e12) {
                    return Err(MeshError::BadValue);
                }
                Ok(v)
            };
            let (a, mut b, mut c) = (at(0)?, at(1)?, at(2)?);
            if mirrored {
                std::mem::swap(&mut b, &mut c);
            }
            let u = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
            let v = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
            let n = [
                u[1] * v[2] - u[2] * v[1],
                u[2] * v[0] - u[0] * v[2],
                u[0] * v[1] - u[1] * v[0],
            ];
            let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
            // 面積のない三角形は描けない(法線が決まらない)ので飛ばす。数には入れる
            if !(len.is_finite() && len > 0.0) {
                continue;
            }
            let normal = [
                (n[0] / len) as f32,
                (n[1] / len) as f32,
                (n[2] / len) as f32,
            ];
            for p in [a, b, c] {
                let p = [p[0] as f32, p[1] as f32, p[2] as f32];
                for (k, v) in p.iter().enumerate() {
                    self.min[k] = self.min[k].min(*v);
                    self.max[k] = self.max[k].max(*v);
                }
                self.vertices.extend_from_slice(&p);
                self.vertices.extend_from_slice(&normal);
            }
        }
        self.triangles = total;
        Ok(())
    }
}

fn read_mesh<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    limits: &Limits,
    cancel: Cancel<'_>,
) -> Result<Mesh, MeshError> {
    let mut b = Builder {
        archive,
        limits,
        cancel,
        xml_left: limits.xml_total_bytes,
        budget: Budget::default(),
        models: HashMap::new(),
        steps: 0,
        vertices: Vec::new(),
        triangles: 0,
        min: [f32::INFINITY; 3],
        max: [f32::NEG_INFINITY; 3],
    };
    let root = b.model(ROOT_MODEL)?;
    if root.items.is_empty() {
        return Err(MeshError::NoBuild);
    }
    for item in &root.items {
        let file = model_path(item.path.as_deref())?;
        b.walk(&file, item.id, item.tf, 0, &mut Vec::new())?;
    }
    if b.vertices.is_empty() {
        return Err(MeshError::Empty);
    }
    Ok(Mesh {
        triangles: b.vertices.len() / 18,
        vertices: b.vertices,
        bbox: Bbox {
            min: b.min,
            max: b.max,
        },
    })
}

// ---- 読み込みのスレッド ----

/// 画面が読む、最新の要求の結果。
#[derive(Debug, Clone)]
pub enum ModelStatus {
    /// まだ読んでいる
    Loading,
    /// 読み終えた。`None` は読めなかった(元の案 2)
    Ready(Option<Arc<ModelData>>),
    /// ファイルが無かった(あとから置かれるかもしれない)。読めなかったのとは分ける
    Missing,
}

#[derive(Default)]
struct LinkState {
    /// 待っている要求(最新の 1 件だけ)
    want: Option<(u64, String)>,
    /// 最新の要求の通し番号。要求が無い(ジョブが無い)ときは `None`
    current: Option<u64>,
    seq: u64,
    done: Option<(u64, Option<Arc<ModelData>>)>,
    /// `done` が「ファイルが無い」の結果か(新しい要求・取り下げで下ろす)
    missing: bool,
    stop: bool,
}

struct LinkShared {
    state: Mutex<LinkState>,
    cv: Condvar,
}

/// `printer-model` スレッドとの窓口。要求は最新の 1 件だけ残り、画面は待たずに結果を読む。
pub struct ModelLink {
    shared: Arc<LinkShared>,
}

impl ModelLink {
    fn new_shared() -> Arc<LinkShared> {
        Arc::new(LinkShared {
            state: Mutex::new(LinkState::default()),
            cv: Condvar::new(),
        })
    }

    /// `printer-model` スレッドを起こす。起こせなければ `None`(3D は出さない)。
    pub fn spawn(dir: String) -> Option<Self> {
        let shared = Self::new_shared();
        let thread_shared = shared.clone();
        std::thread::Builder::new()
            .name("printer-model".into())
            .spawn(move || {
                run_loader(&thread_shared, |name, cancel| {
                    load_model(&dir, name, &Limits::PRODUCTION, cancel)
                })
            })
            .map_err(|_| eprintln!("printer: 3D の読み込みのスレッドを起動できない"))
            .ok()?;
        Some(Self { shared })
    }

    /// スレッドなしの窓口(試験用。`deliver` で結果を渡す)。
    #[cfg(test)]
    pub fn detached() -> Self {
        Self {
            shared: Self::new_shared(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, LinkState> {
        self.shared.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 読みたいファイル名を置く(`None` は「いまモデルは要らない」)。前の待ちは捨てる。
    pub fn request(&self, name: Option<&ModelName>) {
        let mut st = self.lock();
        match name {
            Some(name) => {
                st.seq += 1;
                let seq = st.seq;
                st.current = Some(seq);
                st.want = Some((seq, name.as_str().to_string()));
                st.done = None;
                st.missing = false;
                self.shared.cv.notify_one();
            }
            None => {
                st.current = None;
                st.want = None;
                st.done = None;
                st.missing = false;
            }
        }
    }

    /// 最新の要求の結果。要求が無ければ `None`。ロックが取れないとき(スレッドが結果を置く一瞬)も `None`
    /// (呼び出し側は前の値のまま)。
    pub fn status(&self) -> Option<ModelStatus> {
        let st = match self.shared.state.try_lock() {
            Ok(g) => g,
            Err(TryLockError::Poisoned(e)) => e.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        let cur = st.current?;
        Some(match &st.done {
            Some((seq, _)) if *seq == cur && st.missing => ModelStatus::Missing,
            Some((seq, data)) if *seq == cur => ModelStatus::Ready(data.clone()),
            _ => ModelStatus::Loading,
        })
    }

    /// 試験用: 窓口を画面に渡したあとも結果を渡せる持ち手。
    #[cfg(test)]
    pub fn handle(&self) -> LinkHandle {
        LinkHandle(self.shared.clone())
    }
}

/// 試験用: スレッドの代わりに、最新の要求へ結果を渡す。
#[cfg(test)]
#[derive(Clone)]
pub struct LinkHandle(Arc<LinkShared>);

#[cfg(test)]
impl LinkHandle {
    pub fn deliver(&self, data: Option<Arc<ModelData>>) {
        let mut st = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cur) = st.current {
            st.want = None;
            st.done = Some((cur, data));
            st.missing = false;
        }
    }

    /// `deliver` の「ファイルが無い」版。
    pub fn deliver_missing(&self) {
        let mut st = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cur) = st.current {
            st.want = None;
            st.done = Some((cur, None));
            st.missing = true;
        }
    }

    /// これまでに出された要求の数(`request(Some(..))` のたびに 1 つ増える)。
    pub fn requests(&self) -> u64 {
        self.0.state.lock().unwrap_or_else(|e| e.into_inner()).seq
    }

    /// 要求が取り下げられている(ジョブが無い)。
    pub fn idle(&self) -> bool {
        self.0
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .current
            .is_none()
    }
}

impl Drop for ModelLink {
    fn drop(&mut self) {
        self.lock().stop = true;
        self.shared.cv.notify_all();
    }
}

/// `load` は、名前と「やめる印」(新しい要求・取り下げ・終了で真)を受け取って読む。やめた結果は捨てられる。
fn run_loader(shared: &LinkShared, load: impl Fn(&str, Cancel<'_>) -> LoadOutcome) {
    loop {
        let (seq, name) = {
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if st.stop {
                    return;
                }
                if let Some(w) = st.want.take() {
                    break w;
                }
                st = shared.cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        };
        // 1 回の読み込みは panic しても、その回を「読めない」にしてスレッドは続ける
        let cancel = || {
            let st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.stop || st.current != Some(seq)
        };
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| load(&name, &cancel)))
                .unwrap_or(LoadOutcome::Unreadable);
        let (data, missing) = match outcome {
            LoadOutcome::Model(m) => (Some(Arc::new(m)), false),
            LoadOutcome::Unreadable => (None, false),
            LoadOutcome::Missing => (None, true),
        };
        let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.current == Some(seq) {
            st.done = Some((seq, data));
            st.missing = missing;
        }
    }
}

// ---- 見本・試験用の 3MF を作る ----

/// 偽の .gcode.3mf を作る(`miharashi png` の見本と試験が、本物の読み込みの道を通すために使う)。
pub mod fixture {
    use super::*;
    use std::io::{Cursor, Write};
    use zip::ZipWriter;
    use zip::write::SimpleFileOptions;

    /// ZIP の 1 項目。`deflate` が false なら無圧縮。
    pub struct Entry<'a> {
        pub name: &'a str,
        pub data: &'a [u8],
        pub deflate: bool,
    }

    pub fn entry<'a>(name: &'a str, data: &'a [u8]) -> Entry<'a> {
        Entry {
            name,
            data,
            deflate: true,
        }
    }

    pub fn zip_of(entries: &[Entry<'_>]) -> Vec<u8> {
        let mut w = ZipWriter::new(Cursor::new(Vec::new()));
        for e in entries {
            let method = if e.deflate {
                CompressionMethod::Deflated
            } else {
                CompressionMethod::Stored
            };
            let opts = SimpleFileOptions::default().compression_method(method);
            if w.start_file(e.name, opts).is_ok() {
                let _ = w.write_all(e.data);
            }
        }
        w.finish().map(Cursor::into_inner).unwrap_or_default()
    }

    /// 書き込み先が戻れない ZIP(データ記述子つき。スライサの出力に多い形)。ローカルヘッダの crc・大きさは 0 で、
    /// 本当の値は項目のあとの記述子に入る。
    #[cfg(test)]
    pub fn zip_stream_of(entries: &[Entry<'_>]) -> Vec<u8> {
        let mut w = ZipWriter::new_stream(Vec::new());
        for e in entries {
            let method = if e.deflate {
                CompressionMethod::Deflated
            } else {
                CompressionMethod::Stored
            };
            let opts = SimpleFileOptions::default().compression_method(method);
            if w.start_file(e.name, opts).is_ok() {
                let _ = w.write_all(e.data);
            }
        }
        w.finish().map(|s| s.into_inner()).unwrap_or_default()
    }

    /// 全体のコメントつきの ZIP。
    #[cfg(test)]
    pub fn zip_with_comment(entries: &[Entry<'_>], comment: &[u8]) -> Vec<u8> {
        let mut w = ZipWriter::new(Cursor::new(Vec::new()));
        for e in entries {
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            if w.start_file(e.name, opts).is_ok() {
                let _ = w.write_all(e.data);
            }
        }
        let _ = w.set_raw_comment(comment.to_vec().into_boxed_slice());
        w.finish().map(Cursor::into_inner).unwrap_or_default()
    }

    /// 三角形 2 つ(四角形を折った形)。高さ 10・行列で (100, 50, 0) へ平行移動。
    pub const OBJECT_MODEL: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<model unit="millimeter" xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02">
 <resources>
  <object id="1" type="model">
   <mesh>
    <vertices>
     <vertex x="0" y="0" z="0"/>
     <vertex x="10" y="0" z="0"/>
     <vertex x="10" y="10" z="0"/>
     <vertex x="0" y="10" z="10"/>
    </vertices>
    <triangles>
     <triangle v1="0" v2="1" v3="2"/>
     <triangle v1="0" v2="2" v3="3"/>
    </triangles>
   </mesh>
  </object>
 </resources>
</model>"#;

    /// `3D/Objects/object_1.model` の物体 1 を、平行移動つきの行列で置く(Bambu 系の形: `p:path` で参照)。
    pub const ROOT_MODEL: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<model unit="millimeter" xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02" xmlns:p="http://schemas.microsoft.com/3dmanufacturing/production/2015/06">
 <resources>
  <object id="2" type="model">
   <components>
    <component p:path="/3D/Objects/object_1.model" objectid="1"/>
   </components>
  </object>
 </resources>
 <build>
  <item objectid="2" transform="1 0 0 0 1 0 0 0 1 100 50 0"/>
 </build>
</model>"#;

    /// 見本・試験の標準の 3MF(`thumbnail` があれば `Metadata/plate_1.png` に入れる)。
    pub fn standard_3mf(thumbnail_png: Option<&[u8]>) -> Vec<u8> {
        let mut entries = vec![
            entry("3D/3dmodel.model", ROOT_MODEL.as_bytes()),
            entry("3D/Objects/object_1.model", OBJECT_MODEL.as_bytes()),
        ];
        if let Some(png) = thumbnail_png {
            entries.push(entry("Metadata/plate_1.png", png));
        }
        zip_of(&entries)
    }

    /// 見本用: 画像を PNG にする。
    pub fn png_of(p: &Pixmap) -> Vec<u8> {
        p.encode_png().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::{Entry, OBJECT_MODEL, ROOT_MODEL, entry, png_of, standard_3mf, zip_of};
    use super::*;
    use std::io::Cursor;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    fn tiny_png(w: u32, h: u32) -> Vec<u8> {
        let mut c = miharashi_render::Canvas::new(w, h);
        c.clear(miharashi_render::canvas::rgba(200, 80, 60, 255));
        png_of(&c.pixmap)
    }

    fn load(bytes: &[u8], limits: &Limits) -> Result<Loaded, OpenError> {
        load_archive(Cursor::new(bytes), bytes.len() as u64, limits)
    }

    fn mesh_err(bytes: &[u8], limits: &Limits) -> MeshError {
        load(bytes, limits).unwrap().mesh.unwrap_err()
    }

    /// 1 つの物体にメッシュ(三角形 `n` 個)を持つ `.model`。
    fn model_with_triangles(n: usize) -> String {
        let mut s = String::from(
            r#"<model><resources><object id="1"><mesh><vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="1"/></vertices><triangles>"#,
        );
        for _ in 0..n {
            s.push_str(r#"<triangle v1="0" v2="1" v3="2"/>"#);
        }
        s.push_str(r#"</triangles></mesh></object></resources><build><item objectid="1"/></build></model>"#);
        s
    }

    fn only_root(model: &str) -> Vec<u8> {
        zip_of(&[entry("3D/3dmodel.model", model.as_bytes())])
    }

    #[test]
    fn production_limits_match_the_design() {
        let l = Limits::PRODUCTION;
        assert_eq!(l.file_bytes, 200 << 20);
        assert_eq!(l.entries, 10_000);
        assert_eq!(l.xml_entry_bytes, 64 << 20);
        assert_eq!(l.xml_total_bytes, 256 << 20);
        assert_eq!(l.png_bytes, 8 << 20);
        assert_eq!(l.xml_nodes, 2_000_000);
        assert_eq!(l.triangles, 300_000);
        assert_eq!(l.component_depth, 4);
        assert_eq!(l.png_dim, 2048);
    }

    /// AC9: 三角形 2 つ・配置の行列(平行移動)・サムネイル付きから、三角形の数・高さ・サムネイルが取れる。
    #[test]
    fn a_standard_file_gives_the_mesh_the_height_and_the_thumbnail() {
        let png = tiny_png(64, 48);
        let bytes = standard_3mf(Some(&png));
        let loaded = load(&bytes, &Limits::PRODUCTION).unwrap();
        let mesh = loaded.mesh.unwrap();
        assert_eq!(mesh.triangles, 2);
        assert_eq!(mesh.vertices.len(), 2 * 3 * 6);
        // 行列の最後の 3 つが平行移動: x 100..110、y 50..60、z 0..10(高さ 10)
        assert_eq!(mesh.bbox.min, [100.0, 50.0, 0.0]);
        assert_eq!(mesh.bbox.max, [110.0, 60.0, 10.0]);
        assert!((mesh.bbox.max[2] - mesh.bbox.min[2] - 10.0).abs() < 1e-6);
        let thumb = loaded.thumbnail.unwrap();
        assert_eq!((thumb.width(), thumb.height()), (64, 48));
        // 法線は単位ベクトル。1 つ目の三角形(z = 0 の平面)は ±Z
        for v in mesh.vertices.chunks(6) {
            let n = &v[3..6];
            let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
            assert!((len - 1.0).abs() < 1e-5, "{n:?}");
        }
        assert_eq!(&mesh.vertices[3..6], &[0.0, 0.0, 1.0]);
        // 戻り先: 3D もサムネイルもあるデータになる
        let data = Loaded {
            mesh: Ok(mesh),
            thumbnail: Ok(thumb),
        }
        .into_data()
        .unwrap();
        assert!(data.has_3d() && data.thumbnail.is_some());
    }

    /// メッシュが 3dmodel.model の中にある(components を使わない)標準の形も読める。
    #[test]
    fn inline_meshes_in_the_root_model_and_object_transforms_work() {
        let model = r#"<model xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02"><resources>
          <object id="1"><mesh><vertices><vertex x="0" y="0" z="0"/><vertex x="2" y="0" z="0"/><vertex x="0" y="2" z="0"/></vertices>
          <triangles><triangle v1="0" v2="1" v3="2"/></triangles></mesh></object>
          <object id="2"><components><component objectid="1" transform="2 0 0 0 2 0 0 0 2 0 0 1"/></components></object>
          </resources><build><item objectid="2" transform="1 0 0 0 1 0 0 0 1 10 0 0"/></build></model>"#;
        let mesh = load(&only_root(model), &Limits::PRODUCTION)
            .unwrap()
            .mesh
            .unwrap();
        // 先に component(2 倍 + z に 1)、後に item(x に 10)
        assert_eq!(mesh.bbox.min, [10.0, 0.0, 1.0]);
        assert_eq!(mesh.bbox.max, [14.0, 4.0, 1.0]);
    }

    /// 鏡像の行列は巻きを直して、法線を外向きのままにする。
    #[test]
    fn a_mirroring_transform_keeps_the_normal_pointing_the_same_way() {
        let model = |tf: &str| {
            format!(
                r#"<model><resources><object id="1"><mesh><vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/></vertices>
                <triangles><triangle v1="0" v2="1" v3="2"/></triangles></mesh></object></resources>
                <build><item objectid="1" transform="{tf}"/></build></model>"#
            )
        };
        let nz = |tf: &str| {
            load(&only_root(&model(tf)), &Limits::PRODUCTION)
                .unwrap()
                .mesh
                .unwrap()
                .vertices[5]
        };
        assert_eq!(nz("1 0 0 0 1 0 0 0 1 0 0 0"), 1.0);
        // x を反転(巻きが逆になる)。巻きを直すので、面の向きは +Z のまま
        assert_eq!(nz("-1 0 0 0 1 0 0 0 1 0 0 0"), 1.0);
    }

    /// AC9: サムネイルだけのファイル(3D が読めない)はサムネイルだけ。どちらも無ければ元の案 2。
    #[test]
    fn a_file_without_a_readable_mesh_falls_back_to_the_thumbnail_then_to_nothing() {
        let png = tiny_png(10, 10);
        let thumb_only = zip_of(&[entry("Metadata/plate_1.png", &png)]);
        let l = load(&thumb_only, &Limits::PRODUCTION).unwrap();
        assert_eq!(l.mesh.clone().unwrap_err(), MeshError::NoModel);
        let data = l.into_data().unwrap();
        assert!(!data.has_3d() && data.thumbnail.is_some());
        // 2 つ目の名前
        let alt = zip_of(&[entry("Metadata/thumbnail.png", &png)]);
        assert!(load(&alt, &Limits::PRODUCTION).unwrap().thumbnail.is_ok());
        // どちらも無い
        let empty = zip_of(&[entry("readme.txt", b"x")]);
        assert!(
            load(&empty, &Limits::PRODUCTION)
                .unwrap()
                .into_data()
                .is_none()
        );
        // 3D だけ(サムネイルが無い)は 3D だけ
        let mesh_only = standard_3mf(None);
        let l = load(&mesh_only, &Limits::PRODUCTION).unwrap();
        assert_eq!(l.thumbnail.as_ref().unwrap_err(), &ThumbError::Missing);
        let data = l.into_data().unwrap();
        assert!(data.has_3d() && data.thumbnail.is_none());
        // サムネイルだけ壊れている: 3D だけ
        let bad = zip_of(&[
            entry("3D/3dmodel.model", ROOT_MODEL.as_bytes()),
            entry("3D/Objects/object_1.model", OBJECT_MODEL.as_bytes()),
            entry("Metadata/plate_1.png", b"not a png at all, just text"),
        ]);
        let l = load(&bad, &Limits::PRODUCTION).unwrap();
        assert_eq!(l.thumbnail.as_ref().unwrap_err(), &ThumbError::BadPng);
        assert!(l.into_data().unwrap().has_3d());
    }

    /// AC9: XML だけ読めないもの(循環・範囲外の番号・NaN・三角形の上限・形式)は、サムネイルが読めればサムネイル。
    #[test]
    fn broken_models_give_the_thumbnail_and_name_the_reason() {
        let png = tiny_png(8, 8);
        let with_thumb = |model: &str| {
            zip_of(&[
                entry("3D/3dmodel.model", model.as_bytes()),
                entry("Metadata/plate_1.png", &png),
            ])
        };
        let one = |vertex: &str, tri: &str, tf: &str| {
            format!(
                r#"<model><resources><object id="1"><mesh><vertices>{vertex}</vertices><triangles>{tri}</triangles></mesh></object></resources>
                <build><item objectid="1" {tf}/></build></model>"#
            )
        };
        let v3 =
            r#"<vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/>"#;
        let tri = r#"<triangle v1="0" v2="1" v3="2"/>"#;
        let cases: Vec<(&str, String, MeshError)> = vec![
            (
                "範囲外の頂点の番号",
                one(v3, r#"<triangle v1="0" v2="1" v3="3"/>"#, ""),
                MeshError::BadValue,
            ),
            (
                "巨大な頂点の番号",
                one(v3, r#"<triangle v1="0" v2="1" v3="4294967295"/>"#, ""),
                MeshError::BadValue,
            ),
            (
                "NaN の座標",
                one(r#"<vertex x="NaN" y="0" z="0"/>"#, "", ""),
                MeshError::BadValue,
            ),
            (
                "無限大の座標",
                one(r#"<vertex x="inf" y="0" z="0"/>"#, "", ""),
                MeshError::BadValue,
            ),
            (
                "NaN の行列",
                one(v3, tri, r#"transform="1 0 0 0 1 0 0 0 1 NaN 0 0""#),
                MeshError::BadValue,
            ),
            (
                "要素が足りない行列",
                one(v3, tri, r#"transform="1 0 0 0 1 0 0 0 1 0 0""#),
                MeshError::BadValue,
            ),
            (
                "行列が大きすぎて座標があふれる",
                one(
                    v3,
                    tri,
                    r#"transform="1e300 0 0 0 1e300 0 0 0 1e300 0 0 0""#,
                ),
                MeshError::BadValue,
            ),
            (
                "DTD",
                format!("<!DOCTYPE model [<!ENTITY a \"b\">]>{}", one(v3, tri, "")),
                MeshError::Xml,
            ),
            (
                "XML が壊れている",
                "<model><resources>".to_string(),
                MeshError::Xml,
            ),
            (
                "build が無い",
                "<model><resources/></model>".to_string(),
                MeshError::NoBuild,
            ),
            (
                "参照先の物体が無い",
                r#"<model><resources/><build><item objectid="9"/></build></model>"#.to_string(),
                MeshError::BadReference,
            ),
            ("三角形が 0", one(v3, "", ""), MeshError::Empty),
            (
                "面積のない三角形だけ",
                one(
                    r#"<vertex x="0" y="0" z="0"/><vertex x="0" y="0" z="0"/><vertex x="0" y="0" z="0"/>"#,
                    tri,
                    "",
                ),
                MeshError::Empty,
            ),
        ];
        for (name, model, want) in cases {
            let bytes = with_thumb(&model);
            let l = load(&bytes, &Limits::PRODUCTION).unwrap();
            assert_eq!(l.mesh.clone().unwrap_err(), want, "{name}");
            let data = l
                .into_data()
                .unwrap_or_else(|| panic!("{name}: サムネイルは残る"));
            assert!(!data.has_3d() && data.thumbnail.is_some(), "{name}");
        }
    }

    /// AC9: components の循環(自分自身・2 つの輪)と深すぎる入れ子を拒否する。
    #[test]
    fn component_cycles_and_deep_nesting_are_refused() {
        let comp = |id: u32, to: &[u32]| {
            let cs: String = to
                .iter()
                .map(|t| format!(r#"<component objectid="{t}"/>"#))
                .collect();
            format!(r#"<object id="{id}"><components>{cs}</components></object>"#)
        };
        let leaf = r#"<object id="100"><mesh><vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/></vertices><triangles><triangle v1="0" v2="1" v3="2"/></triangles></mesh></object>"#;
        let model = |objects: String, root: u32| {
            format!(
                r#"<model><resources>{objects}</resources><build><item objectid="{root}"/></build></model>"#
            )
        };
        let limits = Limits::PRODUCTION;
        assert_eq!(
            mesh_err(&only_root(&model(comp(1, &[1]), 1)), &limits),
            MeshError::Cycle
        );
        assert_eq!(
            mesh_err(
                &only_root(&model(format!("{}{}", comp(1, &[2]), comp(2, &[1])), 1)),
                &limits
            ),
            MeshError::Cycle
        );
        // 同じ物体を 2 回置くのは循環ではない(ひし形)
        let diamond = format!(
            "{leaf}{}{}{}",
            comp(1, &[2, 3]),
            comp(2, &[100]),
            comp(3, &[100])
        );
        assert_eq!(
            load(&only_root(&model(diamond, 1)), &limits)
                .unwrap()
                .mesh
                .unwrap()
                .triangles,
            2
        );
        // 深さ: item → 1 → 2 → 3 → 4 → 100(深さ 0..=4)は通り、もう 1 段で拒否
        let chain = |n: u32| {
            let mut s = leaf.to_string();
            for i in 1..=n {
                s.push_str(&comp(i, &[if i == n { 100 } else { i + 1 }]));
            }
            model(s, 1)
        };
        assert!(load(&only_root(&chain(4)), &limits).unwrap().mesh.is_ok());
        assert_eq!(mesh_err(&only_root(&chain(5)), &limits), MeshError::TooDeep);
        // 参照の展開が爆発しても、たどる回数の上限で止まる(三角形の上限より先)
        let mut boom = leaf.to_string();
        for i in 1..=3u32 {
            boom.push_str(&comp(i, &[i + 1; 40]));
        }
        boom.push_str(&comp(4, &[100; 40]));
        let small = Limits {
            walk_steps: 1000,
            triangles: usize::MAX,
            ..limits
        };
        assert_eq!(
            mesh_err(&only_root(&model(boom, 1)), &small),
            MeshError::TooMany
        );
    }

    /// AC9: 三角形の上限は、展開したあとの数で数える。読んでいる途中の `<triangle>` の数でも打ち切る。
    #[test]
    fn the_triangle_limit_counts_the_expanded_triangles() {
        let limits = Limits {
            triangles: 10,
            ..Limits::PRODUCTION
        };
        assert_eq!(
            load(&only_root(&model_with_triangles(10)), &limits)
                .unwrap()
                .mesh
                .unwrap()
                .triangles,
            10
        );
        assert_eq!(
            mesh_err(&only_root(&model_with_triangles(11)), &limits),
            MeshError::TooMany
        );
        // 参照を展開すると超える(読んだ数は 4 だが、5 回置くと 20)
        let m = r#"<model><resources>
          <object id="1"><mesh><vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="1"/></vertices>
          <triangles><triangle v1="0" v2="1" v3="2"/><triangle v1="0" v2="1" v3="2"/><triangle v1="0" v2="1" v3="2"/><triangle v1="0" v2="1" v3="2"/></triangles></mesh></object>
          <object id="2"><components><component objectid="1"/><component objectid="1"/><component objectid="1"/></components></object>
          </resources><build><item objectid="2"/></build></model>"#;
        assert_eq!(
            load(
                &only_root(m),
                &Limits {
                    triangles: 12,
                    ..limits
                }
            )
            .unwrap()
            .mesh
            .unwrap()
            .triangles,
            12
        );
        assert_eq!(mesh_err(&only_root(m), &limits), MeshError::TooMany);
        // 本番の上限(30 万)ちょうどと、1 つ多いもの
        let at = Limits::PRODUCTION.triangles;
        assert_eq!(
            load(&only_root(&model_with_triangles(at)), &Limits::PRODUCTION)
                .unwrap()
                .mesh
                .unwrap()
                .triangles,
            at
        );
        assert_eq!(
            mesh_err(
                &only_root(&model_with_triangles(at + 1)),
                &Limits::PRODUCTION
            ),
            MeshError::TooMany
        );
    }

    /// AC9: XML の項目の大きさは、実際に読んだバイトで数える(1 つの上限・合計の上限)。
    /// ZIP の見出しの `size` が小さくても、展開した中身が大きければ止める。
    #[test]
    fn xml_sizes_are_counted_by_the_bytes_actually_read() {
        let model = model_with_triangles(3);
        let bytes = only_root(&model);
        let exact = model.len();
        let at = |entry_max: usize, total: usize| Limits {
            xml_entry_bytes: entry_max,
            xml_total_bytes: total,
            ..Limits::PRODUCTION
        };
        assert!(load(&bytes, &at(exact, exact)).unwrap().mesh.is_ok());
        assert_eq!(mesh_err(&bytes, &at(exact - 1, exact)), MeshError::TooLarge);
        assert_eq!(mesh_err(&bytes, &at(exact, exact - 1)), MeshError::TooLarge);
        // 合計: ルートと物体のファイルの 2 つ(合計の上限は 2 つ目で効く)
        let root = ROOT_MODEL.len();
        let two = standard_3mf(None);
        assert!(
            load(
                &two,
                &at(OBJECT_MODEL.len().max(root), root + OBJECT_MODEL.len())
            )
            .unwrap()
            .mesh
            .is_ok()
        );
        assert_eq!(
            mesh_err(&two, &at(usize::MAX, root + OBJECT_MODEL.len() - 1)),
            MeshError::TooLarge
        );
        // 展開しても大きくならない圧縮(同じ文字の繰り返し)は、上限を超える分を読む前に止まる
        let big = format!("<model>{}</model>", " ".repeat(5_000_000));
        let bomb = only_root(&big);
        assert!(bomb.len() < 100_000, "圧縮で小さい: {}", bomb.len());
        assert_eq!(
            mesh_err(&bomb, &Limits::PRODUCTION.with_xml_entry(1_000_000)),
            MeshError::TooLarge
        );
        // 見出しの大きさ(`size`)を小さく偽っても、実際に読んだバイトで止まる(ローカルヘッダと中央ディレクトリの両方)
        let mut lying = bomb.clone();
        let mut i = 0;
        while i + 30 < lying.len() {
            if &lying[i..i + 4] == b"PK\x03\x04" {
                lying[i + 22..i + 26].copy_from_slice(&100u32.to_le_bytes());
            } else if &lying[i..i + 4] == b"PK\x01\x02" {
                lying[i + 24..i + 28].copy_from_slice(&100u32.to_le_bytes());
            }
            i += 1;
        }
        let e = mesh_err(&lying, &Limits::PRODUCTION.with_xml_entry(1_000_000));
        // zip crate(版を固定)は、見出しより長い中身を読もうとするとエラーにする
        assert_eq!(e, MeshError::Unreadable);
        // サムネイルの PNG の大きさ
        let png = tiny_png(16, 16);
        let with_png = zip_of(&[entry("Metadata/plate_1.png", &png)]);
        let thumb = |max: usize| {
            load(
                &with_png,
                &Limits {
                    png_bytes: max,
                    ..Limits::PRODUCTION
                },
            )
            .unwrap()
            .thumbnail
        };
        assert!(thumb(png.len()).is_ok());
        assert_eq!(thumb(png.len() - 1).unwrap_err(), ThumbError::TooLarge);
    }

    impl Limits {
        fn with_xml_entry(self, n: usize) -> Self {
            Limits {
                xml_entry_bytes: n,
                ..self
            }
        }
    }

    /// XML のノードの数の上限(roxmltree の `nodes_limit`)。超えたら XML が読めない扱い。
    #[test]
    fn the_xml_node_limit_is_enforced() {
        let bytes = only_root(&model_with_triangles(50));
        let at = |nodes: u32| Limits {
            xml_nodes: nodes,
            ..Limits::PRODUCTION
        };
        assert!(load(&bytes, &at(1_000)).unwrap().mesh.is_ok());
        assert_eq!(mesh_err(&bytes, &at(40)), MeshError::Xml);
    }

    /// AC9: PNG は IHDR の寸法を先に確かめる(デコードしない)。上限を超えたら読まない。
    #[test]
    fn png_dimensions_are_checked_before_decoding() {
        let big = tiny_png(100, 40);
        assert_eq!(png_dimensions(&big), Some((100, 40)));
        let limits = |dim: u32| Limits {
            png_dim: dim,
            ..Limits::PRODUCTION
        };
        let zipped = zip_of(&[entry("Metadata/plate_1.png", &big)]);
        assert!(load(&zipped, &limits(100)).unwrap().thumbnail.is_ok());
        assert_eq!(
            load(&zipped, &limits(99)).unwrap().thumbnail.unwrap_err(),
            ThumbError::Dimensions
        );
        // IHDR だけで、寸法が巨大なもの(中身はデコードできない)も、寸法で断る
        let mut huge = big[..33].to_vec();
        huge[16..20].copy_from_slice(&60_000u32.to_be_bytes());
        huge[20..24].copy_from_slice(&60_000u32.to_be_bytes());
        let zipped = zip_of(&[entry("Metadata/plate_1.png", &huge)]);
        assert_eq!(
            load(&zipped, &Limits::PRODUCTION)
                .unwrap()
                .thumbnail
                .unwrap_err(),
            ThumbError::Dimensions
        );
        // 幅 0 や署名の違いは壊れた PNG
        assert_eq!(png_dimensions(b"short"), None);
        let mut zero = big.clone();
        zero[16..20].copy_from_slice(&0u32.to_be_bytes());
        assert_eq!(
            decode_thumbnail(&zero, &Limits::PRODUCTION).unwrap_err(),
            ThumbError::BadPng
        );
        let mut sig = big.clone();
        sig[1] = b'X';
        assert_eq!(png_dimensions(&sig), None);
    }

    /// サムネイルは、中央の枠の最大(1280×720)に縦横比を保って縮める。小さければそのまま。
    #[test]
    fn the_thumbnail_is_shrunk_to_fit_the_frame_keeping_the_aspect_ratio() {
        let l = Limits::PRODUCTION;
        let wide = zip_of(&[entry("Metadata/plate_1.png", &tiny_png(2048, 1024))]);
        let t = load(&wide, &l).unwrap().thumbnail.unwrap();
        assert_eq!((t.width(), t.height()), (1280, 640));
        let tall = zip_of(&[entry("Metadata/plate_1.png", &tiny_png(1000, 2000))]);
        let t = load(&tall, &l).unwrap().thumbnail.unwrap();
        assert_eq!((t.width(), t.height()), (360, 720));
        // 上限の大きさ(2048×2048)は、デコーダの確保の予算(PRODUCTION)の内で読めて、枠に縮められる
        let max = zip_of(&[entry("Metadata/plate_1.png", &tiny_png(2048, 2048))]);
        let t = load(&max, &l).unwrap().thumbnail.unwrap();
        assert_eq!((t.width(), t.height()), (720, 720));
        let small = zip_of(&[entry("Metadata/plate_1.png", &tiny_png(640, 640))]);
        let t = load(&small, &l).unwrap().thumbnail.unwrap();
        assert_eq!((t.width(), t.height()), (640, 640));
        // 単色の画像は縮めても同じ色(平均が壊れていない)
        let t = load(&wide, &l).unwrap().thumbnail.unwrap();
        assert_eq!(&t.data()[..4], &[200, 80, 60, 255][..]);
    }

    /// AC9: 圧縮の方式(無圧縮・deflate)と暗号化。無圧縮でも読める。
    #[test]
    fn stored_entries_are_read_and_unknown_methods_are_not() {
        let bytes = zip_of(&[
            Entry {
                name: "3D/3dmodel.model",
                data: ROOT_MODEL.as_bytes(),
                deflate: false,
            },
            Entry {
                name: "3D/Objects/object_1.model",
                data: OBJECT_MODEL.as_bytes(),
                deflate: false,
            },
        ]);
        assert_eq!(
            load(&bytes, &Limits::PRODUCTION)
                .unwrap()
                .mesh
                .unwrap()
                .triangles,
            2
        );
        // 方式の番号を bzip2(12)に書き換えた項目は、読まない(ローカルヘッダと中央ディレクトリの両方)
        let mut patched = bytes.clone();
        let mut i = 0;
        while i + 10 < patched.len() {
            let sig = &patched[i..i + 4];
            if sig == b"PK\x03\x04" {
                patched[i + 8] = 12;
            } else if sig == b"PK\x01\x02" {
                patched[i + 10] = 12;
            }
            i += 1;
        }
        let l = load(&patched, &Limits::PRODUCTION).unwrap();
        assert!(l.mesh.is_err());
        // 暗号化のビット(汎用フラグの bit0)を立てた項目も読まない
        let mut enc = bytes;
        let mut i = 0;
        while i + 10 < enc.len() {
            if &enc[i..i + 4] == b"PK\x03\x04" {
                enc[i + 6] |= 1;
            } else if &enc[i..i + 4] == b"PK\x01\x02" {
                enc[i + 8] |= 1;
            }
            i += 1;
        }
        assert!(load(&enc, &Limits::PRODUCTION).unwrap().mesh.is_err());
    }

    /// AC9: 壊れた ZIP・項目の数の上限(EOCD の件数)・ZIP64・ファイルの大きさ。
    #[test]
    fn broken_zips_and_entry_counts_are_refused_before_parsing() {
        let l = Limits::PRODUCTION;
        assert_eq!(load(b"", &l).unwrap_err(), OpenError::BrokenZip);
        assert_eq!(
            load(b"this is not a zip file at all", &l).unwrap_err(),
            OpenError::BrokenZip
        );
        let good = standard_3mf(None);
        assert_eq!(
            load(&good[..good.len() / 2], &l).unwrap_err(),
            OpenError::BrokenZip
        );
        // 項目の数
        let names: Vec<String> = (0..12).map(|i| format!("f{i}.txt")).collect();
        let entries: Vec<Entry<'_>> = names.iter().map(|n| entry(n, b"x")).collect();
        let many = zip_of(&entries);
        let at = |n: usize| Limits { entries: n, ..l };
        assert!(load(&many, &at(12)).is_ok());
        assert_eq!(load(&many, &at(11)).unwrap_err(), OpenError::TooManyEntries);
        // 本番の 1 万: EOCD の件数が 10001 なら、中央ディレクトリを読む前に断る
        let mut lie = many.clone();
        let eocd = lie.windows(4).rposition(|w| w == b"PK\x05\x06").unwrap();
        for off in [8, 10] {
            lie[eocd + off..eocd + off + 2].copy_from_slice(&10_001u16.to_le_bytes());
        }
        assert_eq!(load(&lie, &l).unwrap_err(), OpenError::TooManyEntries);
        for off in [8, 10] {
            lie[eocd + off..eocd + off + 2].copy_from_slice(&10_000u16.to_le_bytes());
        }
        // 件数が 10000 は上限の内(中身が合わないので ZIP としては壊れている)
        assert_eq!(load(&lie, &l).unwrap_err(), OpenError::BrokenZip);
        // 0xFFFF(ZIP64 の印)と ZIP64 の locator
        let mut z64 = many.clone();
        for off in [8, 10] {
            z64[eocd + off..eocd + off + 2].copy_from_slice(&u16::MAX.to_le_bytes());
        }
        assert_eq!(load(&z64, &l).unwrap_err(), OpenError::TooManyEntries);
        let mut loc = many[..eocd].to_vec();
        loc.extend_from_slice(b"PK\x06\x07");
        loc.extend_from_slice(&[0u8; 16]);
        loc.extend_from_slice(&many[eocd..]);
        assert_eq!(load(&loc, &l).unwrap_err(), OpenError::TooManyEntries);
        // ファイルの大きさ(読み手の `size` で見る。中身は読まない)
        assert_eq!(
            load_archive(Cursor::new(&good[..]), l.file_bytes + 1, &l).unwrap_err(),
            OpenError::TooLarge
        );
        assert!(
            load_archive(
                Cursor::new(&good[..]),
                good.len() as u64,
                &Limits {
                    file_bytes: good.len() as u64,
                    ..l
                }
            )
            .is_ok()
        );
        assert_eq!(
            load_archive(
                Cursor::new(&good[..]),
                good.len() as u64,
                &Limits {
                    file_bytes: good.len() as u64 - 1,
                    ..l
                }
            )
            .unwrap_err(),
            OpenError::TooLarge
        );
    }

    // ---- ZIP の中央ディレクトリ(T6 のレビュー) ----

    /// EOCD の署名と 18 バイトの本体(件数 0・コメント 0)。偽の EOCD として足す。
    fn fake_eocd() -> Vec<u8> {
        let mut v = b"PK\x05\x06".to_vec();
        v.extend_from_slice(&[0u8; 18]);
        v
    }

    fn comment_zip() -> Vec<u8> {
        fixture::zip_with_comment(
            &[
                entry("3D/3dmodel.model", ROOT_MODEL.as_bytes()),
                entry("3D/Objects/object_1.model", OBJECT_MODEL.as_bytes()),
            ],
            b"made by a slicer",
        )
    }

    /// 検査した EOCD の件数・範囲と、zip crate が実際に読むものが同じ: 後ろに足した偽の EOCD(コメントの長さが
    /// ファイルの末尾に届かない・届く)や余分なデータは、読む前に断る(前の EOCD が本物でも、そちらへ戻らない)。
    #[test]
    fn extra_bytes_and_fake_eocds_after_the_real_one_are_refused() {
        let l = Limits::PRODUCTION;
        let good = standard_3mf(None);
        assert!(load(&good, &l).unwrap().mesh.is_ok());
        // 後ろに偽の EOCD(件数 0・コメント 0)
        let mut fake = good.clone();
        fake.extend_from_slice(&fake_eocd());
        assert_eq!(load(&fake, &l).unwrap_err(), OpenError::BrokenZip);
        // 偽の EOCD の件数が上限以下でも、本物の件数が上限を超えるなら、本物へは戻らず BrokenZip
        let names: Vec<String> = (0..12).map(|i| format!("f{i}.txt")).collect();
        let entries: Vec<Entry<'_>> = names.iter().map(|n| entry(n, b"x")).collect();
        let mut many = zip_of(&entries);
        many.extend_from_slice(&fake_eocd());
        let at11 = Limits { entries: 11, ..l };
        assert_eq!(load(&many, &at11).unwrap_err(), OpenError::BrokenZip);
        // 余分なデータ(署名なし)
        let mut junk = good.clone();
        junk.extend_from_slice(b"trailing junk");
        assert_eq!(load(&junk, &l).unwrap_err(), OpenError::BrokenZip);
        // 前に別の ZIP がついたもの(最後の EOCD の位置が先頭からの位置とずれる)
        let mut prefixed = standard_3mf(None);
        prefixed.extend_from_slice(&good);
        assert_eq!(load(&prefixed, &l).unwrap_err(), OpenError::BrokenZip);
        // コメントの中に EOCD の署名(本物の EOCD の前の候補ではなく、後ろにある候補)
        let mut in_comment = standard_3mf(None);
        let n = in_comment.len();
        in_comment[n - 2..].copy_from_slice(&18u16.to_le_bytes());
        in_comment.extend_from_slice(&fake_eocd()[..18]);
        assert_eq!(load(&in_comment, &l).unwrap_err(), OpenError::BrokenZip);
        // 正しいコメントつきの ZIP は読める
        assert!(load(&comment_zip(), &l).unwrap().mesh.is_ok());
    }

    /// 中央ディレクトリの実際のレコードの数が EOCD の件数と同じ・ディレクトリが EOCD の直前に収まる・ディスク番号が 0。
    #[test]
    fn the_central_directory_must_match_the_eocd() {
        let l = Limits::PRODUCTION;
        let good = standard_3mf(None);
        let eocd = good.windows(4).rposition(|w| w == b"PK\x05\x06").unwrap();
        let patch = |off: usize, bytes: &[u8]| {
            let mut v = good.clone();
            v[eocd + off..eocd + off + bytes.len()].copy_from_slice(bytes);
            v
        };
        // 件数を 1 つ減らす(ディレクトリにはレコードがもう 1 つ残る)・増やす
        for n in [1u16, 3] {
            let mut v = patch(8, &n.to_le_bytes());
            v[eocd + 10..eocd + 12].copy_from_slice(&n.to_le_bytes());
            assert_eq!(load(&v, &l).unwrap_err(), OpenError::BrokenZip, "件数 {n}");
        }
        // このディスクの件数と全体の件数が違う
        assert_eq!(
            load(&patch(8, &1u16.to_le_bytes()), &l).unwrap_err(),
            OpenError::BrokenZip
        );
        // ディスク番号
        assert_eq!(
            load(&patch(4, &1u16.to_le_bytes()), &l).unwrap_err(),
            OpenError::BrokenZip
        );
        assert_eq!(
            load(&patch(6, &1u16.to_le_bytes()), &l).unwrap_err(),
            OpenError::BrokenZip
        );
        // ディレクトリの位置・大きさが EOCD の直前に収まらない
        let off = u32::from_le_bytes(good[eocd + 16..eocd + 20].try_into().unwrap());
        assert_eq!(
            load(&patch(16, &(off + 1).to_le_bytes()), &l).unwrap_err(),
            OpenError::BrokenZip
        );
        assert_eq!(
            load(&patch(12, &1u32.to_le_bytes()), &l).unwrap_err(),
            OpenError::BrokenZip
        );
        // ZIP64 の印(大きさ・位置)
        assert_eq!(
            load(&patch(12, &u32::MAX.to_le_bytes()), &l).unwrap_err(),
            OpenError::TooManyEntries
        );
        assert_eq!(
            load(&patch(16, &u32::MAX.to_le_bytes()), &l).unwrap_err(),
            OpenError::TooManyEntries
        );
        // 中央ディレクトリのレコードの署名を壊す
        let mut broken = good.clone();
        let cd = good.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
        broken[cd + 1] = b'X';
        assert_eq!(load(&broken, &l).unwrap_err(), OpenError::BrokenZip);
    }

    /// ファイルは最初の `fstat` の大きさだけを 1 回でメモリに読み、そのあとは読まない。読んだあとに同じファイルを
    /// 書き換えても結果は変わらない。途中で大きさが変わっていたら(短い・長い)読まない。
    #[test]
    fn the_file_is_read_once_into_memory_and_not_again() {
        use std::io::Write;
        let l = Limits::PRODUCTION;
        let good = standard_3mf(Some(&tiny_png(16, 16)));
        // 読んだあとで、同じ inode を別の中身に書き換える
        let d = Dir::new("snapshot");
        let path = d.path("a.gcode.3mf");
        std::fs::write(&path, &good).unwrap();
        let (file, meta) = safe_file::open_regular_nofollow(path.to_str().unwrap()).unwrap();
        let snap = snapshot(file, meta.len(), &l).unwrap();
        assert_eq!(snap, good);
        std::fs::write(&path, vec![7u8; 4096]).unwrap();
        let loaded = load_bytes(&snap, &l, &|| false).unwrap();
        assert_eq!(loaded.mesh.unwrap().triangles, 2, "書き換えの前の中身");
        assert!(loaded.thumbnail.is_ok());
        // 読み手: 全部を返して終わりを知らせたあとの読み・位置の移動は、すべて失敗する
        struct OneShot {
            inner: Cursor<Vec<u8>>,
            ended: bool,
        }
        impl Read for OneShot {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                if self.ended {
                    return Err(std::io::Error::other("終わりのあとの読み"));
                }
                let n = self.inner.read(b)?;
                self.ended = n == 0;
                Ok(n)
            }
        }
        impl Seek for OneShot {
            fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
                if self.ended {
                    return Err(std::io::Error::other("終わりのあとの位置の移動"));
                }
                self.inner.seek(to)
            }
        }
        let once = OneShot {
            inner: Cursor::new(good.clone()),
            ended: false,
        };
        let r = load_archive(once, good.len() as u64, &l).unwrap();
        assert_eq!(r.mesh.unwrap().triangles, 2);
        // 大きさが変わった: 開いたあとに追記された(読む前にもう 1 バイト読める)・縮んだ
        std::fs::write(&path, &good).unwrap();
        let (file, meta) = safe_file::open_regular_nofollow(path.to_str().unwrap()).unwrap();
        let mut app = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        app.write_all(&fake_eocd()).unwrap();
        app.flush().unwrap();
        assert_eq!(
            load_archive(file, meta.len(), &l).unwrap_err(),
            OpenError::BrokenZip
        );
        let (file, meta) = safe_file::open_regular_nofollow(path.to_str().unwrap()).unwrap();
        std::fs::write(&path, &good[..good.len() - 10]).unwrap();
        assert_eq!(
            load_archive(file, meta.len() + 10, &l).unwrap_err(),
            OpenError::BrokenZip
        );
        // 上限を超える大きさは、読まずに断る(確保もしない)
        struct NoRead;
        impl Read for NoRead {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                panic!("上限を超えるファイルを読んだ")
            }
        }
        impl Seek for NoRead {
            fn seek(&mut self, _: SeekFrom) -> std::io::Result<u64> {
                panic!("上限を超えるファイルを読んだ")
            }
        }
        assert_eq!(
            load_archive(NoRead, l.file_bytes + 1, &l).unwrap_err(),
            OpenError::TooLarge
        );
    }

    /// ローカルヘッダと中央ディレクトリの食い違い(名前・圧縮方式・大きさ)は読まない。
    #[test]
    fn local_headers_must_match_the_central_directory() {
        let l = Limits::PRODUCTION;
        let good = standard_3mf(None);
        assert!(load(&good, &l).unwrap().mesh.is_ok());
        let local = |name: &[u8]| good.windows(name.len()).position(|w| w == name).unwrap();
        // 名前: ローカルヘッダだけ別の名前(同じ長さ)
        let mut renamed = good.clone();
        let at = local(b"3D/3dmodel.model");
        renamed[at..at + 16].copy_from_slice(b"3D/3dmodeX.model");
        assert_eq!(load(&renamed, &l).unwrap_err(), OpenError::BrokenZip);
        // 圧縮方式: ローカルヘッダだけ無圧縮(0)にする
        let mut method = good.clone();
        let head = good.windows(4).position(|w| w == b"PK\x03\x04").unwrap();
        assert_eq!(method[head + 8], 8);
        method[head + 8] = 0;
        assert_eq!(load(&method, &l).unwrap_err(), OpenError::BrokenZip);
        // 展開後の大きさ: ローカルヘッダだけ違う
        let mut sized = good.clone();
        sized[head + 22..head + 26].copy_from_slice(&7u32.to_le_bytes());
        assert_eq!(load(&sized, &l).unwrap_err(), OpenError::BrokenZip);
        // 重複した名前(中央ディレクトリに同じ名前が 2 つ)。ZipWriter は重複を作らないので、2 つ目の名前を書き換えて同じにする
        let two = zip_of(&[
            entry("3D/3dmodel.model", ROOT_MODEL.as_bytes()),
            entry("3D/3dmodeX.model", OBJECT_MODEL.as_bytes()),
        ]);
        let mut same = two.clone();
        let mut i = 0;
        while i + 16 <= same.len() {
            if &same[i..i + 16] == b"3D/3dmodeX.model" {
                same[i..i + 16].copy_from_slice(b"3D/3dmodel.model");
            }
            i += 1;
        }
        assert_eq!(load(&same, &l).unwrap_err(), OpenError::BrokenZip);
    }

    /// データ記述子つきの ZIP(スライサの出力に多い。ローカルヘッダの大きさは 0)は、整合の検査を通って読める。
    #[test]
    fn archives_with_data_descriptors_still_load() {
        let png = tiny_png(20, 10);
        let entries = [
            entry("3D/3dmodel.model", ROOT_MODEL.as_bytes()),
            entry("3D/Objects/object_1.model", OBJECT_MODEL.as_bytes()),
            entry("Metadata/plate_1.png", &png),
        ];
        let bytes = fixture::zip_stream_of(&entries);
        assert!(!bytes.is_empty());
        let head = bytes.windows(4).position(|w| w == b"PK\x03\x04").unwrap();
        assert_ne!(
            u16::from_le_bytes([bytes[head + 6], bytes[head + 7]]) & 8,
            0,
            "データ記述子のビットが立っている"
        );
        let l = load(&bytes, &Limits::PRODUCTION).unwrap();
        assert_eq!(l.mesh.unwrap().triangles, 2);
        assert_eq!(l.thumbnail.unwrap().width(), 20);
        // 無圧縮でも
        let stored: Vec<Entry<'_>> = entries
            .iter()
            .map(|e| Entry {
                name: e.name,
                data: e.data,
                deflate: false,
            })
            .collect();
        let l = load(&fixture::zip_stream_of(&stored), &Limits::PRODUCTION).unwrap();
        assert_eq!(l.mesh.unwrap().triangles, 2);
    }

    // ---- XML の実体・中断(T6 の再レビュー) ----

    /// 頂点の座標・番号・行列・パスの属性値は、組み込みの実体と数値文字参照を解決してから読む。
    #[test]
    fn attribute_values_resolve_builtin_entities_and_character_references() {
        let l = Limits::PRODUCTION;
        let model = |x: &str, tf: &str| {
            format!(
                r#"<model><resources><object id="1"><mesh><vertices><vertex x="0" y="0" z="0"/><vertex x="{x}" y="0" z="0"/><vertex x="0" y="1" z="0"/></vertices><triangles><triangle v1="&#48;" v2="&#x31;" v3="&#50;"/></triangles></mesh></object></resources><build><item objectid="&#49;" transform="{tf}"/></build></model>"#
            )
        };
        let id = "1 0 0 0 1 0 0 0 1 0 0 0";
        let mesh = load(&only_root(&model("&#49;&#48;", id)), &l)
            .unwrap()
            .mesh
            .unwrap();
        assert_eq!(mesh.bbox.max[0], 10.0);
        // 行列の区切りが文字参照(空白の `&#32;` / `&#x20;`)・数字が文字参照
        let tf = "1&#32;0 0 0&#x20;1 0 0 0 1 &#53; 0 0";
        let mesh = load(&only_root(&model("1", tf)), &l).unwrap().mesh.unwrap();
        assert_eq!(mesh.bbox.min[0], 5.0);
        // `p:path` の `/` を文字参照で
        let root = ROOT_MODEL.replace(
            "/3D/Objects/object_1.model",
            "&#x2F;3D&#x2F;Objects&#x2F;object_1.model",
        );
        let z = zip_of(&[
            entry("3D/3dmodel.model", root.as_bytes()),
            entry("3D/Objects/object_1.model", OBJECT_MODEL.as_bytes()),
        ]);
        assert_eq!(load(&z, &l).unwrap().mesh.unwrap().triangles, 2);
        // `&amp;` を含む名前(`a&b.model`)
        let root = ROOT_MODEL.replace("object_1.model", "a&amp;b.model");
        let z = zip_of(&[
            entry("3D/3dmodel.model", root.as_bytes()),
            entry("3D/Objects/a&b.model", OBJECT_MODEL.as_bytes()),
        ]);
        assert_eq!(load(&z, &l).unwrap().mesh.unwrap().triangles, 2);
        // ほかの実体・壊れた参照・不正な文字・閉じていない参照は読まない
        for bad in ["&foo;", "&#xD800;", "&#;", "&#x110000;", "&amp", "&lt;1"] {
            assert!(
                matches!(
                    mesh_err(&only_root(&model(bad, id)), &l),
                    MeshError::Xml | MeshError::BadValue
                ),
                "{bad}"
            );
        }
        assert_eq!(
            mesh_err(&only_root(&model("&foo;", id)), &l),
            MeshError::Xml
        );
        // 生の長さの上限は、解決する前に見る(`&#49;` を 1000 個 = 5000 バイト > 4096)
        let many = "&#49;".repeat(1000);
        assert_eq!(mesh_err(&only_root(&model(&many, id)), &l), MeshError::Xml);
        // 解決後は短くなる: 生の長さが上限の内(`1.` + `&#48;` × 818 = 4092 バイト → 820 文字)なら読める
        let fits = format!("1.{}", "&#48;".repeat(818));
        assert!(
            load(&only_root(&model(&fits, id)), &l)
                .unwrap()
                .mesh
                .is_ok()
        );
    }

    /// 打ち切りの確認は、要素だけでなく全部のイベント(注釈・文字列など)の数で見る。
    #[test]
    fn cancellation_is_checked_by_every_event_not_only_elements() {
        let l = Limits::PRODUCTION;
        let text = format!("<model>{}</model>", "<!---->".repeat(5000));
        let calls = std::cell::Cell::new(0u32);
        let cancel = || {
            calls.set(calls.get() + 1);
            true
        };
        let r = parse_model(&text, &l, &mut Budget::default(), &cancel);
        assert!(matches!(r, Err(MeshError::Cancelled)), "注釈だけが並ぶ入力");
        assert!(calls.get() >= 1);
        let text = format!("<model>{}</model>", "text<!---->".repeat(3000));
        let r = parse_model(&text, &l, &mut Budget::default(), &|| true);
        assert!(matches!(r, Err(MeshError::Cancelled)), "文字列と注釈");
        // 少ないイベントなら確かめない(毎回は見ない)
        let r = parse_model("<model><a/></model>", &l, &mut Budget::default(), &|| true);
        assert!(r.is_ok());
    }

    // ---- XML のストリーム読み(T6 のレビュー) ----

    fn root_with(body: &str) -> Vec<u8> {
        only_root(&format!(
            r#"<model><resources><object id="1"><mesh><vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/>{body}</vertices><triangles><triangle v1="0" v2="1" v3="2"/></triangles></mesh></object></resources><build><item objectid="1"/></build></model>"#
        ))
    }

    /// 属性の数・値の長さ・入れ子・transform の長さは、読みながら止める。DOM は作らない。
    #[test]
    fn xml_attributes_depth_and_transforms_are_bounded_while_reading() {
        let l = Limits::PRODUCTION;
        // 属性の多い要素(重複の検査は二次時間。数で止める)
        let many: String = (0..100).map(|i| format!(r#" a{i}="1""#)).collect();
        assert_eq!(
            mesh_err(
                &root_with(&format!(r#"<vertex x="1" y="1" z="1"{many}/>"#)),
                &l
            ),
            MeshError::Xml
        );
        let some: String = (0..60).map(|i| format!(r#" a{i}="1""#)).collect();
        assert!(
            load(
                &root_with(&format!(r#"<vertex x="1" y="1" z="1"{some}/>"#)),
                &l
            )
            .unwrap()
            .mesh
            .is_ok()
        );
        // 全体の属性の数
        let few = Limits { xml_attrs: 10, ..l };
        assert_eq!(
            mesh_err(&only_root(&model_with_triangles(5)), &few),
            MeshError::Xml
        );
        // 同じ名前の属性が 2 つ(読む属性)
        assert_eq!(
            mesh_err(&root_with(r#"<vertex x="1" x="2" y="1" z="1"/>"#), &l),
            MeshError::BadValue
        );
        // 巨大な属性値(読む属性)
        let huge = "1".repeat(1_000_000);
        assert_eq!(
            mesh_err(
                &root_with(&format!(r#"<vertex x="{huge}" y="1" z="1"/>"#)),
                &l
            ),
            MeshError::Xml
        );
        // 読まない属性の巨大な値は、読まない
        assert!(
            load(
                &root_with(&format!(r#"<vertex x="1" y="1" z="1" note="{huge}"/>"#)),
                &l
            )
            .unwrap()
            .mesh
            .is_ok()
        );
        // 深い入れ子
        let deep = format!("<model>{}{}</model>", "<a>".repeat(200), "</a>".repeat(200));
        assert_eq!(mesh_err(&only_root(&deep), &l), MeshError::Xml);
        let ok_depth = format!(
            "<model><x>{}{}</x><build><item objectid=\"1\"/></build></model>",
            "<a>".repeat(10),
            "</a>".repeat(10)
        );
        assert_eq!(mesh_err(&only_root(&ok_depth), &l), MeshError::BadReference);
        // 巨大な transform(長さ上限)・13 個・12 個+空白
        let item = |tf: &str| {
            format!(
                r#"<model><resources><object id="1"><mesh><vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/></vertices><triangles><triangle v1="0" v2="1" v3="2"/></triangles></mesh></object></resources><build><item objectid="1" transform="{tf}"/></build></model>"#
            )
        };
        let big = "1 ".repeat(2_000_000);
        assert_eq!(mesh_err(&only_root(&item(&big)), &l), MeshError::Xml);
        let thousand = "1 ".repeat(1000);
        assert_eq!(
            mesh_err(&only_root(&item(&thousand)), &l),
            MeshError::BadValue
        );
        let thirteen = "1 0 0 0 1 0 0 0 1 0 0 0 5";
        assert_eq!(
            mesh_err(&only_root(&item(thirteen)), &l),
            MeshError::BadValue
        );
        let twelve = "  1 0 0 0 1 0 0 0 1 0 0 0   ";
        assert!(load(&only_root(&item(twelve)), &l).unwrap().mesh.is_ok());
        // 閉じタグの名前が合わない・ルートが 2 つ・ルートが model でない
        assert_eq!(
            mesh_err(&only_root("<model><resources></build></model>"), &l),
            MeshError::Xml
        );
        assert_eq!(mesh_err(&only_root("<model/><model/>"), &l), MeshError::Xml);
        assert_eq!(mesh_err(&only_root("<other/>"), &l), MeshError::Xml);
        // 名前空間の接頭辞つきの要素・属性(`p:path`)も、接頭辞を除いた名前で読める
        let ns = r#"<m:model xmlns:m="urn:x"><m:resources><m:object id="1"><m:mesh><m:vertices><m:vertex x="0" y="0" z="0"/><m:vertex x="1" y="0" z="0"/><m:vertex x="0" y="1" z="0"/></m:vertices><m:triangles><m:triangle v1="0" v2="1" v3="2"/></m:triangles></m:mesh></m:object></m:resources><m:build><m:item objectid="1"/></m:build></m:model>"#;
        assert!(load(&only_root(ns), &l).unwrap().mesh.is_ok());
        // 知らない要素の中の vertex・triangle は読まない(深さを問わず名前だけで拾わない)
        let other = r#"<model><metadata><vertices><vertex x="NaN"/></vertices></metadata><resources><object id="1"><mesh><vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/><unknown><vertex x="NaN"/></unknown></vertices><triangles><triangle v1="0" v2="1" v3="2"/></triangles></mesh></object></resources><build><item objectid="1"/></build></model>"#;
        assert_eq!(
            load(&only_root(other), &l).unwrap().mesh.unwrap().triangles,
            1
        );
    }

    /// 読み込み全体の予算: 要素の数(`.model` をまたぐ)・頂点・参照。
    #[test]
    fn the_xml_budgets_cover_the_whole_load() {
        let l = Limits::PRODUCTION;
        let two = standard_3mf(None);
        // ルート 7 要素 + 物体 12 要素 = 19。1 つずつなら 12 と 7 でどちらも収まる上限でも、全体では超える
        let at = |n: u32| Limits { xml_nodes: n, ..l };
        assert!(load(&two, &at(19)).unwrap().mesh.is_ok());
        assert_eq!(mesh_err(&two, &at(18)), MeshError::Xml);
        // 頂点
        let tri = only_root(&model_with_triangles(1));
        let v = |n: usize| Limits { vertices: n, ..l };
        assert!(load(&tri, &v(3)).unwrap().mesh.is_ok());
        assert_eq!(mesh_err(&tri, &v(2)), MeshError::TooMany);
        // 物体・参照(object・component・item。ルートの 3 つ + 物体のファイルの 1 つ)
        let r = |n: usize| Limits { xml_refs: n, ..l };
        assert!(load(&two, &r(4)).unwrap().mesh.is_ok());
        assert_eq!(mesh_err(&two, &r(3)), MeshError::TooMany);
    }

    /// 三角形が参照する頂点だけを変換する: 使わない頂点は、行列をかけてあふれても問題にしない。
    /// 三角形の少ない大きなメッシュを何度参照しても、仕事は三角形の上限で決まる。
    #[test]
    fn only_the_vertices_a_triangle_uses_are_transformed() {
        let l = Limits::PRODUCTION;
        let model = r#"<model><resources>
          <object id="1"><mesh><vertices><vertex x="0" y="0" z="0"/><vertex x="1" y="0" z="0"/><vertex x="0" y="1" z="0"/><vertex x="3e38" y="0" z="0"/></vertices>
          <triangles><triangle v1="0" v2="1" v3="2"/></triangles></mesh></object>
          </resources><build><item objectid="1"/></build></model>"#;
        let mesh = load(&only_root(model), &l).unwrap().mesh.unwrap();
        assert_eq!(mesh.triangles, 1);
        // 使う頂点があふれるなら拒否(従来どおり)
        let used = model.replace(r#"v3="2""#, r#"v3="3""#);
        assert_eq!(mesh_err(&only_root(&used), &l), MeshError::BadValue);
        // 頂点 20000 個・三角形 1 つを 2000 回参照しても、仕事は参照 2000 回 × 三角形 1 つ(頂点は変換しない)
        let verts: String = (0..20_000)
            .map(|_| r#"<vertex x="1" y="2" z="3"/>"#)
            .collect();
        let comps: String = (0..2000).map(|_| r#"<component objectid="1"/>"#).collect();
        let big = format!(
            r#"<model><resources><object id="1"><mesh><vertices>{verts}</vertices><triangles><triangle v1="0" v2="1" v3="2"/></triangles></mesh></object>
            <object id="2"><components>{comps}</components></object></resources><build><item objectid="2"/></build></model>"#
        );
        let t0 = std::time::Instant::now();
        let r = load(&only_root(&big), &l).unwrap().mesh;
        // 面積のない三角形(同じ位置の 3 頂点)だけなので 3D としては空。時間で縛らず、数の上限の内側で終わること
        assert_eq!(r.unwrap_err(), MeshError::Empty);
        assert!(t0.elapsed() < std::time::Duration::from_secs(20));
    }

    /// PNG は、テキスト・ICC のチャンクを無視し、デコーダの確保の予算を超える画像は読まない。
    #[test]
    fn png_decoding_ignores_text_and_respects_the_byte_budget() {
        // 大きなテキストチャンクつき(無視するので、予算が小さくても読める)
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, 16, 16);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            enc.add_ztxt_chunk("note".to_string(), "x".repeat(3_000_000))
                .unwrap();
            enc.add_text_chunk("k".to_string(), "v".repeat(100_000))
                .unwrap();
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&vec![200u8; 16 * 16 * 4]).unwrap();
        }
        let zipped = zip_of(&[entry("Metadata/plate_1.png", &out)]);
        let budget = |n: usize| Limits {
            png_decode_bytes: n,
            ..Limits::PRODUCTION
        };
        let ok = load(&zipped, &budget(64 * 1024))
            .unwrap()
            .thumbnail
            .unwrap();
        assert_eq!((ok.width(), ok.height()), (16, 16));
        // 画像そのもの(16×16×4 = 1024 バイト)が予算を超えるなら読まない
        assert_eq!(
            load(&zipped, &budget(512)).unwrap().thumbnail.unwrap_err(),
            ThumbError::BadPng
        );
        // 色の変換: アルファ 0 の画素は掛け済み(0)になる
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, 2, 1);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&[255, 128, 0, 255, 255, 128, 0, 0])
                .unwrap();
        }
        let zipped = zip_of(&[entry("Metadata/plate_1.png", &out)]);
        let t = load(&zipped, &Limits::PRODUCTION)
            .unwrap()
            .thumbnail
            .unwrap();
        assert_eq!(t.data(), &[255, 128, 0, 255, 0, 0, 0, 0]);
        // グレー・RGB
        for (ct, data, want) in [
            (
                png::ColorType::Grayscale,
                vec![10u8, 20],
                [10u8, 10, 10, 255],
            ),
            (png::ColorType::Rgb, vec![1, 2, 3, 4, 5, 6], [1, 2, 3, 255]),
        ] {
            let mut out = Vec::new();
            {
                let mut enc = png::Encoder::new(&mut out, 2, 1);
                enc.set_color(ct);
                enc.set_depth(png::BitDepth::Eight);
                let mut w = enc.write_header().unwrap();
                w.write_image_data(&data).unwrap();
            }
            let zipped = zip_of(&[entry("Metadata/plate_1.png", &out)]);
            let t = load(&zipped, &Limits::PRODUCTION)
                .unwrap()
                .thumbnail
                .unwrap();
            assert_eq!(&t.data()[..4], &want[..], "{ct:?}");
        }
    }

    /// 長い読み込みの途中でも、打ち切りの印を見てやめる(結果は返さない)。
    #[test]
    fn a_long_load_stops_when_cancelled() {
        use std::cell::Cell;
        let l = Limits::PRODUCTION;
        let bytes = only_root(&model_with_triangles(50_000));
        // 最初から真: 何も読まない
        assert_eq!(
            load_archive_with(Cursor::new(&bytes[..]), bytes.len() as u64, &l, &|| true)
                .unwrap_err(),
            OpenError::Cancelled
        );
        // 途中で真になる: 呼ばれた回数のあとにやめる
        let calls = Cell::new(0u32);
        let cancel = || {
            calls.set(calls.get() + 1);
            calls.get() > 3
        };
        assert_eq!(
            load_archive_with(Cursor::new(&bytes[..]), bytes.len() as u64, &l, &cancel)
                .unwrap_err(),
            OpenError::Cancelled
        );
        // 印が立たなければ最後まで読む
        let never = || false;
        assert!(
            load_archive_with(Cursor::new(&bytes[..]), bytes.len() as u64, &l, &never)
                .unwrap()
                .mesh
                .is_ok()
        );
        // スレッド: 読み込み中に新しい要求が来る・終了すると、やめる印が立つ
        let shared = ModelLink::new_shared();
        let seen = Arc::new(Mutex::new(Vec::<bool>::new()));
        let s2 = shared.clone();
        let seen2 = seen.clone();
        let h = std::thread::spawn(move || {
            run_loader(&s2, |name, cancel| {
                if name == "slow" {
                    let t0 = std::time::Instant::now();
                    while !cancel() {
                        assert!(
                            t0.elapsed() < std::time::Duration::from_secs(10),
                            "印が立たない"
                        );
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                    seen2.lock().unwrap().push(true);
                    return LoadOutcome::Unreadable;
                }
                seen2.lock().unwrap().push(cancel());
                outcome_of(ModelData::new(None, Some(Pixmap::new(2, 2).unwrap())))
            })
        });
        let link = ModelLink {
            shared: shared.clone(),
        };
        link.request(ModelName::new("slow").as_ref());
        std::thread::sleep(std::time::Duration::from_millis(50));
        link.request(ModelName::new("fast").as_ref());
        let t0 = std::time::Instant::now();
        let got = loop {
            if let Some(ModelStatus::Ready(d)) = link.status() {
                break d;
            }
            assert!(t0.elapsed() < std::time::Duration::from_secs(10));
            std::thread::sleep(std::time::Duration::from_millis(2));
        };
        assert!(
            got.is_some(),
            "新しい要求の結果が来る(やめた分の結果ではない)"
        );
        assert_eq!(*seen.lock().unwrap(), [true, false]);
        drop(link);
        h.join().unwrap();
    }

    // ---- 名前 ----

    #[test]
    fn names_follow_the_rules() {
        // 最後の `/` より後ろだけを使う
        assert_eq!(valid_name("a/b/c.gcode"), Some("c.gcode"));
        assert_eq!(
            valid_name("/tmp/Model_(1)+x-y z.gcode.3mf"),
            Some("Model_(1)+x-y z.gcode.3mf")
        );
        assert_eq!(
            valid_name("テスト（１）_ひらがなカタカナ漢字.gcode"),
            Some("テスト（１）_ひらがなカタカナ漢字.gcode")
        );
        for bad in [
            "",
            "a/",
            ".hidden.gcode",
            "a/.b",
            "a..b",
            "..",
            "a\0b",
            "a\\b.gcode",
            "a;b",
            "a$(b)",
            "a\nb",
            "a:b",
            "名前%.gcode",
            "é.gcode",
            "😀.gcode",
        ] {
            assert_eq!(valid_name(bad), None, "{bad:?}");
        }
        assert!(valid_name(&"a".repeat(255)).is_some());
        assert_eq!(valid_name(&"a".repeat(256)), None);
        // 255 バイト(日本語は 1 文字 3 バイト)
        assert!(valid_name(&"あ".repeat(85)).is_some());
        assert_eq!(valid_name(&"あ".repeat(86)), None);
    }

    /// 報告された名前が `.gcode`(や拡張子なし)なら `.gcode` そのものは開かず、`.gcode.3mf` → `.3mf`。
    /// 3MF の名前なら、同じ名前を先に、もう 1 つの 3MF の名前を後に。
    #[test]
    fn candidate_names_never_open_the_gcode_itself() {
        assert_eq!(
            candidate_names("x/foo.gcode"),
            ["foo.gcode.3mf", "foo.3mf"],
            ".gcode は開かない"
        );
        assert_eq!(
            candidate_names("foo.gcode.3mf"),
            ["foo.gcode.3mf", "foo.3mf"]
        );
        assert_eq!(candidate_names("foo.3mf"), ["foo.3mf", "foo.gcode.3mf"]);
        assert_eq!(candidate_names("foo"), ["foo.gcode.3mf", "foo.3mf"]);
        assert_eq!(candidate_names("FOO.GCODE"), ["FOO.gcode.3mf", "FOO.3mf"]);
        assert_eq!(
            candidate_names("Foo.GCODE.3MF"),
            ["Foo.GCODE.3MF", "Foo.gcode.3mf", "Foo.3mf"]
        );
        // 最後の要素だけを使う(`..` は最後の要素に含まれるときだけ断る)
        assert_eq!(
            candidate_names("../etc/passwd"),
            ["passwd.gcode.3mf", "passwd.3mf"]
        );
        for n in ["foo.gcode", "foo", "a.gcode.3mf", "a.3mf"] {
            assert!(
                !candidate_names(n)
                    .iter()
                    .any(|c| c.to_lowercase().ends_with(".gcode")),
                "{n}"
            );
        }
        assert!(candidate_names("a..b").is_empty());
        assert!(candidate_names("").is_empty());
    }

    // ---- ファイル(リンク・FIFO・探す場所) ----

    struct Dir(PathBuf);
    impl Dir {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir()
                .join(format!("miharashi-model3mf-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn dir(&self) -> &str {
            self.0.to_str().unwrap()
        }
        fn path(&self, n: &str) -> PathBuf {
            self.0.join(n)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// AC9: `model_dir` の直下だけを探し、同じ名前、無ければ拡張子を替えた名前を使う。
    #[test]
    fn it_finds_the_file_in_the_directory_by_name_or_by_replacing_the_extension() {
        let d = Dir::new("find");
        let l = Limits::PRODUCTION;
        std::fs::write(d.path("a.gcode.3mf"), standard_3mf(None)).unwrap();
        // 同じ名前
        assert!(load_file(d.dir(), "a.gcode.3mf", &l).unwrap().mesh.is_ok());
        // 拡張子を替えた名前(.gcode → .gcode.3mf)
        assert!(load_file(d.dir(), "a.gcode", &l).unwrap().mesh.is_ok());
        assert!(
            load_file(d.dir(), "/sdcard/a.gcode", &l)
                .unwrap()
                .mesh
                .is_ok()
        );
        std::fs::write(d.path("b.3mf"), standard_3mf(None)).unwrap();
        assert!(load_file(d.dir(), "b.gcode", &l).unwrap().mesh.is_ok());
        // `.gcode`(テキスト)が `.gcode.3mf` と並んでいても、`.gcode` は開かず `.gcode.3mf` を読む(3D が出る)
        std::fs::write(d.path("a.gcode"), b"G28\nG1 X10\n").unwrap();
        assert!(load_file(d.dir(), "a.gcode", &l).unwrap().mesh.is_ok());
        // `.gcode` だけがあって 3MF が無いときは、`.gcode` を ZIP として読まず、見つからない
        std::fs::write(d.path("only.gcode"), b"G28\n").unwrap();
        assert_eq!(
            load_file(d.dir(), "only.gcode", &l).unwrap_err(),
            OpenError::Missing
        );
        // 無い・規則に合わない・空の dir
        assert_eq!(
            load_file(d.dir(), "none.gcode", &l).unwrap_err(),
            OpenError::Missing
        );
        assert!(
            load_file(d.dir(), "../a.gcode.3mf", &l).is_ok(),
            "最後の要素だけを使う"
        );
        assert_eq!(
            load_file(d.dir(), "a..gcode", &l).unwrap_err(),
            OpenError::BadName
        );
        assert_eq!(
            load_file(d.dir(), ".a.gcode", &l).unwrap_err(),
            OpenError::BadName
        );
        assert_eq!(
            load_file("", "a.gcode", &l).unwrap_err(),
            OpenError::BadName
        );
        assert_eq!(
            load_file("/nonexistent-model-dir", "a.gcode", &l).unwrap_err(),
            OpenError::Missing
        );
        // 下の階層は見ない
        std::fs::create_dir_all(d.path("sub")).unwrap();
        std::fs::write(d.path("sub/deep.gcode.3mf"), standard_3mf(None)).unwrap();
        assert_eq!(
            load_file(d.dir(), "deep.gcode", &l).unwrap_err(),
            OpenError::Missing
        );
        assert_eq!(
            load_file(d.dir(), "sub/deep.gcode", &l).unwrap_err(),
            OpenError::Missing
        );
        // ZIP でないファイル
        std::fs::write(d.path("junk.gcode.3mf"), b"junk").unwrap();
        assert_eq!(
            load_file(d.dir(), "junk.gcode", &l).unwrap_err(),
            OpenError::BrokenZip
        );
        // 大きすぎるファイル(fstat の大きさ)は中身を読まずに断る
        let small = Limits {
            file_bytes: 10,
            ..l
        };
        assert_eq!(
            load_file(d.dir(), "a.gcode", &small).unwrap_err(),
            OpenError::TooLarge
        );
    }

    /// AC9: シンボリックリンクと FIFO は開かない(固まらない)。
    #[test]
    fn symlinks_and_fifos_are_not_opened() {
        let d = Dir::new("links");
        let l = Limits::PRODUCTION;
        std::fs::write(d.path("real.gcode.3mf"), standard_3mf(None)).unwrap();
        symlink(d.path("real.gcode.3mf"), d.path("link.gcode.3mf")).unwrap();
        assert_eq!(
            load_file(d.dir(), "link.gcode", &l).unwrap_err(),
            OpenError::Unopenable
        );
        symlink(d.path("nowhere"), d.path("dangling.gcode.3mf")).unwrap();
        assert_eq!(
            load_file(d.dir(), "dangling.gcode.3mf", &l).unwrap_err(),
            OpenError::Unopenable
        );
        // FIFO
        let fifo = d.path("pipe.gcode.3mf");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let dir = d.dir().to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(load_file(&dir, "pipe.gcode", &Limits::PRODUCTION).map(|_| ()));
        });
        let got = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("FIFO で固まった");
        assert_eq!(got, Err(OpenError::Unopenable));
        // ディレクトリ
        std::fs::create_dir_all(d.path("dir.gcode.3mf")).unwrap();
        assert_eq!(
            load_file(d.dir(), "dir.gcode", &l).unwrap_err(),
            OpenError::Unopenable
        );
    }

    // ---- スレッド ----

    fn outcome_of(data: Option<ModelData>) -> LoadOutcome {
        data.map_or(LoadOutcome::Unreadable, LoadOutcome::Model)
    }

    /// 結果が「ファイルが無い」になるまで待つ。
    fn wait_missing(link: &ModelLink) {
        let t0 = std::time::Instant::now();
        loop {
            match link.status() {
                Some(ModelStatus::Missing) => return,
                Some(ModelStatus::Ready(_)) => panic!("「無い」ではなく Ready"),
                _ => {}
            }
            assert!(
                t0.elapsed() < std::time::Duration::from_secs(10),
                "読み込みが終わらない"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn wait_status(link: &ModelLink) -> Option<Arc<ModelData>> {
        let t0 = std::time::Instant::now();
        loop {
            if let Some(ModelStatus::Ready(d)) = link.status() {
                return d;
            }
            assert!(
                t0.elapsed() < std::time::Duration::from_secs(10),
                "読み込みが終わらない"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// スレッドは最新の要求の結果だけを返し、読めないものは `None`(元の案 2)。要求を `None` にすると結果は消える。
    #[test]
    fn the_loader_thread_answers_the_latest_request_only() {
        let d = Dir::new("thread");
        std::fs::write(d.path("a.gcode.3mf"), standard_3mf(Some(&tiny_png(32, 32)))).unwrap();
        std::fs::write(d.path("b.gcode.3mf"), standard_3mf(None)).unwrap();
        let link = ModelLink::spawn(d.dir().to_string()).unwrap();
        assert!(link.status().is_none(), "要求の前");
        link.request(ModelName::new("a.gcode").as_ref());
        let a = wait_status(&link).unwrap();
        assert!(a.has_3d() && a.thumbnail.is_some());
        // 別のファイル: id が変わる
        link.request(ModelName::new("b.gcode").as_ref());
        let b = wait_status(&link).unwrap();
        assert_ne!(a.id, b.id);
        assert!(b.thumbnail.is_none());
        // 読めないファイル(ZIP が壊れている)は Ready(None)
        std::fs::write(d.path("broken.gcode.3mf"), b"not a zip").unwrap();
        link.request(ModelName::new("broken.gcode").as_ref());
        assert!(wait_status(&link).is_none());
        // ファイルが無いときは Missing(読めないのとは分ける)。置かれたあとの新しい要求で読める
        link.request(ModelName::new("late.gcode").as_ref());
        wait_missing(&link);
        std::fs::write(d.path("late.gcode.3mf"), standard_3mf(None)).unwrap();
        link.request(ModelName::new("late.gcode").as_ref());
        assert!(
            wait_status(&link).is_some(),
            "あとから置いたファイルが読める"
        );
        // 要求を取り下げる
        link.request(None);
        assert!(link.status().is_none());
        // 待っている要求は最新の 1 件だけ残る(続けて置くと、最後のものの結果が来る)
        for _ in 0..20 {
            link.request(ModelName::new("a.gcode").as_ref());
        }
        link.request(ModelName::new("b.gcode").as_ref());
        let last = wait_status(&link).unwrap();
        assert!(last.thumbnail.is_none(), "最後の要求(b)の結果");
    }

    /// 読み込みが panic しても、スレッドは続く(その回を「読めない」にする)。
    #[test]
    fn a_panic_in_one_load_does_not_stop_the_thread() {
        let shared = ModelLink::new_shared();
        let s2 = shared.clone();
        let h = std::thread::spawn(move || {
            run_loader(&s2, |name, _cancel| {
                if name == "boom" {
                    panic!("読み込みの panic(試験)");
                }
                outcome_of(ModelData::new(None, Some(Pixmap::new(2, 2).unwrap())))
            })
        });
        let put = |seq: u64, name: &str| {
            let mut st = shared.state.lock().unwrap();
            st.seq = seq;
            st.current = Some(seq);
            st.want = Some((seq, name.to_string()));
            st.done = None;
            st.missing = false;
            drop(st);
            shared.cv.notify_one();
        };
        let wait = || {
            let t0 = std::time::Instant::now();
            loop {
                if let Some((_, d)) = shared.state.lock().unwrap().done.clone() {
                    return d;
                }
                assert!(
                    t0.elapsed() < std::time::Duration::from_secs(10),
                    "結果が来ない"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        put(1, "boom");
        assert!(wait().is_none(), "panic した回は「読めない」");
        put(2, "ok");
        assert!(wait().is_some(), "スレッドは続いて、次の要求を処理する");
        shared.state.lock().unwrap().stop = true;
        shared.cv.notify_all();
        h.join().unwrap();
    }

    /// `ModelLink` を手放すとスレッドは終わる。
    #[test]
    fn dropping_the_link_stops_the_thread() {
        let link = ModelLink::spawn("/nonexistent".to_string()).unwrap();
        let shared = link.shared.clone();
        drop(link);
        let t0 = std::time::Instant::now();
        // スレッドが終わると、共有の持ち主は私たちだけになる
        while Arc::strong_count(&shared) > 1 {
            assert!(
                t0.elapsed() < std::time::Duration::from_secs(10),
                "スレッドが終わらない"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[test]
    fn debug_output_does_not_carry_the_vertices() {
        let data = ModelData::new(
            Some(Mesh {
                vertices: vec![1.5; 18],
                bbox: Bbox::EMPTY,
                triangles: 1,
            }),
            None,
        )
        .unwrap();
        let s = format!("{data:?}");
        assert!(!s.contains("1.5"), "{s}");
    }
}
