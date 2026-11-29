//! .gcode.3mf の読み込み(上限つき)と、読み込みのスレッド(Issue #105 T6、設計は docs/printer/design.md「3D」)。
//!
//! 中身は ZIP で、`3D/3dmodel.model`(`<build><item>` と、メッシュ本体か `<components>` の参照)・
//! `3D/Objects/*.model`(メッシュ)・`Metadata/plate_1.png`(サムネイル)を読む。ファイルは外から来る入力なので、
//! 次の上限で守る(どれも `Limits::PRODUCTION`)。
//!
//! - ファイル名は `job.filename` の最後の要素だけを使い、文字の規則に合うものだけを探す(`candidate_names`)。
//!   `model_dir` の直下だけを見て、`safe_file::open_regular_nofollow`(リンクをたどらない・FIFO で止まらない)で開く
//! - ファイルの大きさ 200 MiB、ZIP の項目の数 1 万(zip crate に渡す前に EOCD の件数で確かめる)
//! - 読むのは無圧縮と deflate だけ。暗号化は読まない。展開後の大きさは**実際に読んだバイト**で数える
//!   (XML の項目 1 つ 64 MiB・合計 256 MiB、PNG 8 MiB。ZIP の見出しの `size` は信用しない)
//! - XML は roxmltree を `allow_dtd: false`・ノード 200 万までで使い、`.model` は 1 つずつパースして、
//!   頂点と三角形を取り出したら Document を捨てる
//! - 参照を展開したあとの三角形は 30 万まで。components の深さは 4 まで、循環は拒否。頂点の番号の範囲外・
//!   非有限の座標や行列も拒否
//! - PNG は IHDR を先に読んで、幅・高さが 2048 以下のときだけデコードし、中央の枠の大きさに縮める
//!
//! 戻り先(設計の表): ファイルが無い・名前が規則に合わない・開けない・ZIP が壊れている・項目の数の上限超え →
//! `OpenError`(元の案 2)。3MF の XML だけ読めない(`Loaded::mesh` が `Err`)ならサムネイル、それも無ければ元の案 2。
//! サムネイルだけ壊れている(`Loaded::thumbnail` が `Err`)なら 3D だけ。
//!
//! 返すエラーは種類だけで、ファイル名・パス・zip や roxmltree のエラー文は含めない。
use crate::safe_file::{self, SafeFileError};
use miharashi_render::Pixmap;
use roxmltree::{Document, Node, ParsingOptions};
use std::collections::HashMap;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, TryLockError};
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
    /// roxmltree のノードの数
    pub xml_nodes: u32,
    /// 参照を展開したあとの三角形の数(読んでいる途中の `<triangle>` の数にも使う)
    pub triangles: usize,
    /// components の深さ
    pub component_depth: usize,
    /// サムネイルの幅・高さ
    pub png_dim: u32,
    /// 参照をたどる回数(展開が爆発しないよう、三角形とは別に数える)
    pub walk_steps: usize,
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

/// 探す名前の順: 同じ名前、無ければ拡張子を `.gcode.3mf` / `.3mf` に替えた名前。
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
    let mut out = vec![name.to_string()];
    for ext in [".gcode.3mf", ".3mf"] {
        let n = format!("{stem}{ext}");
        if !out.contains(&n) && n.len() <= 255 {
            out.push(n);
        }
    }
    out
}

// ---- ファイルを開く ----

/// `model_dir` の直下から `filename` の .gcode.3mf を探して読む。
pub fn load_file(dir: &str, filename: &str, limits: &Limits) -> Result<Loaded, OpenError> {
    let names = candidate_names(filename);
    if names.is_empty() || dir.is_empty() {
        return Err(OpenError::BadName);
    }
    for name in names {
        let path = Path::new(dir).join(&name);
        let Some(path) = path.to_str() else {
            return Err(OpenError::BadName);
        };
        match safe_file::open_regular_nofollow(path) {
            Ok((file, meta)) => return load_archive(BufReader::new(file), meta.len(), limits),
            Err(SafeFileError::Missing) => continue,
            Err(_) => return Err(OpenError::Unopenable),
        }
    }
    Err(OpenError::Missing)
}

/// 読み込みのスレッドが呼ぶ本体。読めたもの(3D かサムネイル)だけを返す。
pub fn load_model(dir: &str, filename: &str, limits: &Limits) -> Option<ModelData> {
    load_file(dir, filename, limits).ok()?.into_data()
}

/// ZIP の本体。`size` は読み手の大きさ(`fstat` の値)。
pub fn load_archive<R: Read + Seek>(
    mut reader: R,
    size: u64,
    limits: &Limits,
) -> Result<Loaded, OpenError> {
    if size > limits.file_bytes {
        return Err(OpenError::TooLarge);
    }
    check_entry_count(&mut reader, size, limits)?;
    reader
        .seek(SeekFrom::Start(0))
        .map_err(|_| OpenError::BrokenZip)?;
    let mut archive = ZipArchive::new(reader).map_err(|_| OpenError::BrokenZip)?;
    if archive.len() > limits.entries {
        return Err(OpenError::TooManyEntries);
    }
    let thumbnail = read_thumbnail(&mut archive, limits);
    let mesh = read_mesh(&mut archive, limits);
    Ok(Loaded { mesh, thumbnail })
}

/// ファイルの末尾の EOCD から項目の数を読んで、zip crate に渡す前に上限を確かめる。ZIP64(件数が 0xFFFF の印・
/// locator がある)は件数が数えられないので上限超えとして扱う。
fn check_entry_count<R: Read + Seek>(
    reader: &mut R,
    size: u64,
    limits: &Limits,
) -> Result<(), OpenError> {
    const EOCD: [u8; 4] = [0x50, 0x4B, 0x05, 0x06];
    const ZIP64_LOCATOR: [u8; 4] = [0x50, 0x4B, 0x06, 0x07];
    // EOCD は 22 バイト + 末尾のコメント(最大 65535 バイト)。locator(20 バイト)も含める
    let tail_len = size.min(22 + 65_535 + 20);
    let tail_len_usize = usize::try_from(tail_len).map_err(|_| OpenError::BrokenZip)?;
    reader
        .seek(SeekFrom::Start(size - tail_len))
        .map_err(|_| OpenError::BrokenZip)?;
    let mut tail = vec![0u8; tail_len_usize];
    reader
        .read_exact(&mut tail)
        .map_err(|_| OpenError::BrokenZip)?;
    let pos = tail
        .windows(4)
        .rposition(|w| w == EOCD)
        .filter(|p| p + 22 <= tail.len())
        .ok_or(OpenError::BrokenZip)?;
    if pos >= 20 && tail.get(pos - 20..pos - 16) == Some(&ZIP64_LOCATOR[..]) {
        return Err(OpenError::TooManyEntries);
    }
    let count = tail
        .get(pos + 10..pos + 12)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .ok_or(OpenError::BrokenZip)?;
    if count == u16::MAX || usize::from(count) > limits.entries {
        return Err(OpenError::TooManyEntries);
    }
    Ok(())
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
    let pixmap = Pixmap::decode_png(png).map_err(|_| ThumbError::BadPng)?;
    Ok(fit_within(pixmap, THUMB_FIT))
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

    fn parse(s: &str) -> Result<Self, MeshError> {
        let v: Vec<f64> = s
            .split_whitespace()
            .map(|n| n.parse::<f64>().ok().filter(|x| x.is_finite()))
            .collect::<Option<_>>()
            .ok_or(MeshError::BadValue)?;
        let [a, b, c, d, e, f, g, h, i, x, y, z] = v[..] else {
            return Err(MeshError::BadValue);
        };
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

fn local_attr<'a>(n: &Node<'a, '_>, name: &str) -> Option<&'a str> {
    n.attributes().find(|a| a.name() == name).map(|a| a.value())
}

fn attr_f32(n: &Node<'_, '_>, name: &str) -> Result<f32, MeshError> {
    local_attr(n, name)
        .and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .ok_or(MeshError::BadValue)
}

fn attr_u32(n: &Node<'_, '_>, name: &str) -> Result<u32, MeshError> {
    local_attr(n, name)
        .and_then(|s| s.trim().parse::<u32>().ok())
        .ok_or(MeshError::BadValue)
}

fn attr_transform(n: &Node<'_, '_>) -> Result<Affine, MeshError> {
    match local_attr(n, "transform") {
        Some(s) => Affine::parse(s),
        None => Ok(Affine::IDENTITY),
    }
}

fn elements<'a, 'i>(n: Node<'a, 'i>, name: &'static str) -> impl Iterator<Item = Node<'a, 'i>> {
    n.children()
        .filter(move |c| c.is_element() && c.tag_name().name() == name)
}

/// `.model` 1 つ分の XML を読む。`raw_tris` は読んだ `<triangle>` の合計(上限を超えたら途中でも打ち切る)。
fn parse_model(
    text: &str,
    limits: &Limits,
    raw_tris: &mut usize,
) -> Result<ParsedModel, MeshError> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let doc = Document::parse_with_options(
        text,
        ParsingOptions {
            allow_dtd: false,
            nodes_limit: limits.xml_nodes,
        },
    )
    .map_err(|_| MeshError::Xml)?;
    let root = doc.root_element();
    if root.tag_name().name() != "model" {
        return Err(MeshError::Xml);
    }
    let mut out = ParsedModel::default();
    for res in elements(root, "resources") {
        for obj in elements(res, "object") {
            let id = attr_u32(&obj, "id")?;
            if let Some(mesh) = elements(obj, "mesh").next() {
                out.objects
                    .insert(id, Object::Mesh(parse_mesh(mesh, limits, raw_tris)?));
            } else if let Some(comps) = elements(obj, "components").next() {
                let list = elements(comps, "component")
                    .map(|c| {
                        Ok(Component {
                            id: attr_u32(&c, "objectid")?,
                            path: local_attr(&c, "path").map(str::to_string),
                            tf: attr_transform(&c)?,
                        })
                    })
                    .collect::<Result<Vec<_>, MeshError>>()?;
                out.objects.insert(id, Object::Components(list));
            }
        }
    }
    for build in elements(root, "build") {
        for item in elements(build, "item") {
            out.items.push(Item {
                id: attr_u32(&item, "objectid")?,
                path: local_attr(&item, "path").map(str::to_string),
                tf: attr_transform(&item)?,
            });
        }
    }
    Ok(out)
}

fn parse_mesh(
    mesh: Node<'_, '_>,
    limits: &Limits,
    raw_tris: &mut usize,
) -> Result<RawMesh, MeshError> {
    let mut pos = Vec::new();
    let mut tris = Vec::new();
    for vs in elements(mesh, "vertices") {
        for v in elements(vs, "vertex") {
            pos.push([attr_f32(&v, "x")?, attr_f32(&v, "y")?, attr_f32(&v, "z")?]);
        }
    }
    for ts in elements(mesh, "triangles") {
        for t in elements(ts, "triangle") {
            *raw_tris += 1;
            if *raw_tris > limits.triangles {
                return Err(MeshError::TooMany);
            }
            tris.push([
                attr_u32(&t, "v1")?,
                attr_u32(&t, "v2")?,
                attr_u32(&t, "v3")?,
            ]);
        }
    }
    let n = pos.len();
    if tris.iter().any(|t| {
        t.iter()
            .any(|&i| usize::try_from(i).map_or(true, |i| i >= n))
    }) {
        return Err(MeshError::BadValue);
    }
    Ok(RawMesh { pos, tris })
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
    xml_left: usize,
    raw_tris: usize,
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
        let parsed = Rc::new(parse_model(text, self.limits, &mut self.raw_tris)?);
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

    /// メッシュ 1 つを `tf` で置いて、三角形ごとの頂点(位置 + 面の法線)を足す。
    fn emit(&mut self, mesh: &RawMesh, tf: &Affine) -> Result<(), MeshError> {
        let total = self
            .triangles
            .checked_add(mesh.tris.len())
            .ok_or(MeshError::TooMany)?;
        if total > self.limits.triangles {
            return Err(MeshError::TooMany);
        }
        let placed: Vec<[f64; 3]> = mesh
            .pos
            .iter()
            .map(|p| tf.apply([f64::from(p[0]), f64::from(p[1]), f64::from(p[2])]))
            .collect();
        if placed
            .iter()
            .flatten()
            .any(|v| !v.is_finite() || v.abs() > 1e12)
        {
            return Err(MeshError::BadValue);
        }
        let mirrored = tf.det() < 0.0;
        for t in &mesh.tris {
            let at = |k: usize| {
                placed
                    .get(t[k] as usize)
                    .copied()
                    .ok_or(MeshError::BadValue)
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
) -> Result<Mesh, MeshError> {
    let mut b = Builder {
        archive,
        limits,
        xml_left: limits.xml_total_bytes,
        raw_tris: 0,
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
}

#[derive(Default)]
struct LinkState {
    /// 待っている要求(最新の 1 件だけ)
    want: Option<(u64, String)>,
    /// 最新の要求の通し番号。要求が無い(ジョブが無い)ときは `None`
    current: Option<u64>,
    seq: u64,
    done: Option<(u64, Option<Arc<ModelData>>)>,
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
                run_loader(&thread_shared, |name| {
                    load_model(&dir, name, &Limits::PRODUCTION)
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
    pub fn request(&self, filename: Option<&str>) {
        let mut st = self.lock();
        match filename {
            Some(name) => {
                st.seq += 1;
                let seq = st.seq;
                st.current = Some(seq);
                st.want = Some((seq, name.to_string()));
                st.done = None;
                self.shared.cv.notify_one();
            }
            None => {
                st.current = None;
                st.want = None;
                st.done = None;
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

fn run_loader(shared: &LinkShared, load: impl Fn(&str) -> Option<ModelData>) {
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
        let data = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| load(&name)))
            .ok()
            .flatten()
            .map(Arc::new);
        let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.current == Some(seq) {
            st.done = Some((seq, data));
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

    #[test]
    fn candidate_names_try_the_same_name_then_the_3mf_extensions() {
        assert_eq!(
            candidate_names("x/foo.gcode"),
            ["foo.gcode", "foo.gcode.3mf", "foo.3mf"]
        );
        assert_eq!(
            candidate_names("foo.gcode.3mf"),
            ["foo.gcode.3mf", "foo.3mf"]
        );
        assert_eq!(candidate_names("foo.3mf"), ["foo.3mf", "foo.gcode.3mf"]);
        assert_eq!(candidate_names("foo"), ["foo", "foo.gcode.3mf", "foo.3mf"]);
        assert_eq!(
            candidate_names("FOO.GCODE"),
            ["FOO.GCODE", "FOO.gcode.3mf", "FOO.3mf"]
        );
        // 最後の要素だけを使う(`..` は最後の要素に含まれるときだけ断る)
        assert_eq!(
            candidate_names("../etc/passwd"),
            ["passwd", "passwd.gcode.3mf", "passwd.3mf"]
        );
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
        link.request(Some("a.gcode"));
        let a = wait_status(&link).unwrap();
        assert!(a.has_3d() && a.thumbnail.is_some());
        // 別のファイル: id が変わる
        link.request(Some("b.gcode"));
        let b = wait_status(&link).unwrap();
        assert_ne!(a.id, b.id);
        assert!(b.thumbnail.is_none());
        // 読めないファイルは Ready(None)
        link.request(Some("missing.gcode"));
        assert!(wait_status(&link).is_none());
        // 要求を取り下げる
        link.request(None);
        assert!(link.status().is_none());
        // 待っている要求は最新の 1 件だけ残る(続けて置くと、最後のものの結果が来る)
        for _ in 0..20 {
            link.request(Some("a.gcode"));
        }
        link.request(Some("b.gcode"));
        let last = wait_status(&link).unwrap();
        assert!(last.thumbnail.is_none(), "最後の要求(b)の結果");
    }

    /// 読み込みが panic しても、スレッドは続く(その回を「読めない」にする)。
    #[test]
    fn a_panic_in_one_load_does_not_stop_the_thread() {
        let shared = ModelLink::new_shared();
        let s2 = shared.clone();
        let h = std::thread::spawn(move || {
            run_loader(&s2, |name| {
                if name == "boom" {
                    panic!("読み込みの panic(試験)");
                }
                ModelData::new(None, Some(Pixmap::new(2, 2).unwrap()))
            })
        });
        let put = |seq: u64, name: &str| {
            let mut st = shared.state.lock().unwrap();
            st.seq = seq;
            st.current = Some(seq);
            st.want = Some((seq, name.to_string()));
            st.done = None;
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
