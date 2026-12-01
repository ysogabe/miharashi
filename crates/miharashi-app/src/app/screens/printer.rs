//! 3D プリンタの印刷状況の画面(`printer`。Issue #105、設計は docs/printer/design.md「画面(`PrinterScreen`)」)。
//!
//! 3 カラムの描画は `miharashi_render::printer`、取得した状態から描画用の値を作る部分は `printer::view`。
//! この画面が持つのは、(1) 出すものが無いか(自動巡回の `skip_if_empty`)、(2) 中央の候補の選び方、
//! (3) エラーのカードを畳んだ発生番号、(4) 1 秒ごとの描き直し、だけ。
//!
//! 中央の候補(`CenterMode`)は `candidates()` の 1 か所で作り、描画・`5` キー・ラベル・`page()` が共有する。
//! `Model`(3D かサムネイル)は T6、`Camera`(カメラの映像)は T7。
//!
//! 3D(T6): `[printer] model_dir` があれば `printer-model` スレッドに、いまのジョブのファイル名を要求する
//! (`sync_model`)。読めた 3D かサムネイルがあって印刷中なら、候補に `Model` が出る。`render_composite` は、いつも
//! 下地(サムネイルか枠だけ)を描いた Canvas を `base` にして、3D が出せるときだけ `Composite::Gl` で中央の枠に
//! 重ねる(`PrinterModelScene` は枠の背景で塗ってから描くので、下地のサムネイルは GL が失敗したときだけ見える)。
//! CPU の経路(`render`)は下地だけ。エラーのカードを開いている間は `Composite::Gl` を返さない(カードが 3D に
//! 隠れない)。見えていない・覆われている・消灯中は回転を止める(`scene_animating`)。
//!
//! `5` キーの優先順: (1) 全画面のアラートが見えていれば、どのキーも閉じる(`ScreenManager` の今の動き。この画面には
//! 届かない)、(2) 画面の中のエラーのカードを開いていれば畳む(ラベル「たたむ」)、(3) 候補が 2 つ以上なら次の候補へ
//! (ラベル「切替」)、(4) それ以外はラベルなし・何もしない。畳むのは確かめられたエラーの発生番号ごとで、
//! 新しい発生番号で開き直す。
//!
//! 描画の値は 1 秒ごと(と、状態・キーで変わったとき)に作り直し、前に描いたものと違うときだけ再描画を求める。
use super::printer_model::{DEFAULT_COLOR, PrinterModelScene, SceneInput, wrap_secs};
use crate::printer::camera::{CameraShared, FRAME_EVERY};
use crate::printer::model3mf::{ModelData, ModelLink, ModelName, ModelStatus};
use crate::printer::view::{Clock, clock_text, shown_error, view_of};
use crate::printer::{Link, PrinterSnapshot};
use crate::screen::{
    Composite, GlComposite, GlScene, KeyLabels, Outcome, Region, RenderContext, Screen,
    ScreenAction, ScreenId, Top, World,
};
use miharashi_glscene::ObjectCount;
use miharashi_render::Pixmap;
use miharashi_render::printer::{
    CenterView, FrameContent, FrameView, PrinterView, layout, printer_screen,
};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 描画の値を作り直す間隔(数字と時計)。
const REBUILD: Duration = Duration::from_secs(1);
/// 3MF が「ファイルが無い」だったとき、同じジョブの間、同じ名前で要求し直す間隔(ジョブの途中に置かれたファイルを拾う)
const MODEL_RETRY: Duration = Duration::from_secs(30);

/// 3D が動いている間の描画の間隔(10 fps)。
const MODEL_FRAME: Duration = Duration::from_millis(100);

/// カメラの映像が動いている間の描画の間隔(5 fps)。
const CAMERA_FRAME: Duration = FRAME_EVERY;

/// カメラの映像が最初の 1 枚を待っている間に枠へ出す文言。
const CAMERA_CONNECTING: &str = "カメラに接続しています";

/// 中央の表示。候補の並びは `Camera` → `Model` → `Plain`(前のものが既定)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CenterMode {
    /// カメラの映像(T7)
    Camera,
    /// 3D かサムネイル(T6)
    Model,
    /// ジョブ名のカード・温度・グラフ(いつも出せる)
    Plain,
}

impl CenterMode {
    /// 並びの順(`next_after` が使う)。
    fn rank(self) -> u8 {
        match self {
            Self::Camera => 0,
            Self::Model => 1,
            Self::Plain => 2,
        }
    }

    /// 操作パネルの `page()` に出す名前(ほかの画面と同じ大文字。manager が小文字にして `page=` に出す)。
    fn page_name(self) -> &'static str {
        match self {
            Self::Camera => "CAMERA",
            Self::Model => "MODEL",
            Self::Plain => "PLAIN",
        }
    }

    /// 状態ログの `printer_center` に出す名前。
    fn name(self) -> &'static str {
        match self {
            Self::Camera => "camera",
            Self::Model => "model",
            Self::Plain => "plain",
        }
    }
}

/// 中央の候補。カメラと 3D は印刷中のときだけ(出せるかは呼び出し側が渡す)。`Plain` はいつも。
fn candidate_list(printing: bool, camera_ok: bool, model_ok: bool) -> Vec<CenterMode> {
    let mut v = Vec::with_capacity(3);
    if printing && camera_ok {
        v.push(CenterMode::Camera);
    }
    if printing && model_ok {
        v.push(CenterMode::Model);
    }
    v.push(CenterMode::Plain);
    v
}

/// `cur` の次の候補(並びの順で後ろにあるもの。無ければ先頭)。`cur` が候補に無くても使える。
fn next_after(cur: CenterMode, cands: &[CenterMode]) -> CenterMode {
    cands
        .iter()
        .copied()
        .find(|m| m.rank() > cur.rank())
        .or_else(|| cands.first().copied())
        .unwrap_or(CenterMode::Plain)
}

/// 中央の選び方。手で選んでいなければ、いつも先頭の候補(前の候補が戻ってきたらそちらへ戻る)。
/// 手で選んだら、そのジョブの間は守り、選んだものが候補から消えたときだけ次の候補へ移る。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CenterChoice {
    shown: CenterMode,
    manual: bool,
}

impl CenterChoice {
    fn new() -> Self {
        Self {
            shown: CenterMode::Plain,
            manual: false,
        }
    }

    /// 候補が変わったあとの整え。
    fn settle(&mut self, cands: &[CenterMode]) {
        if self.manual {
            if !cands.contains(&self.shown) {
                self.shown = next_after(self.shown, cands);
            }
        } else {
            self.shown = cands.first().copied().unwrap_or(CenterMode::Plain);
        }
    }

    /// `5` キー: 次の候補へ(手の選択)。
    fn advance(&mut self, cands: &[CenterMode]) {
        self.shown = next_after(self.shown, cands);
        self.manual = true;
    }

    /// ジョブが替わった・終わった: 手の選択を捨てる。
    fn release(&mut self) {
        self.manual = false;
    }
}

/// 同じジョブか見分ける値(ファイル名と task_id)。
type JobKey = (Option<String>, Option<i64>);

/// 前の値と今の値が同じジョブか。両方に値がある項目が食い違うときだけ別のジョブとみなす
/// (報告に項目が欠けただけでは、手の選択を解かない)。
fn same_job(prev: &JobKey, now: &JobKey) -> bool {
    fn agree<T: PartialEq>(a: &Option<T>, b: &Option<T>) -> bool {
        match (a, b) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
    }
    agree(&prev.0, &now.0) && agree(&prev.1, &now.1)
}

/// 欠けた項目を、直近の値で埋める(次の照合で、欠けた項目が戻ってきたときに食い違いを見つけるため)。
fn merge_job(prev: &JobKey, now: &JobKey) -> JobKey {
    (now.0.clone().or_else(|| prev.0.clone()), now.1.or(prev.1))
}

/// その周期の状態から決めたもの。
#[derive(Debug, Clone, PartialEq, Default)]
struct Derived {
    /// 出すものが無い(状態の表の `is_empty()` の列): 印刷中でも、確かめられたエラー中でもない
    empty: bool,
    /// 印刷中(`Online` で STALE でなく、終わっていないジョブがある)
    printing: bool,
    /// 画面の中に出すエラーの (発生番号, 確かめられているか)
    error: Option<(u64, bool)>,
    /// STALE(`Online` のまま最後の `info` から `stale_secs`)で、終わっていないジョブがある。印刷中ではないが、
    /// 直前に出していた 3D は、サムネイルで止めて残す(設計の表)。巡回の判定(`empty`)には関わらない
    stale_job: bool,
    /// 今のジョブ(終わっていないもの)。切断・STALE でも、状態にジョブが残っている間は同じ値のまま
    /// (手の選択を守るかの判定に使う。候補を出せるか(`printing`)とは別)
    job: Option<JobKey>,
    /// 今のジョブの、ローカルのファイルの照合専用の名前(`Job::model_name`。`Debug` は伏せる)。3D の検索にだけ使う
    model: Option<ModelName>,
    /// 状態ログの `printer_link`(種類だけ。宛先や受けた値は入れない)
    link: String,
    /// 最初の `info` を待っている表示に使う(つながったが購読は済んだ)
    subscribed: bool,
    /// ジョブが一時停止している
    paused: bool,
    /// プリンタがカメラありと報告した(`peripherie.camera == 1`)
    camera_present: bool,
}

fn derive(snap: Option<&PrinterSnapshot>, now: Instant, stale_secs: u64) -> Derived {
    let Some(s) = snap else {
        return Derived {
            empty: true,
            link: "none".to_string(),
            ..Derived::default()
        };
    };
    let printing = s.is_printing(now, stale_secs);
    let unfinished = s.state.job.as_ref().filter(|j| j.end.is_none());
    let error = shown_error(s, now, stale_secs).map(|(e, confirmed)| (e.occurrence, confirmed));
    let confirmed = error.is_some_and(|(_, c)| c);
    let link = match &s.link {
        Link::Connecting => "connecting".to_string(),
        Link::Online if s.is_stale(now, stale_secs) => "stale".to_string(),
        Link::Online => "online".to_string(),
        Link::Offline { reason, .. } => format!("offline:{}", reason.as_str()),
    };
    Derived {
        empty: !(printing || confirmed),
        printing,
        stale_job: unfinished.is_some() && s.is_stale(now, stale_secs),
        error,
        job: unfinished.map(|j| (j.filename.clone(), j.task_id)),
        model: unfinished.and_then(|j| j.model_name.clone()),
        link,
        subscribed: s.subscribed,
        paused: s.state.job.as_ref().is_some_and(|j| j.paused),
        camera_present: s.camera_present,
    }
}

/// 最後に描画の値を作ったときの条件(これが変わるか 1 秒たつと作り直す)。
/// `state` は鮮度・リンクの状態・エラーの開閉・ジョブの替わり・一時停止など、すぐ知らせる変化だけを持つ
/// (受信数や数字の増減は入れない。それは 1 秒の間隔でまとめて拾う)。
#[derive(Debug, Clone, PartialEq)]
struct BuiltFor {
    at: Instant,
    state: Derived,
    shown: CenterMode,
    cands: Vec<CenterMode>,
    folded_occ: Option<u64>,
    /// 中央に出すモデル(読み込みが届いたら作り直す)
    model_id: Option<u64>,
    /// 映像の最新のフレームの番号(新しい 1 枚が届いたら、1 秒を待たずに作り直す)
    camera_gen: Option<u64>,
    /// 3D の GL が使えなくなった(中身が変わる)
    released: bool,
    /// GL の経路か CPU の経路か(下地の中身が変わる)
    gl_path: bool,
    /// アラート・メニューで覆われている(覆われている間は GL を出さないので、空の 3D の枠を出さない)
    covered: bool,
}

pub struct PrinterScreen {
    /// `[printer] stale_secs`
    stale_secs: u64,
    visible: bool,
    display_on: bool,
    /// 直近の tick の時刻。描画はこれで経過時間を決める(実時計を直接読まない)
    last_now: Instant,
    state: Derived,
    choice: CenterChoice,
    /// 手の選択を守っているジョブ(替われば手の選択を捨てる)
    job_key: Option<JobKey>,
    /// `printer-model` スレッドとの窓口(`[printer] model_dir` があるときだけ)
    model_link: Option<ModelLink>,
    /// 最後に要求したファイル名(替われば要求し直す)。照合専用の名前で、表示には出さない
    requested: Option<ModelName>,
    /// 「ファイルが無い」の結果を受けて、次に要求し直す時刻(`MODEL_RETRY` あと)。読めた・読めなかった・要求し直した・
    /// ジョブが替わったら `None`
    model_retry_at: Option<Instant>,
    /// 読めたモデル(いまのジョブの分)
    model: Option<Arc<ModelData>>,
    /// カメラが使える(`camera = "auto"` で `video` 付き、`camera_present`、30 秒の失敗の待ちでない)。
    /// `camera` を持つときは `observe` が毎周期決める(試験は、持たないときに直接立てる)
    camera_ok: bool,
    /// カメラの共有値(希望を置く・最新のフレームを読む)。`camera = "auto"` で `video` 付きのビルドだけ
    camera: Option<CameraShared>,
    /// 中央に出している映像の最新の 1 枚と、その番号(`Camera` を出している間だけ持つ)
    camera_frame: Option<Arc<Pixmap>>,
    camera_gen: u64,
    /// ScreenManager が渡す、3D を GL で出せるか(`Screen::set_gl_ok`)。GL が使えない・この画面の 3D が失敗した
    /// ときは偽。最初から偽に倒してある(CPU で起動したとき、`Model` の候補が一瞬も立たない)
    gl_ok: bool,
    /// アラート・メニューで覆われている(`set_presentation`)
    covered: bool,
    /// 今の候補(`tick` で作り直す)
    cands: Vec<CenterMode>,
    /// エラーのカードを畳んだ発生番号。新しい発生番号が来れば開き直す(つなぎ直しで同じ番号が戻れば畳んだまま)
    folded_occ: Option<u64>,
    /// 最後に作った描画の値と、そのときの条件
    view: Option<PrinterView>,
    built: Option<BuiltFor>,
    /// `view` を作ったときの (GL が外れた印, 覆われているか)。描く前に今と比べて、変わっていれば作り直す
    view_for: (bool, bool),
    /// 最後に描いた値
    drawn: Option<PrinterView>,
    /// 3D の場面と、GL のオブジェクトの数え(`gl_live_objects`)、`release` された印
    scene: PrinterModelScene,
    count: Rc<ObjectCount>,
    released: Rc<Cell<bool>>,
    /// 場面の `draw` が成功した回数
    draws: Rc<Cell<u64>>,
    /// 直近の `render_composite` が `Composite::Gl` を返した時点の `draws`
    draws_at_return: u64,
    /// 回転の時間は、見えていて点灯中で覆われていない間だけ進める
    active: Duration,
    active_at: Option<Instant>,
    running: bool,
    /// 直近の描画が GL の経路(`render_composite`)か。変わると下地を描き直す
    gl_path: bool,
    /// 直近の `render_composite` が `Composite::Gl` を返した(下地の Canvas を manager が書き換えていない)
    last_gl: bool,
}

impl PrinterScreen {
    pub fn new(stale_secs: u64) -> Self {
        let count = Rc::new(ObjectCount::default());
        let released = Rc::new(Cell::new(false));
        let draws = Rc::new(Cell::new(0));
        Self {
            stale_secs,
            visible: false,
            display_on: true,
            last_now: Instant::now(),
            // 最初は未取得と同じ(`is_empty()` = true)。World を読む前に巡回の最初の選択がこれを見る
            state: Derived {
                empty: true,
                link: "none".to_string(),
                ..Derived::default()
            },
            choice: CenterChoice::new(),
            job_key: None,
            model_link: None,
            requested: None,
            model_retry_at: None,
            model: None,
            camera_ok: false,
            camera: None,
            camera_frame: None,
            camera_gen: 0,
            gl_ok: false,
            covered: false,
            cands: vec![CenterMode::Plain],
            folded_occ: None,
            view: None,
            built: None,
            view_for: (false, false),
            drawn: None,
            scene: PrinterModelScene::new(count.clone(), released.clone(), draws.clone()),
            count,
            released,
            draws,
            draws_at_return: 0,
            active: Duration::ZERO,
            active_at: None,
            running: false,
            gl_path: false,
            last_gl: false,
        }
    }

    /// `[printer] model_dir` の 3D を読む(空なら読まない)。スレッドを起こせなければ読まない。
    pub fn with_model_dir(mut self, dir: &str) -> Self {
        if !dir.is_empty() {
            self.model_link = ModelLink::spawn(dir.to_string());
        }
        self
    }

    /// カメラ(映像の希望と最新のフレームの共有値)をつなぐ。`camera = "auto"` で `video` 付きのビルドのときだけ渡す。
    pub fn with_camera(mut self, camera: CameraShared) -> Self {
        self.camera = Some(camera);
        self
    }

    /// 試験用: スレッドなしの窓口を渡す。
    #[cfg(test)]
    pub fn with_model_link(mut self, link: ModelLink) -> Self {
        self.model_link = Some(link);
        self
    }

    /// 試験用: 前に返した `Composite::Gl` が描かれたことにする(場面の `draw` の成功の代わり)。
    #[cfg(test)]
    pub fn mark_drawn(&self) {
        self.draws.set(self.draws.get() + 1);
    }

    /// 試験用: 場面が持っている入力(古いモデルを持ち続けないことの確認)。
    #[cfg(test)]
    pub fn scene_has_input(&self) -> bool {
        self.scene.has_input()
    }

    /// 試験用: GL が使えなくなった印(`release` が立てる)。
    #[cfg(test)]
    pub fn released_flag(&self) -> Rc<Cell<bool>> {
        self.released.clone()
    }

    /// 3D を GL で出せる(GL が使えて、この画面の 3D が失敗していない)。
    fn gl_usable(&self) -> bool {
        self.gl_ok && !self.released.get()
    }

    /// サムネイルが読めている(GL が無くても出せる)。
    fn thumbnail_ok(&self) -> bool {
        self.model.as_ref().is_some_and(|m| m.thumbnail.is_some())
    }

    /// 3D かサムネイルが読めている。3D だけ(サムネイルなし)のモデルは、GL が使えない(CPU で起動した・失敗した)
    /// ときは出せないので、候補に残さない(Plain の絵に `MODEL` と「切替」が付かない)。
    fn model_ok(&self) -> bool {
        self.model
            .as_ref()
            .is_some_and(|m| m.thumbnail.is_some() || (m.has_3d() && self.gl_usable()))
    }

    /// いまのジョブのファイル名を、読み込みのスレッドに要求する。ジョブが替わったら前のモデルを捨てる。
    /// 結果が「ファイルが無い」なら、同じジョブの間 `MODEL_RETRY` ごとに同じ名前で要求し直す(印刷が始まってから
    /// `model_dir` に置かれたファイルを拾う)。読めた・壊れていたファイルは読み直さない。見えていない・消灯中でも続ける
    /// (`open` が 30 秒に 1 回)
    fn sync_model(&mut self, job_name: Option<&ModelName>, now: Instant) {
        let Some(link) = &self.model_link else {
            return;
        };
        if job_name != self.requested.as_ref() {
            link.request(job_name);
            self.requested = job_name.cloned();
            self.model_retry_at = None;
            self.model = None;
        }
        if self.requested.is_some() {
            match link.status() {
                Some(ModelStatus::Ready(data)) => {
                    self.model = data;
                    self.model_retry_at = None;
                }
                Some(ModelStatus::Loading) => self.model = None,
                Some(ModelStatus::Missing) => {
                    self.model = None;
                    match self.model_retry_at {
                        None => self.model_retry_at = Some(now + MODEL_RETRY),
                        Some(at) if now >= at => {
                            link.request(self.requested.as_ref());
                            self.model_retry_at = None;
                        }
                        Some(_) => {}
                    }
                }
                None => {}
            }
        }
    }

    /// 3D を GL で出す: `Model` を出していて、印刷中で、3D が読めていて、GL が使えて、エラーのカードを開いていない。
    fn gl_wanted(&self) -> bool {
        self.choice.shown == CenterMode::Model
            && self.state.printing
            && self.gl_usable()
            && self.model.as_ref().is_some_and(|m| m.has_3d())
            && self.open_card().is_none()
    }

    /// 回転の時間を `now` まで進める(動いている間だけ。止まっていた間の分は復帰でまとめて進めない)。
    fn advance(&mut self, now: Instant) {
        if self.running
            && let Some(last) = self.active_at
        {
            self.active += now.saturating_duration_since(last);
        }
        self.active_at = Some(now);
    }

    /// GL の経路か CPU の経路かが変わったら、下地を作り直す。
    fn set_path(&mut self, gl: bool) {
        if self.gl_path != gl {
            self.gl_path = gl;
            self.rebuild_now();
        }
    }

    /// 中央の表示。`Model` を出していて、印刷中(か STALE でサムネイルで止めている)で、読めたものがあるときだけ枠にする。
    fn center_view(&self) -> CenterView {
        let live = self.state.printing;
        // カメラ: 映像の枠(最初の 1 枚が届くまでは接続中の文言)。映像は下地に描くので、エラーのカードは上になる
        if self.choice.shown == CenterMode::Camera && live {
            return CenterView::Framed(FrameView {
                label: "カメラ".to_string(),
                content: match &self.camera_frame {
                    Some(f) => FrameContent::Image(f.clone()),
                    None => FrameContent::Message(CAMERA_CONNECTING.to_string()),
                },
            });
        }
        if self.choice.shown != CenterMode::Model || !(live || self.state.stale_job) {
            return CenterView::Plain;
        }
        let Some(m) = &self.model else {
            return CenterView::Plain;
        };
        // 3D が動いているのは、印刷中で GL が使えるときだけ(STALE ではサムネイルで止める)
        let three_d = live && m.has_3d() && self.gl_usable();
        match &m.thumbnail {
            Some(t) => CenterView::Framed(FrameView {
                label: if three_d { "3D" } else { "サムネイル" }.to_string(),
                content: FrameContent::Image(t.clone()),
            }),
            // サムネイルが無い 3D は、GL の経路で、覆われていないときだけ枠(中身は GL が描く)。CPU の経路・
            // 覆われている間は、GL が描かないので空の枠を残さない(元の案 2)
            // エラーのカードを開いている間も GL は描かないので、枠を残さず通常の表示に戻す
            None if three_d && self.gl_path && !self.covered && self.open_card().is_none() => {
                CenterView::Framed(FrameView {
                    label: "3D".to_string(),
                    content: FrameContent::Message(String::new()),
                })
            }
            None => CenterView::Plain,
        }
    }

    /// 中央の候補(描画・`5` キー・ラベル・`page()` が共有する)。STALE(`Online` のまま最後の `info` から時間がたった)は
    /// 印刷中ではないが、直前に `Model` を出していてサムネイルがあるときだけ、サムネイルで止めた `Model` を 1 つだけ
    /// 残す(切替は出さない)。カメラは止める。サムネイルが無ければ `Plain`。
    fn candidates(&self) -> Vec<CenterMode> {
        if self.state.stale_job {
            let hold = self.choice.shown == CenterMode::Model && self.thumbnail_ok();
            return vec![if hold {
                CenterMode::Model
            } else {
                CenterMode::Plain
            }];
        }
        candidate_list(self.state.printing, self.camera_ok, self.model_ok())
    }

    /// 確かめられたエラーのカードを開いている(畳んでいない)。畳むとき、その発生番号を返す。
    fn open_card(&self) -> Option<u64> {
        self.state
            .error
            .filter(|&(occ, confirmed)| confirmed && Some(occ) != self.folded_occ)
            .map(|(occ, _)| occ)
    }

    /// 描画の値。`now` と壁時計は `World` から(画面は実時計を読まない)。
    fn build(&self, world: &World) -> PrinterView {
        let wall = world.wall();
        match world.printer.as_deref() {
            Some(snap) => {
                let folded = shown_error(snap, self.last_now, self.stale_secs)
                    .is_some_and(|(e, _)| Some(e.occurrence) == self.folded_occ);
                let clock = Clock {
                    now: self.last_now,
                    wall,
                };
                view_of(snap, &clock, self.stale_secs, self.center_view(), folded)
            }
            None => PrinterView {
                clock: clock_text(&wall),
                ..PrinterView::connecting()
            },
        }
    }

    /// 描く前に、前に作った描画の値が今の状態と合っているかを確かめる。覆われているかと、GL が外れたか(`released`)が
    /// 変わっていたら、次の `tick` を待たずに作り直す(GL が失敗した次のフレームに、空の 3D の枠を残さない)。
    fn sync_for_draw(&mut self, covered: bool) {
        self.covered = covered;
        if self.view.is_some() && self.view_for != (self.released.get(), covered) {
            self.rebuild_now();
        }
    }

    /// 映像を見せている: `Camera` を出していて、印刷中で、見えていて点灯中で覆われていない。
    fn camera_wanted(&self) -> bool {
        self.camera.is_some()
            && self.choice.shown == CenterMode::Camera
            && self.state.printing
            && self.visible
            && self.running
    }

    /// 映像の希望(`on` / `off`)を置く。毎周期置き、条件が崩れたらその場で `off` にする(3 秒更新が無くても `off`)。
    fn publish_want(&self, now: Instant) {
        if let Some(c) = &self.camera {
            c.set_want(self.camera_wanted(), now);
        }
    }

    /// カメラを候補にできるか(`observe` が毎周期決める)と、`Camera` を出している間の最新のフレーム。
    fn sync_camera_ok(&mut self, now: Instant) {
        if let Some(c) = &self.camera {
            self.camera_ok = self.state.camera_present && !c.failed(now);
        }
    }

    fn sync_camera_frame(&mut self) {
        let Some(c) = &self.camera else {
            return;
        };
        // 映像を出していない間は、フレームを持たない(止めたあとに古い絵を出さない)
        let frame = (self.choice.shown == CenterMode::Camera)
            .then(|| c.frame())
            .flatten();
        match frame {
            Some((g, f)) => {
                if self.camera_frame.is_none() || g != self.camera_gen {
                    self.camera_frame = Some(f);
                    self.camera_gen = g;
                }
            }
            None => self.camera_frame = None,
        }
    }

    /// 映像が流れている(最初の 1 枚が届いたあと)。この間は、描き直しの間隔を 5 fps にして動かし続ける。
    fn camera_streaming(&self) -> bool {
        self.camera_wanted() && self.camera_frame.is_some()
    }

    /// 次の描画で値を作り直させる(キーで畳んだ・切り替えたとき)。
    fn rebuild_now(&mut self) {
        self.view = None;
        self.built = None;
        self.drawn = None;
    }
}

/// 中央の枠(映像・3D)の中、枠線の内側。GL はここに描く。
pub fn model_region(w: u32, h: u32) -> Region {
    let (x, y, fw, fh) = layout(w, h).framed().frame;
    let (x0, y0) = (x.ceil() + 1.0, y.ceil() + 1.0);
    let (x1, y1) = ((x + fw).floor() - 1.0, (y + fh).floor() - 1.0);
    Region {
        x: x0.max(0.0) as u32,
        y: y0.max(0.0) as u32,
        w: (x1 - x0).max(0.0) as u32,
        h: (y1 - y0).max(0.0) as u32,
    }
}

/// 印刷済みの割合(`curr_layer / total_layers`)。全層が分からなければ `None`(全部を薄く描く)。
fn layer_ratio(snap: &PrinterSnapshot) -> Option<f32> {
    snap.state.job.as_ref().and_then(|j| j.layer_ratio())
}

/// 使用中のスロットの色(使用中が無い・色が無い・空のスロットなら既定の色)。
fn loaded_color(snap: &PrinterSnapshot) -> [u8; 3] {
    let boxes = &snap.state.ace;
    let b = boxes.iter().find(|b| b.loaded_slot.is_some());
    let slot = b.and_then(|b| {
        let i = b.loaded_slot?;
        b.slots.iter().find(|s| s.index == i)
    });
    slot.filter(|s| s.status != Some(7))
        .and_then(|s| s.color)
        .filter(|c| *c != [0, 0, 0])
        .unwrap_or(DEFAULT_COLOR)
}

impl PrinterScreen {
    /// 画面を Canvas に描く。`reuse` なら、前回描いた絵のまま(同じ値)のとき描き直さない。
    fn paint(&mut self, ctx: &mut RenderContext<'_>, reuse: bool) {
        let view = match self.view.take() {
            Some(v) => v,
            None => {
                self.view_for = (self.released.get(), self.covered);
                self.build(ctx.world)
            }
        };
        if !(reuse && self.drawn.as_ref() == Some(&view)) {
            printer_screen(ctx.canvas, ctx.text, &view);
            self.drawn = Some(view.clone());
        }
        self.view = Some(view);
    }
}

impl Screen for PrinterScreen {
    fn id(&self) -> ScreenId {
        "printer"
    }

    fn title(&self) -> &'static str {
        "PRINTER"
    }

    fn on_enter(&mut self, now: Instant) {
        self.visible = true;
        self.last_now = now;
        self.rebuild_now();
    }

    fn on_leave(&mut self, now: Instant) {
        self.visible = false;
        // 離れたら、次の周期を待たずに映像の希望を下ろす
        self.publish_want(now);
    }

    fn set_presentation(&mut self, visible: bool, covered: bool, display_on: bool, now: Instant) {
        // 状態が変わる前の分までを数えてから切り替える
        self.advance(now);
        self.running = visible && display_on && !covered;
        if self.covered != covered {
            self.covered = covered;
            self.rebuild_now();
        }
        self.visible = visible;
        self.display_on = display_on;
        if !(visible && display_on) {
            self.drawn = None;
        }
        // 見えなくなった・覆われた・消灯した: 次の周期を待たずに映像の希望を下ろす
        self.publish_want(now);
    }

    fn observe(&mut self, world: &World, now: Instant) {
        self.last_now = now;
        // 出すものが無いかは、見えていないときも毎周期決める(STALE は時間で変わるので世代が同じでも)
        let d = derive(world.printer.as_deref(), now, self.stale_secs);
        // 手の選択は、そのジョブの間だけ守る(替わった・終わったら捨てる。切断・STALE は同じジョブのまま)
        match (&self.job_key, &d.job) {
            (None, None) => {}
            (Some(prev), Some(now_key)) if same_job(prev, now_key) => {
                self.job_key = Some(merge_job(prev, now_key));
            }
            _ => {
                self.choice.release();
                self.job_key = d.job.clone();
            }
        }
        self.sync_model(d.model.as_ref(), now);
        self.state = d;
        self.sync_camera_ok(now);
        self.cands = self.candidates();
        self.choice.settle(&self.cands);
        self.sync_camera_frame();
        self.publish_want(now);
    }

    fn tick(&mut self, world: &World, now: Instant) -> bool {
        // 状態の導出は、周期の最初に `ScreenManager` が呼ぶ `observe` で済んでいる(同じ周期の `World` と `now`)。
        // ここでもう一度は導出しない(毎周期 2 回走らせない)。呼び出しは必ず `observe` → `tick` の順
        self.advance(now);
        if !(self.visible && self.display_on) {
            return false;
        }
        let want = BuiltFor {
            at: now,
            state: self.state.clone(),
            shown: self.choice.shown,
            cands: self.cands.clone(),
            folded_occ: self.folded_occ,
            model_id: self.model.as_ref().map(|m| m.id),
            camera_gen: self.camera_frame.as_ref().map(|_| self.camera_gen),
            released: self.released.get(),
            gl_path: self.gl_path,
            covered: self.covered,
        };
        let due = match (&self.view, &self.built) {
            (Some(_), Some(b)) => {
                b.state != want.state
                    || b.shown != want.shown
                    || b.cands != want.cands
                    || b.folded_occ != want.folded_occ
                    || b.model_id != want.model_id
                    || b.camera_gen != want.camera_gen
                    || b.released != want.released
                    || b.gl_path != want.gl_path
                    || b.covered != want.covered
                    || now.saturating_duration_since(b.at) >= REBUILD
            }
            _ => true,
        };
        // 映像が流れている間は、毎周期描く(`animating` だけ立てて描かないと、実行ループが空回りする。間隔の上限は
        // `frame_interval`)
        let streaming = self.camera_streaming();
        if !due {
            return streaming;
        }
        let view = self.build(world);
        self.view_for = (self.released.get(), self.covered);
        let changed = self.drawn.as_ref() != Some(&view);
        self.view = Some(view);
        self.built = Some(want);
        changed || streaming
    }

    fn handle_action(&mut self, action: ScreenAction, _now: Instant) -> Outcome {
        if action != ScreenAction::Select {
            return Outcome::Ignored;
        }
        if let Some(occ) = self.open_card() {
            self.folded_occ = Some(occ);
            self.rebuild_now();
            return Outcome::Consumed;
        }
        if self.cands.len() >= 2 {
            self.choice.advance(&self.cands);
            self.rebuild_now();
            return Outcome::Consumed;
        }
        Outcome::Ignored
    }

    fn key_labels(&self) -> KeyLabels {
        let select = if self.open_card().is_some() {
            Some("たたむ")
        } else if self.cands.len() >= 2 {
            Some("切替")
        } else {
            None
        };
        KeyLabels {
            select,
            ..KeyLabels::default()
        }
    }

    fn set_gl_ok(&mut self, ok: bool) {
        if self.gl_ok == ok {
            return;
        }
        self.gl_ok = ok;
        // GL の可否は候補(3D だけのモデルを出せるか)を変える。次の `observe` を待つと、実行ループでは
        // キー入力が tick より先なので、`page()`・ラベル・`5` キーに古い候補が残る。`observe` と同じに整える
        self.cands = self.candidates();
        self.choice.settle(&self.cands);
        self.rebuild_now();
    }

    /// CPU の経路: 完成画面を描く(3D は出さない。サムネイルか元の案 2)。
    fn render(&mut self, ctx: &mut RenderContext<'_>) {
        self.sync_for_draw(ctx.covered);
        self.set_path(false);
        self.last_gl = false;
        self.paint(ctx, false);
    }

    /// GPU の経路: 下地を描いた Canvas を `base` にして、3D を出せるときだけ中央の枠に重ねる。
    fn render_composite(&mut self, ctx: &mut RenderContext<'_>) -> Composite<'_> {
        self.sync_for_draw(ctx.covered);
        self.set_path(true);
        // 覆われている(アラート・メニュー)間は GL を返さない。下地だけを描き、manager が上に重ねる
        let gl = self.gl_wanted() && !ctx.covered;
        // 3D を重ねる間は、下地の Canvas を manager が書き換えない(位置ずらし・アラートは別の層)ので、
        // 前回と同じ絵なら描き直さない(10 fps で画面全体を描き直さない)。ただし前のフレームの `Composite::Gl` が
        // 実際に描かれたとき(場面の `draw` が成功したとき)だけ。GL が外されたフレームは manager が下地の Canvas を
        // 位置ずらしするので、描き直さずに使い回すとずれが積み重なる
        let drawn = self.draws.get() != self.draws_at_return;
        self.paint(ctx, gl && self.last_gl && drawn);
        self.last_gl = gl;
        let model = if gl { self.model.clone() } else { None };
        let Some(model) = model else {
            // 古いモデルの頂点(最大 22 MB)を場面に持たせ続けない
            self.scene.set_input(None);
            return Composite::Canvas;
        };
        self.draws_at_return = self.draws.get();
        let (w, h) = (ctx.canvas.width(), ctx.canvas.height());
        let (ratio, color) = ctx
            .world
            .printer
            .as_deref()
            .map_or((None, DEFAULT_COLOR), |snap| {
                (layer_ratio(snap), loaded_color(snap))
            });
        self.scene.set_input(Some(SceneInput {
            model,
            secs: wrap_secs(self.active.as_secs_f64()),
            ratio,
            color,
        }));
        Composite::Gl(GlComposite {
            base: Some(Box::new(Composite::Canvas)),
            scene: &mut self.scene,
            region: model_region(w, h),
            top: Top::Off,
        })
    }

    fn needs_gl(&self) -> bool {
        false
    }

    fn gl_scene(&mut self) -> Option<&mut dyn GlScene> {
        Some(&mut self.scene)
    }

    fn scene_animating(&self) -> bool {
        self.running && self.gl_wanted()
    }

    /// 映像が流れている間だけ動かし続ける(`tick` は毎周期描くことを求める)。3D の回転は `scene_animating` が別に持つ。
    fn animating(&self) -> bool {
        self.camera_streaming()
    }

    fn frame_interval(&self) -> Option<Duration> {
        Some(if self.choice.shown == CenterMode::Camera {
            CAMERA_FRAME
        } else {
            MODEL_FRAME
        })
    }

    /// GL のオブジェクトの数。3D を読む設定のときだけ出す(設定しなければ stats の行を変えない)。
    fn gl_live_objects(&self) -> Option<i64> {
        self.model_link.as_ref().map(|_| self.count.live())
    }

    fn invalidate(&mut self) {
        self.drawn = None;
    }

    fn is_empty(&self) -> bool {
        self.state.empty
    }

    fn page(&self) -> Option<&'static str> {
        Some(self.choice.shown.page_name())
    }

    /// `soak_summary.py` が読む並び(`photo` `aircraft` `feed` `cpu`)の後ろに出す。
    fn stats_tail(&self, out: &mut Vec<(&'static str, String)>) {
        out.push(("printer_link", self.state.link.clone()));
        out.push(("printer_center", self.choice.shown.name().to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::printer::report::{
        ErrorContext, ErrorSource, Job, JobEnd, PrinterError, PrinterState, ReportKind,
    };
    use crate::printer::{LinkError, TempSample};
    use crate::screen::assert_key_labels_match_actions;
    use chrono::TimeZone;
    use miharashi_render::{Canvas, Pixmap, TextEngine};
    use std::collections::BTreeSet;
    use std::sync::Arc;
    use std::time::SystemTime;

    const STALE: u64 = 60;

    fn wall() -> chrono::DateTime<chrono::Local> {
        chrono::Local
            .with_ymd_and_hms(2026, 1, 1, 12, 0, 0)
            .single()
            .unwrap_or_else(chrono::Local::now)
    }

    fn job(name: &str, end: Option<JobEnd>) -> Job {
        Job {
            filename: Some(name.to_string()),
            model_name: ModelName::new(name),
            state: None,
            state_kind: None,
            task_id: Some(1),
            print_status: Some(1),
            progress: Some(42),
            curr_layer: Some(10),
            total_layers: Some(100),
            print_time_min: Some(30),
            remain_time_min: Some(90),
            paused: false,
            resuming: false,
            end,
        }
    }

    fn error(occurrence: u64) -> PrinterError {
        PrinterError {
            source: ErrorSource::Report(ReportKind::Info),
            code: 5,
            msg: "boom".to_string(),
            occurrence,
            opened_at: SystemTime::from(wall()),
            at_open: ErrorContext::default(),
        }
    }

    /// `Online` で最後の `info` が `now`。
    fn online(now: Instant, job: Option<Job>) -> PrinterSnapshot {
        PrinterSnapshot {
            generation: 1,
            link: Link::Online,
            subscribed: true,
            last_info_at: Some(now),
            remain_at: Some(now),
            state: PrinterState {
                job,
                ..PrinterState::default()
            },
            ..PrinterSnapshot::initial()
        }
    }

    fn with_error(mut s: PrinterSnapshot, occurrence: u64) -> PrinterSnapshot {
        s.state.errors.push(error(occurrence));
        s
    }

    fn offline(mut s: PrinterSnapshot, now: Instant) -> PrinterSnapshot {
        s.link = Link::Offline {
            since: now,
            reason: LinkError::Timeout,
        };
        s
    }

    fn world(s: PrinterSnapshot) -> World {
        World {
            printer: Some(Arc::new(s)),
            wall: Some(wall()),
            ..World::default()
        }
    }

    fn visible_screen(now: Instant) -> PrinterScreen {
        let mut s = PrinterScreen::new(STALE);
        s.on_enter(now);
        s.set_presentation(true, false, true, now);
        s
    }

    /// 本番の 1 周期と同じ順(`ScreenManager::tick`): `observe` のあとに `tick`。
    fn cycle(s: &mut PrinterScreen, w: &World, now: Instant) -> bool {
        s.observe(w, now);
        s.tick(w, now)
    }

    fn empty_of(s: PrinterSnapshot, now: Instant) -> bool {
        let mut screen = PrinterScreen::new(STALE);
        cycle(&mut screen, &world(s), now);
        screen.is_empty()
    }

    /// AC7: 状態の表の `is_empty()` の列。印刷中・確かめられたエラー中だけ false。
    #[test]
    fn is_empty_follows_the_state_table() {
        let t0 = Instant::now();
        let later = t0 + Duration::from_secs(STALE);
        let printing = || online(t0, Some(job("a.gcode", None)));
        // 画面を作った直後(まだ World を読んでいない)・World にプリンタが無い
        assert!(PrinterScreen::new(STALE).is_empty());
        let mut none = PrinterScreen::new(STALE);
        cycle(&mut none, &World::default(), t0);
        assert!(none.is_empty());
        // 未取得(起動直後・初回の失敗を含む)・最初の info を待っている
        assert!(empty_of(PrinterSnapshot::initial(), t0));
        let mut failed = PrinterSnapshot::initial();
        failed.link = Link::Offline {
            since: t0,
            reason: LinkError::Unreachable,
        };
        assert!(empty_of(failed, t0));
        let mut waiting = PrinterSnapshot::initial();
        waiting.subscribed = true;
        assert!(empty_of(waiting, t0));
        // 印刷中は false、待機中は true(終わったジョブ・ジョブなし)
        assert!(!empty_of(printing(), t0));
        assert!(empty_of(online(t0, None), t0));
        assert!(empty_of(
            online(t0, Some(job("a.gcode", Some(JobEnd::Finished)))),
            t0
        ));
        // 確かめられたエラーは、印刷中でも待機中でも false
        assert!(!empty_of(with_error(online(t0, None), 1), t0));
        assert!(!empty_of(with_error(printing(), 1), t0));
        // 未確認のエラー(つなぎ直したあと)は数えない
        let mut unconfirmed = with_error(online(t0, None), 1);
        unconfirmed.unconfirmed = BTreeSet::from([1]);
        assert!(empty_of(unconfirmed, t0));
        // STALE は印刷中でもエラー中でも true(時間だけで変わる: 世代は同じ)
        assert!(empty_of(printing(), later));
        assert!(empty_of(with_error(printing(), 1), later));
        // 切断(一度取れたあと)は true。エラーは「未確認」として出るだけ
        assert!(empty_of(offline(printing(), t0), t0));
        assert!(empty_of(offline(with_error(printing(), 1), t0), t0));
    }

    /// STALE は時間で変わる: 世代が同じでも、見えていなくても、次の tick で `is_empty()` が変わる。
    #[test]
    fn staleness_changes_is_empty_without_a_new_generation_and_while_hidden() {
        let t0 = Instant::now();
        let w = world(online(t0, Some(job("a.gcode", None))));
        let mut s = PrinterScreen::new(STALE);
        assert!(!cycle(&mut s, &w, t0), "見えていない画面は再描画を求めない");
        assert!(!s.is_empty());
        cycle(&mut s, &w, t0 + Duration::from_secs(STALE - 1));
        assert!(!s.is_empty());
        cycle(&mut s, &w, t0 + Duration::from_secs(STALE));
        assert!(s.is_empty());
    }

    #[test]
    fn id_title_and_keys() {
        let mut s = PrinterScreen::new(STALE);
        assert_eq!((s.id(), s.title()), ("printer", "PRINTER"));
        assert_key_labels_match_actions(&mut s, Instant::now());
        // 状態を読んだあとも、ラベルと処理が食い違わない(エラーのカードあり・なし)
        let t0 = Instant::now();
        for snap in [
            online(t0, Some(job("a.gcode", None))),
            with_error(online(t0, None), 1),
        ] {
            let mut s = visible_screen(t0);
            cycle(&mut s, &world(snap), t0);
            assert_key_labels_match_actions(&mut s, t0);
        }
    }

    /// 試験用: 読めたモデル(サムネイルだけ)を直接入れる / 外す。
    fn give_model(s: &mut PrinterScreen, on: bool) {
        s.model = on
            .then(|| ModelData::new(None, Pixmap::new(8, 8)))
            .flatten()
            .map(Arc::new);
    }

    fn select(s: &mut PrinterScreen, now: Instant) -> Outcome {
        s.handle_action(ScreenAction::Select, now)
    }

    /// `5` キー: エラーのカードを開いていれば畳み(たたむ)、候補が 1 つならラベルなし。新しい発生番号で開き直す。
    /// 8・2 は使わない。
    #[test]
    fn the_five_key_folds_the_confirmed_card_and_a_new_occurrence_opens_it_again() {
        let t0 = Instant::now();
        let mut s = visible_screen(t0);
        let w1 = world(with_error(online(t0, None), 1));
        cycle(&mut s, &w1, t0);
        assert_eq!(s.key_labels().select, Some("たたむ"));
        assert_eq!((s.key_labels().up, s.key_labels().down), (None, None));
        assert_eq!(s.handle_action(ScreenAction::Up, t0), Outcome::Ignored);
        assert_eq!(s.handle_action(ScreenAction::Down, t0), Outcome::Ignored);
        assert_eq!(select(&mut s, t0), Outcome::Consumed);
        // 畳んだあと: 候補は 1 つなのでラベルなし・何もしない
        assert_eq!(s.key_labels().select, None);
        assert_eq!(select(&mut s, t0), Outcome::Ignored);
        // 描画の値にも畳みが入る(次の tick を待たず、描画で作り直す)
        let mut c = Canvas::new(1920, 1080);
        let mut t = TextEngine::new("Noto Sans CJK JP");
        let mut ctx = RenderContext {
            canvas: &mut c,
            text: &mut t,
            world: &w1,
            covered: false,
            force_overlay: false,
        };
        s.render(&mut ctx);
        assert!(s.drawn.as_ref().unwrap().error.as_ref().unwrap().folded);
        // 同じ発生が続く間は畳んだまま。世代が進んでも開き直さない
        let mut next = with_error(online(t0, None), 1);
        next.generation = 2;
        cycle(&mut s, &world(next), t0 + Duration::from_secs(2));
        assert_eq!(s.key_labels().select, None);
        // 新しい発生番号で開き直す
        let mut newer = with_error(online(t0, None), 2);
        newer.generation = 3;
        let w3 = world(newer);
        assert!(cycle(&mut s, &w3, t0 + Duration::from_secs(3)));
        assert_eq!(s.key_labels().select, Some("たたむ"));
        assert!(!s.view.as_ref().unwrap().error.as_ref().unwrap().folded);
        // エラーが解消すれば、ラベルも消える
        cycle(
            &mut s,
            &world(online(t0, None)),
            t0 + Duration::from_secs(4),
        );
        assert_eq!(s.key_labels().select, None);
        assert_key_labels_match_actions(&mut s, t0);
    }

    /// 切断中の「未確認」のカードは畳めない(ラベルなし)。つなぎ直して同じ発生番号が確かめられても、畳んだ発生は畳んだまま。
    #[test]
    fn an_unconfirmed_card_cannot_be_folded_and_a_folded_one_stays_folded_after_reconnecting() {
        let t0 = Instant::now();
        let mut s = visible_screen(t0);
        let on = || with_error(online(t0, Some(job("a.gcode", None))), 7);
        cycle(&mut s, &world(on()), t0);
        assert_eq!(select(&mut s, t0), Outcome::Consumed);
        // 切断: 灰色のカード(未確認)。畳めない
        cycle(
            &mut s,
            &world(offline(on(), t0)),
            t0 + Duration::from_secs(1),
        );
        assert_eq!(s.key_labels().select, None);
        assert_eq!(select(&mut s, t0), Outcome::Ignored);
        assert!(!s.view.as_ref().unwrap().error.as_ref().unwrap().folded);
        // つながり直して同じ発生番号が確かめられた: 畳んだまま
        let mut again = on();
        again.generation = 9;
        cycle(&mut s, &world(again), t0 + Duration::from_secs(2));
        assert!(s.view.as_ref().unwrap().error.as_ref().unwrap().folded);
        assert_eq!(s.key_labels().select, None);
    }

    /// AC11: 候補(なし・3D だけ・カメラだけ・両方)× エラーのカードの開閉で、`5` キーの動き・ラベル・`page()` が合う。
    /// T4 では候補を足す側(T6 / T7)が無いので、`model_ok` / `camera_ok` を直接立てて確かめる。
    #[test]
    fn candidates_drive_the_five_key_the_label_and_the_page() {
        let t0 = Instant::now();
        let printing = || online(t0, Some(job("a.gcode", None)));
        // (カメラ, 3D, 候補の並び)
        let cases = [
            (false, false, vec![CenterMode::Plain]),
            (false, true, vec![CenterMode::Model, CenterMode::Plain]),
            (true, false, vec![CenterMode::Camera, CenterMode::Plain]),
            (
                true,
                true,
                vec![CenterMode::Camera, CenterMode::Model, CenterMode::Plain],
            ),
        ];
        for (camera, model, want) in cases {
            for card in [false, true] {
                let mut s = visible_screen(t0);
                s.camera_ok = camera;
                give_model(&mut s, model);
                let snap = if card {
                    with_error(printing(), 1)
                } else {
                    printing()
                };
                let w = world(snap);
                cycle(&mut s, &w, t0);
                let tag = format!("camera={camera} model={model} card={card}");
                assert_eq!(s.cands, want, "{tag}");
                assert_eq!(s.page(), Some(want[0].page_name()), "{tag}: 既定は先頭");
                if card {
                    // (2) カードが先: 畳むだけで、候補は動かない
                    assert_eq!(s.key_labels().select, Some("たたむ"), "{tag}");
                    assert_eq!(select(&mut s, t0), Outcome::Consumed, "{tag}");
                    assert_eq!(s.page(), Some(want[0].page_name()), "{tag}");
                }
                // (3) 候補が 2 つ以上なら次へ(1 周して戻る)。1 つならラベルなし・何もしない
                if want.len() >= 2 {
                    assert_eq!(s.key_labels().select, Some("切替"), "{tag}");
                    for k in 1..=want.len() {
                        assert_eq!(select(&mut s, t0), Outcome::Consumed, "{tag}");
                        assert_eq!(s.page(), Some(want[k % want.len()].page_name()), "{tag}");
                    }
                } else {
                    assert_eq!(s.key_labels().select, None, "{tag}");
                    assert_eq!(select(&mut s, t0), Outcome::Ignored, "{tag}");
                    assert_eq!(s.page(), Some("PLAIN"), "{tag}");
                }
                assert_key_labels_match_actions(&mut s, t0);
            }
        }
        // 待機中は、カメラと 3D が出せても候補は Plain だけ
        let mut s = visible_screen(t0);
        s.camera_ok = true;
        give_model(&mut s, true);
        cycle(&mut s, &world(online(t0, None)), t0);
        assert_eq!(s.cands, [CenterMode::Plain]);
        assert_eq!(s.key_labels().select, None);
        assert_eq!(s.page(), Some("PLAIN"));
    }

    /// 手で選んだら、そのジョブの間は守り、選んだものが候補から消えたときだけ次へ移る。
    /// 手で選んでいなければ、前の候補が戻ってきたらそちらへ戻る。ジョブが替われば手の選択を捨てる。
    #[test]
    fn a_manual_choice_is_kept_for_the_job_and_moves_on_only_when_it_vanishes() {
        let t0 = Instant::now();
        let mut s = visible_screen(t0);
        s.camera_ok = true;
        give_model(&mut s, true);
        let w = world(online(t0, Some(job("a.gcode", None))));
        cycle(&mut s, &w, t0);
        assert_eq!(s.page(), Some("CAMERA"));
        // 手で 3D にする。カメラが消えて戻っても、3D のまま
        select(&mut s, t0);
        assert_eq!(s.page(), Some("MODEL"));
        s.camera_ok = false;
        cycle(&mut s, &w, t0);
        assert_eq!(s.page(), Some("MODEL"));
        s.camera_ok = true;
        cycle(&mut s, &w, t0);
        assert_eq!(s.page(), Some("MODEL"), "手の選択を守る");
        // 選んだ 3D が消えたら、次の候補(Plain)へ
        give_model(&mut s, false);
        cycle(&mut s, &w, t0);
        assert_eq!(s.page(), Some("PLAIN"));
        // 3D が戻っても、手の選択(いまは Plain)のまま
        give_model(&mut s, true);
        cycle(&mut s, &w, t0);
        assert_eq!(s.page(), Some("PLAIN"));
        // ジョブが替われば手の選択を捨て、先頭の候補へ
        let w2 = world(online(t0, Some(job("b.gcode", None))));
        cycle(&mut s, &w2, t0);
        assert_eq!(s.page(), Some("CAMERA"));
        // 手で選んでいなければ、前の候補が消えたら次へ、戻ったらそちらへ戻る
        s.camera_ok = false;
        cycle(&mut s, &w2, t0);
        assert_eq!(s.page(), Some("MODEL"));
        s.camera_ok = true;
        cycle(&mut s, &w2, t0);
        assert_eq!(s.page(), Some("CAMERA"));
        // ジョブが終われば手の選択も捨てる
        select(&mut s, t0);
        assert_eq!(s.page(), Some("MODEL"));
        cycle(&mut s, &world(online(t0, None)), t0);
        cycle(&mut s, &w2, t0);
        assert_eq!(s.page(), Some("CAMERA"));
    }

    #[test]
    fn next_after_walks_the_fixed_order_and_wraps() {
        use CenterMode::{Camera, Model, Plain};
        assert_eq!(next_after(Camera, &[Camera, Model, Plain]), Model);
        assert_eq!(next_after(Plain, &[Camera, Model, Plain]), Camera);
        // 消えたもの(候補に無い)は、並びの順で後ろの候補へ
        assert_eq!(next_after(Model, &[Camera, Plain]), Plain);
        assert_eq!(next_after(Plain, &[Camera, Model]), Camera);
        assert_eq!(next_after(Camera, &[Plain]), Plain);
        assert_eq!(next_after(Plain, &[]), Plain);
    }

    /// `stats`: 種類だけ(宛先や受けた値を入れない)。
    #[test]
    fn stats_report_the_link_kind_and_the_center() {
        let t0 = Instant::now();
        let kinds = |snap: Option<PrinterSnapshot>, now: Instant| {
            let mut s = PrinterScreen::new(STALE);
            let w = match snap {
                Some(p) => world(p),
                None => World::default(),
            };
            cycle(&mut s, &w, now);
            let mut out = Vec::new();
            s.stats_tail(&mut out);
            out
        };
        let pair = |link: &str| {
            vec![
                ("printer_link", link.to_string()),
                ("printer_center", "plain".to_string()),
            ]
        };
        assert_eq!(kinds(None, t0), pair("none"));
        assert_eq!(
            kinds(Some(PrinterSnapshot::initial()), t0),
            pair("connecting")
        );
        assert_eq!(kinds(Some(online(t0, None)), t0), pair("online"));
        let stale = t0 + Duration::from_secs(STALE);
        assert_eq!(kinds(Some(online(t0, None)), stale), pair("stale"));
        assert_eq!(
            kinds(Some(offline(online(t0, None), t0)), t0),
            pair("offline:timeout")
        );
    }

    /// 描き直しは、状態が変わったとき・1 秒ごとの数字や時計が変わったときだけ。見えていない・消灯中は求めない。
    #[test]
    fn it_rebuilds_once_a_second_and_asks_for_a_redraw_only_when_the_picture_changes() {
        let t0 = Instant::now();
        let mut snap = online(t0, Some(job("a.gcode", None)));
        snap.temps.push(TempSample {
            at: t0,
            nozzle: Some(200),
            bed: Some(60),
        });
        let w = world(snap);
        let mut s = visible_screen(t0);
        let mut c = Canvas::new(640, 360);
        let mut t = TextEngine::new("Noto Sans CJK JP");
        let mut draw = |s: &mut PrinterScreen| {
            let mut ctx = RenderContext {
                canvas: &mut c,
                text: &mut t,
                world: &w,
                covered: false,
                force_overlay: false,
            };
            s.render(&mut ctx);
        };
        assert!(cycle(&mut s, &w, t0), "最初は描く");
        draw(&mut s);
        for ms in [100, 400, 900] {
            assert!(
                !cycle(&mut s, &w, t0 + Duration::from_millis(ms)),
                "1 秒たつまで作り直さない({ms}ms)"
            );
        }
        // 1 秒たつと温度の点が動くので、描き直す
        assert!(cycle(&mut s, &w, t0 + Duration::from_secs(1)));
        draw(&mut s);
        assert!(!cycle(&mut s, &w, t0 + Duration::from_millis(1100)));
        // 世代が進んだだけ(受信数・進み具合の増加)では、1 秒たつまで作り直さない
        let mut next = (*w.printer.clone().unwrap()).clone();
        next.generation = 2;
        next.report_counts
            .insert(crate::printer::report::ReportType::Info, 5);
        next.state.job = Some(Job {
            progress: Some(43),
            ..job("a.gcode", None)
        });
        let w2 = world(next);
        for ms in [1200, 1500, 1900] {
            assert!(
                !cycle(&mut s, &w2, t0 + Duration::from_millis(ms)),
                "世代が進んだだけでは作り直さない({ms}ms)"
            );
        }
        assert!(
            cycle(&mut s, &w2, t0 + Duration::from_millis(2100)),
            "1 秒たてば進み具合が変わる"
        );
        draw(&mut s);
        // 消灯中・見えていないときは求めない(is_empty だけ追う)
        s.set_presentation(true, false, false, t0);
        assert!(!cycle(&mut s, &w2, t0 + Duration::from_secs(5)));
        s.set_presentation(false, false, true, t0);
        assert!(!cycle(&mut s, &w2, t0 + Duration::from_secs(9)));
        // 戻ったら、描き直す
        s.set_presentation(true, false, true, t0);
        assert!(cycle(&mut s, &w2, t0 + Duration::from_secs(10)));
    }

    /// すぐ知らせる変化(リンクの状態・STALE・エラーの開閉・ジョブの替わり)は、1 秒を待たずに作り直す。
    #[test]
    fn urgent_changes_rebuild_at_once() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let printing = || online(t0, Some(job("a.gcode", None)));
        let mut s = visible_screen(t0);
        assert!(cycle(&mut s, &world(printing()), t0), "最初は描く");
        // リンクが切れた
        assert!(cycle(&mut s, &world(offline(printing(), t0)), t0 + ms(100)));
        assert!(!cycle(
            &mut s,
            &world(offline(printing(), t0)),
            t0 + ms(200)
        ));
        // つながり直した(購読のしかたも含めて同じ状態に戻る)
        assert!(cycle(&mut s, &world(printing()), t0 + ms(300)));
        // エラーが開いた・閉じた
        assert!(cycle(
            &mut s,
            &world(with_error(printing(), 1)),
            t0 + ms(400)
        ));
        assert!(cycle(&mut s, &world(printing()), t0 + ms(500)));
        // ジョブが替わった
        let mut other = printing();
        other.state.job = Some(Job {
            task_id: Some(2),
            ..job("b.gcode", None)
        });
        assert!(cycle(&mut s, &world(other), t0 + ms(600)));
        // 一時停止
        let mut paused = printing();
        paused.state.job = Some(Job {
            paused: true,
            ..job("a.gcode", None)
        });
        assert!(cycle(&mut s, &world(paused), t0 + ms(700)));
        // STALE に届いた(世代は同じ・時間だけ進む)
        let w = world(printing());
        assert!(cycle(&mut s, &w, t0 + ms(800)));
        assert!(cycle(&mut s, &w, t0 + Duration::from_secs(STALE)));
    }

    /// 切断・STALE でも同じジョブなら手の選択を守る。ジョブが替わる・終わるときだけ捨てる。
    #[test]
    fn a_manual_choice_survives_a_disconnect_or_stale_but_not_a_new_or_finished_job() {
        let t0 = Instant::now();
        let sec = Duration::from_secs;
        let printing = |name: &str, id: i64| {
            let mut snap = online(t0, Some(job(name, None)));
            if let Some(j) = snap.state.job.as_mut() {
                j.task_id = Some(id);
            }
            snap
        };
        let mut s = visible_screen(t0);
        give_model(&mut s, true);
        cycle(&mut s, &world(printing("a.gcode", 1)), t0);
        assert_eq!(s.page(), Some("MODEL"), "手で選ぶ前は先頭の候補");
        assert_eq!(select(&mut s, t0), Outcome::Consumed);
        assert_eq!(s.page(), Some("PLAIN"));
        // 切断: 候補は Plain だけ。同じジョブなので、手の選択は残る
        cycle(
            &mut s,
            &world(offline(printing("a.gcode", 1), t0)),
            t0 + sec(1),
        );
        assert!(s.is_empty());
        assert!(s.choice.manual);
        // つなぎ直した: 手で選んだ Plain のまま(先頭の Model に戻らない)
        cycle(&mut s, &world(printing("a.gcode", 1)), t0 + sec(2));
        assert_eq!(s.page(), Some("PLAIN"));
        // STALE(世代はそのまま、時間だけ進む)を挟んでも同じ
        let w = world(printing("a.gcode", 1));
        cycle(&mut s, &w, t0 + sec(STALE));
        assert!(s.is_empty() && s.choice.manual);
        cycle(
            &mut s,
            &world(online(t0 + sec(STALE), Some(job("a.gcode", None)))),
            t0 + sec(STALE + 1),
        );
        assert_eq!(s.page(), Some("PLAIN"));
        // ジョブが替わった(task_id が違う): 捨てて先頭の候補へ
        cycle(&mut s, &world(printing("b.gcode", 2)), t0 + sec(2));
        assert_eq!(s.page(), Some("MODEL"));
        // 手で選び直して、ジョブが終わったら捨てる
        select(&mut s, t0);
        assert_eq!(s.page(), Some("PLAIN"));
        let mut done = printing("b.gcode", 2);
        done.state.job = Some(Job {
            task_id: Some(2),
            ..job("b.gcode", Some(JobEnd::Finished))
        });
        cycle(&mut s, &world(done), t0 + sec(3));
        assert!(!s.choice.manual);
    }

    /// 報告で `task_id` や ファイル名が欠けただけでは、同じジョブのまま。両方に値があって食い違うときだけ別のジョブ。
    /// 欠けた項目は直近の値で照合する(欠けている間に別の値が戻っても、食い違いを見つける)。
    #[test]
    fn a_missing_job_field_does_not_release_the_manual_choice_but_a_conflicting_one_does() {
        let t0 = Instant::now();
        let sec = Duration::from_secs;
        let printing = |name: Option<&str>, id: Option<i64>| {
            let mut snap = online(t0, Some(job("x.gcode", None)));
            if let Some(j) = snap.state.job.as_mut() {
                j.filename = name.map(str::to_string);
                j.task_id = id;
            }
            snap
        };
        let mut s = visible_screen(t0);
        give_model(&mut s, true);
        cycle(&mut s, &world(printing(Some("a.gcode"), Some(1))), t0);
        assert_eq!(select(&mut s, t0), Outcome::Consumed);
        assert!(s.choice.manual);
        // task_id が欠けた(ファイル名は同じ): 守る
        cycle(&mut s, &world(printing(Some("a.gcode"), None)), t0 + sec(1));
        assert!(
            s.choice.manual,
            "task_id が Some → None になっただけでは解かない"
        );
        // ファイル名が欠けて task_id だけ(同じ値): 守る
        cycle(&mut s, &world(printing(None, Some(1))), t0 + sec(2));
        assert!(s.choice.manual);
        // 両方欠けた(ジョブはある): 守る
        cycle(&mut s, &world(printing(None, None)), t0 + sec(3));
        assert!(s.choice.manual);
        // 欠けていた間に別の task_id が戻った: 直近の task_id = 1 と食い違うので別のジョブ
        cycle(
            &mut s,
            &world(printing(Some("a.gcode"), Some(2))),
            t0 + sec(4),
        );
        assert!(!s.choice.manual, "task_id が Some 同士で違えば別のジョブ");
        // ファイル名が Some 同士で違っても別のジョブ(task_id が欠けていても)
        assert_eq!(select(&mut s, t0), Outcome::Consumed);
        assert!(s.choice.manual);
        cycle(&mut s, &world(printing(Some("b.gcode"), None)), t0 + sec(5));
        assert!(!s.choice.manual, "ファイル名が Some 同士で違えば別のジョブ");
    }

    /// `observe` だけで、その周期の `World` と `now` から `is_empty()` が決まる(`tick` を待たない)。
    #[test]
    fn observe_decides_is_empty_from_the_world_and_now_without_a_tick() {
        let t0 = Instant::now();
        let mut s = PrinterScreen::new(STALE);
        let printing = world(online(t0, Some(job("a.gcode", None))));
        s.observe(&printing, t0);
        assert!(!s.is_empty());
        s.observe(&printing, t0 + Duration::from_secs(STALE));
        assert!(s.is_empty(), "STALE");
        s.observe(&printing, t0);
        assert!(!s.is_empty());
        s.observe(
            &world(offline(online(t0, Some(job("a.gcode", None))), t0)),
            t0,
        );
        assert!(s.is_empty(), "切断");
        s.observe(
            &world(online(t0, Some(job("a.gcode", Some(JobEnd::Finished))))),
            t0,
        );
        assert!(s.is_empty(), "印刷終了");
    }

    fn painted(snap: Option<PrinterSnapshot>, size: (u32, u32)) -> Vec<u8> {
        let t0 = Instant::now();
        let w = match snap {
            Some(p) => world(p),
            None => World {
                wall: Some(wall()),
                ..World::default()
            },
        };
        let mut s = visible_screen(t0);
        cycle(&mut s, &w, t0);
        let mut c = Canvas::new(size.0, size.1);
        let mut t = TextEngine::new("Noto Sans CJK JP");
        let mut ctx = RenderContext {
            canvas: &mut c,
            text: &mut t,
            world: &w,
            covered: false,
            force_overlay: false,
        };
        s.render(&mut ctx);
        c.pixmap.data().to_vec()
    }

    /// どの状態でも、両方の解像度で描ける(落ちない・全部が同じ色にならない)。状態ごとに別の絵になる。
    #[test]
    fn it_draws_every_row_of_the_state_table_at_both_resolutions() {
        let t0 = Instant::now();
        let mut failed = PrinterSnapshot::initial();
        failed.link = Link::Offline {
            since: t0,
            reason: LinkError::Unreachable,
        };
        let rows = [
            None,
            Some(PrinterSnapshot::initial()),
            Some(failed),
            Some(online(t0, Some(job("a.gcode", None)))),
            Some(online(t0, None)),
            Some(with_error(online(t0, Some(job("a.gcode", None))), 1)),
            Some(offline(online(t0, Some(job("a.gcode", None))), t0)),
        ];
        for size in [(2560, 1080), (1920, 1080)] {
            let pics: Vec<Vec<u8>> = rows.iter().map(|r| painted(r.clone(), size)).collect();
            for (i, p) in pics.iter().enumerate() {
                assert!(
                    p.chunks(4).any(|px| px != &p[..4]),
                    "{size:?} 行 {i}: 1 色だけ"
                );
            }
            // 未取得・印刷中・待機中・エラー・切断は、それぞれ別の絵
            for (a, b) in [(0, 3), (3, 4), (3, 5), (3, 6), (1, 2)] {
                assert_ne!(pics[a], pics[b], "{size:?} 行 {a} と {b} が同じ絵");
            }
        }
    }

    // ---- 3D(T6) ----

    use crate::printer::model3mf::{Bbox, LinkHandle, Mesh};

    /// 試験用の 3D(三角形 1 つ。bbox の高さ 10)。`thumb` があれば、その色で塗った 40×30 のサムネイルつき。
    fn model_3d(thumb: Option<[u8; 3]>, mesh: bool) -> Arc<ModelData> {
        let mesh = mesh.then(|| Mesh {
            vertices: vec![
                0.0, 0.0, 0.0, 0.0, 0.0, 1.0, 10.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 10.0, 10.0, 0.0,
                0.0, 1.0,
            ],
            bbox: Bbox {
                min: [0.0, 0.0, 0.0],
                max: [10.0, 10.0, 10.0],
            },
            triangles: 1,
        });
        let thumb = thumb.map(|c| {
            let mut cv = Canvas::new(40, 30);
            cv.clear(miharashi_render::canvas::rgba(c[0], c[1], c[2], 255));
            cv.pixmap
        });
        Arc::new(ModelData::new(mesh, thumb).unwrap())
    }

    fn linked_screen(t0: Instant) -> (PrinterScreen, LinkHandle) {
        let link = ModelLink::detached();
        let handle = link.handle();
        let mut s = PrinterScreen::new(STALE).with_model_link(link);
        // GL が使えるキオスク(ScreenManager が `set_gl_ok(true)` を渡す)
        s.set_gl_ok(true);
        s.on_enter(t0);
        s.set_presentation(true, false, true, t0);
        (s, handle)
    }

    fn printing_world(t0: Instant, name: &str, id: i64) -> World {
        let mut j = job(name, None);
        j.task_id = Some(id);
        world(online(t0, Some(j)))
    }

    /// AC9/AC11: いまのジョブのファイル名を 1 回だけ要求し、読めたものが候補 `Model` になる。ジョブが替われば前のモデルを
    /// 捨てて要求し直し、ジョブが終われば取り下げる。印刷中でなくなれば(STALE)候補から外れるが、要求し直さない。
    #[test]
    fn the_job_name_is_requested_once_and_the_result_becomes_a_candidate() {
        let t0 = Instant::now();
        let sec = Duration::from_secs;
        let (mut s, h) = linked_screen(t0);
        assert!(h.idle());
        let w = printing_world(t0, "a.gcode", 1);
        cycle(&mut s, &w, t0);
        assert_eq!(h.requests(), 1);
        cycle(&mut s, &w, t0 + sec(1));
        assert_eq!(h.requests(), 1, "同じファイル名では要求し直さない");
        assert_eq!(s.cands, [CenterMode::Plain], "読み込み中は Plain");
        // 読めた(サムネイルと 3D): 候補に Model が出て、先頭になる
        h.deliver(Some(model_3d(Some([1, 2, 3]), true)));
        cycle(&mut s, &w, t0 + sec(2));
        assert_eq!(s.cands, [CenterMode::Model, CenterMode::Plain]);
        assert_eq!(s.page(), Some("MODEL"));
        assert_eq!(s.key_labels().select, Some("切替"));
        // STALE(時間だけ進む): 印刷中ではないが、Model を出していてサムネイルがあるので、サムネイルで止めた Model を
        // 1 つだけ残す(切替は出さない)。モデルは持ったままで、要求し直さない
        cycle(&mut s, &w, t0 + sec(STALE));
        assert_eq!(s.cands, [CenterMode::Model]);
        assert_eq!(s.page(), Some("MODEL"));
        assert_eq!(s.key_labels().select, None);
        assert_eq!(h.requests(), 1);
        // ジョブが替わった: 前のモデルを捨てて、新しいファイル名を要求する
        let w2 = printing_world(t0 + sec(STALE), "b.gcode", 2);
        cycle(&mut s, &w2, t0 + sec(STALE + 1));
        assert_eq!(h.requests(), 2);
        assert!(s.model.is_none());
        assert_eq!(s.cands, [CenterMode::Plain]);
        // 読めなかった(None)なら Plain のまま
        h.deliver(None);
        cycle(&mut s, &w2, t0 + sec(STALE + 2));
        assert_eq!(s.cands, [CenterMode::Plain]);
        assert_eq!(s.page(), Some("PLAIN"));
        // ジョブが終わった: 取り下げる
        cycle(
            &mut s,
            &world(online(t0 + sec(STALE), None)),
            t0 + sec(STALE + 3),
        );
        assert!(h.idle());
        assert!(s.model.is_none());
    }

    /// 印刷が始まったあとに `model_dir` に置かれたファイルを拾う: 「ファイルが無い」なら、同じジョブの間 30 秒おきに
    /// 同じ名前で要求し直し、置かれたあとの要求で読めて候補 `Model` が出る。見えていない・消灯中でも続ける。
    #[test]
    fn a_missing_file_is_requested_again_every_30_seconds_until_it_appears() {
        let t0 = Instant::now();
        let sec = Duration::from_secs;
        let (mut s, h) = linked_screen(t0);
        // 印刷中のまま(STALE にならない)ように、周期ごとに新しい `info` の世界を渡す
        let w = |t: u64| printing_world(t0 + sec(t), "late.gcode", 1);
        cycle(&mut s, &w(0), t0);
        assert_eq!(h.requests(), 1);
        // ファイルが無い
        h.deliver_missing();
        cycle(&mut s, &w(1), t0 + sec(1));
        assert_eq!(s.cands, [CenterMode::Plain]);
        assert_eq!(
            h.requests(),
            1,
            "最初の「無い」を受けた直後は要求し直さない"
        );
        // 30 秒たつまでは待つ(受けた時刻から数える)
        cycle(&mut s, &w(30), t0 + sec(30));
        assert_eq!(h.requests(), 1);
        // 消灯中・見えていない間も、30 秒たてば要求し直す
        s.set_presentation(false, false, false, t0 + sec(31));
        cycle(&mut s, &w(31), t0 + sec(31));
        assert_eq!(h.requests(), 2, "30 秒たった: 同じ名前で要求し直す");
        // まだ無い: また 30 秒あとに
        h.deliver_missing();
        cycle(&mut s, &w(32), t0 + sec(32));
        cycle(&mut s, &w(61), t0 + sec(61));
        assert_eq!(h.requests(), 2);
        cycle(&mut s, &w(62), t0 + sec(62));
        assert_eq!(h.requests(), 3);
        // 画面を戻し、ファイルが置かれた: 次の要求で読めて、候補に Model が出る
        s.set_presentation(true, false, true, t0 + sec(63));
        h.deliver(Some(model_3d(Some([1, 2, 3]), true)));
        cycle(&mut s, &w(63), t0 + sec(63));
        assert_eq!(s.cands, [CenterMode::Model, CenterMode::Plain]);
        // 読めたあとは要求し直さない
        for t in [100, 200, 400] {
            cycle(&mut s, &w(t), t0 + sec(t));
        }
        assert_eq!(h.requests(), 3);
        assert_eq!(s.cands, [CenterMode::Model, CenterMode::Plain]);
    }

    /// ファイルはあったが読めなかった(壊れている)ものは、同じジョブの間いつまでも読み直さない。ジョブが替われば
    /// 「無い」の待ちも捨てて、新しい名前を要求する。
    #[test]
    fn an_unreadable_file_is_not_read_again_and_a_new_job_drops_the_retry() {
        let t0 = Instant::now();
        let sec = Duration::from_secs;
        let (mut s, h) = linked_screen(t0);
        let w = printing_world(t0, "broken.gcode", 1);
        cycle(&mut s, &w, t0);
        h.deliver(None);
        for t in [1, 30, 31, 60, 600, 6000] {
            cycle(&mut s, &w, t0 + sec(t));
        }
        assert_eq!(h.requests(), 1, "読めなかったファイルを読み直さない");
        assert_eq!(s.cands, [CenterMode::Plain]);
        // 「無い」の待ちの途中でジョブが替わった: 新しい名前を要求し、前の待ちは持ち越さない
        let w2 = printing_world(t0 + sec(6000), "next.gcode", 2);
        cycle(&mut s, &w2, t0 + sec(6001));
        assert_eq!(h.requests(), 2);
        h.deliver_missing();
        cycle(&mut s, &w2, t0 + sec(6002));
        let w3 = printing_world(t0 + sec(6010), "third.gcode", 3);
        cycle(&mut s, &w3, t0 + sec(6010));
        assert_eq!(h.requests(), 3);
        h.deliver(None);
        cycle(&mut s, &w3, t0 + sec(6040));
        cycle(&mut s, &w3, t0 + sec(6100));
        assert_eq!(
            h.requests(),
            3,
            "前のジョブの「無い」の待ちで要求し直さない"
        );
        // ジョブが終われば、「無い」を待っていても要求し直さない
        let (mut s2, h2) = linked_screen(t0);
        cycle(&mut s2, &w, t0);
        h2.deliver_missing();
        cycle(&mut s2, &w, t0 + sec(1));
        cycle(&mut s2, &world(online(t0 + sec(2), None)), t0 + sec(2));
        cycle(&mut s2, &world(online(t0 + sec(40), None)), t0 + sec(40));
        assert!(h2.idle());
        assert_eq!(h2.requests(), 1);
    }

    /// `model_dir` が無ければ、スレッドも要求も作らない(状態ログの行も変えない)。
    #[test]
    fn without_a_model_dir_nothing_is_started_and_the_stats_line_is_unchanged() {
        let t0 = Instant::now();
        let s = PrinterScreen::new(STALE).with_model_dir("");
        assert!(s.model_link.is_none());
        assert_eq!(s.gl_live_objects(), None);
        let (s, _) = linked_screen(t0);
        assert_eq!(s.gl_live_objects(), Some(0));
    }

    /// `render_composite` の結果の種類(借用を返さないため)。
    fn kind(s: &mut PrinterScreen, w: &World, c: &mut Canvas, covered: bool) -> &'static str {
        let mut t = TextEngine::new("Noto Sans CJK JP");
        let mut ctx = RenderContext {
            canvas: c,
            text: &mut t,
            world: w,
            covered,
            force_overlay: false,
        };
        match s.render_composite(&mut ctx) {
            Composite::Gl(_) => "gl",
            Composite::Canvas => "canvas",
            _ => "other",
        }
    }

    /// 画素(`Canvas` は premultiplied RGBA8)。
    fn px(c: &Canvas, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * c.width() + x) * 4) as usize;
        c.pixmap.data()[i..i + 4].try_into().unwrap()
    }

    /// 中央の枠の真ん中の画素。
    fn frame_center(c: &Canvas) -> (u32, u32) {
        let (x, y, w, h) = layout(c.width(), c.height()).framed().frame;
        ((x + w / 2.0) as u32, (y + h / 2.0) as u32)
    }

    /// AC9: `Composite::Gl` を返すのは、Model を出していて・印刷中で・3D が読めていて・エラーのカードを開いていない
    /// ときだけ。そのほか(サムネイルだけ・カードを開いている・GL が使えなくなった・Plain を選んだ・STALE)は下地だけ。
    /// サムネイルの無い 3D は、GL が描くので空の枠を出す。エラーのカードが開いたら GL は描かないので、枠を残さず
    /// 通常の表示に戻る。畳めば枠が戻る。
    #[test]
    fn a_model_without_a_thumbnail_returns_to_plain_while_the_error_card_is_open() {
        let t0 = Instant::now();
        let w = printing_world(t0, "a.gcode", 1);
        let mut c = Canvas::new(1920, 1080);
        let (mut s, h) = linked_screen(t0);
        cycle(&mut s, &w, t0);
        h.deliver(Some(model_3d(None, true)));
        cycle(&mut s, &w, t0);
        assert_eq!(kind(&mut s, &w, &mut c, false), "gl");
        assert!(matches!(s.center_view(), CenterView::Framed(_)));
        let mut err = printing_world(t0, "a.gcode", 1);
        err = world(with_error((*err.printer.clone().unwrap()).clone(), 1));
        cycle(&mut s, &err, t0);
        assert!(s.open_card().is_some());
        assert_eq!(kind(&mut s, &err, &mut c, false), "canvas");
        assert!(matches!(s.center_view(), CenterView::Plain));
        assert_eq!(select(&mut s, t0), Outcome::Consumed, "たたむ");
        cycle(&mut s, &err, t0);
        assert_eq!(kind(&mut s, &err, &mut c, false), "gl");
        assert!(matches!(s.center_view(), CenterView::Framed(_)));
    }

    #[test]
    fn gl_is_returned_only_while_the_3d_is_shown_and_the_error_card_is_closed() {
        let t0 = Instant::now();
        let w = printing_world(t0, "a.gcode", 1);
        let mut c = Canvas::new(1920, 1080);
        // 3D とサムネイル
        let (mut s, h) = linked_screen(t0);
        cycle(&mut s, &w, t0);
        h.deliver(Some(model_3d(Some([10, 200, 30]), true)));
        cycle(&mut s, &w, t0);
        assert_eq!(kind(&mut s, &w, &mut c, false), "gl");
        assert!(s.scene_animating(), "見えていて点灯中で覆われていない");
        // 覆われている(アラート・メニュー)間は Gl を返さず、回転も止まる。下地だけを描いて、manager が上に重ねる。
        // 覆いが外れれば、Gl を返す
        s.set_presentation(true, true, true, t0);
        assert_eq!(kind(&mut s, &w, &mut c, true), "canvas");
        assert!(!s.scene_animating());
        assert!(!s.scene_has_input(), "覆われている間は場面に入力を渡さない");
        s.set_presentation(true, false, true, t0);
        assert_eq!(kind(&mut s, &w, &mut c, false), "gl");
        // 手で Plain にすると、3D は出さない(下地はサムネイルでなく Plain)
        select(&mut s, t0);
        assert_eq!(s.page(), Some("PLAIN"));
        assert_eq!(kind(&mut s, &w, &mut c, false), "canvas");
        assert!(!s.scene_animating());
        select(&mut s, t0);
        assert_eq!(s.page(), Some("MODEL"));
        assert_eq!(kind(&mut s, &w, &mut c, false), "gl");
        // GL が使えなくなった(release された): 下地(サムネイル)だけ。3D は出さない
        s.released.set(true);
        cycle(&mut s, &w, t0);
        assert_eq!(kind(&mut s, &w, &mut c, false), "canvas");
        assert_eq!(
            s.cands,
            [CenterMode::Model, CenterMode::Plain],
            "サムネイルは残る"
        );
        // GL の失敗のあと(ScreenManager が `set_gl_ok(false)` を渡す): サムネイルがあれば Model・Plain の 2 つで、
        // 5 キーとラベルが合う
        s.set_gl_ok(false);
        cycle(&mut s, &w, t0);
        assert_key_labels_match_actions(&mut s, t0);
        s.set_gl_ok(true);
        s.released.set(false);
        cycle(&mut s, &w, t0);
        // エラーのカードを開いている間は Gl を返さない。畳めば戻る
        let mut err = printing_world(t0, "a.gcode", 1);
        err = world(with_error((*err.printer.clone().unwrap()).clone(), 1));
        cycle(&mut s, &err, t0);
        assert!(s.open_card().is_some());
        assert_eq!(kind(&mut s, &err, &mut c, false), "canvas");
        assert!(!s.scene_animating());
        assert_eq!(select(&mut s, t0), Outcome::Consumed, "たたむ");
        cycle(&mut s, &err, t0);
        assert_eq!(kind(&mut s, &err, &mut c, false), "gl");
        // 消灯中・見えていないときは回転を止める
        s.set_presentation(true, false, false, t0);
        assert!(!s.scene_animating());
        s.set_presentation(false, false, true, t0);
        assert!(!s.scene_animating());
        s.set_presentation(true, false, true, t0);
        // STALE: 印刷中ではないので 3D は出さない(下地だけ)。サムネイルで止めた Model が残る
        cycle(&mut s, &w, t0 + Duration::from_secs(STALE));
        assert_eq!(kind(&mut s, &w, &mut c, false), "canvas");
        assert_eq!(s.cands, [CenterMode::Model]);
        // サムネイルだけのモデル(3D なし)は、いつも下地だけ
        let (mut s, h) = linked_screen(t0);
        cycle(&mut s, &w, t0);
        h.deliver(Some(model_3d(Some([10, 200, 30]), false)));
        cycle(&mut s, &w, t0);
        assert_eq!(s.page(), Some("MODEL"));
        assert_eq!(kind(&mut s, &w, &mut c, false), "canvas");
        assert!(!s.scene_animating());
    }

    /// STALE(`Online` のまま最後の `info` から `stale_secs`): `is_empty()` は真のまま(巡回の判定は鮮度のまま)。
    /// 直前に Model を出していて、サムネイルがあれば、サムネイルで止めた Model が 1 つだけ残る(切替・カメラは出さない)。
    /// サムネイルが無い 3D・手で Plain を選んでいた・切断は Plain。印刷中に戻れば、Model が先頭に戻る。
    #[test]
    fn stale_keeps_the_model_only_as_a_still_thumbnail() {
        let t0 = Instant::now();
        let sec = Duration::from_secs;
        let w = printing_world(t0, "a.gcode", 1);
        // サムネイルあり: 直前の Model を、サムネイルで止めて残す
        let (mut s, h) = linked_screen(t0);
        cycle(&mut s, &w, t0);
        h.deliver(Some(model_3d(Some([10, 200, 30]), true)));
        cycle(&mut s, &w, t0);
        assert_eq!(s.page(), Some("MODEL"));
        cycle(&mut s, &w, t0 + sec(STALE));
        assert!(s.is_empty(), "STALE は巡回では飛ばす(鮮度のまま)");
        assert!(!s.state.printing);
        assert_eq!(s.cands, [CenterMode::Model]);
        assert_eq!(s.page(), Some("MODEL"));
        assert_eq!(s.key_labels().select, None, "切替は出さない");
        assert_eq!(select(&mut s, t0 + sec(STALE)), Outcome::Ignored);
        assert_key_labels_match_actions(&mut s, t0 + sec(STALE));
        assert_eq!(s.page(), Some("MODEL"), "5 キーで動かない");
        let mut c = Canvas::new(1920, 1080);
        assert_eq!(kind(&mut s, &w, &mut c, false), "canvas", "3D は止める");
        let (x, y) = frame_center(&c);
        let p = px(&c, x, y);
        assert!(
            p[1] > 40 && p[1] > p[0].saturating_mul(2),
            "止めたサムネイル: {p:?}"
        );
        assert!(!s.scene_animating());
        // 新しい info が届いて印刷中に戻る: Model が先頭、切替も戻る
        let live = printing_world(t0 + sec(STALE), "a.gcode", 1);
        cycle(&mut s, &live, t0 + sec(STALE));
        assert_eq!(s.cands, [CenterMode::Model, CenterMode::Plain]);
        // 切断(Offline): Plain だけ
        let off = offline((*w.printer.clone().unwrap()).clone(), t0 + sec(STALE));
        cycle(&mut s, &world(off), t0 + sec(STALE + 1));
        assert_eq!(s.cands, [CenterMode::Plain]);
        assert_eq!(s.page(), Some("PLAIN"));
        // サムネイルが無い 3D は、STALE では Plain
        let (mut s, h) = linked_screen(t0);
        cycle(&mut s, &w, t0);
        h.deliver(Some(model_3d(None, true)));
        cycle(&mut s, &w, t0);
        assert_eq!(s.page(), Some("MODEL"));
        cycle(&mut s, &w, t0 + sec(STALE));
        assert_eq!(s.cands, [CenterMode::Plain]);
        assert_eq!(s.page(), Some("PLAIN"));
        // 手で Plain を選んでいた: STALE でも Plain のまま(Model に戻さない)
        let (mut s, h) = linked_screen(t0);
        cycle(&mut s, &w, t0);
        h.deliver(Some(model_3d(Some([10, 200, 30]), true)));
        cycle(&mut s, &w, t0);
        select(&mut s, t0);
        assert_eq!(s.page(), Some("PLAIN"));
        cycle(&mut s, &w, t0 + sec(STALE));
        assert_eq!(s.page(), Some("PLAIN"));
        assert_eq!(s.cands, [CenterMode::Plain]);
    }

    /// CPU で起動したとき(GL が使えない)は、サムネイルの無い 3D は候補に残らず、GL が使えるようになれば候補になる。
    #[test]
    fn a_mesh_only_model_is_not_a_candidate_without_gl() {
        let t0 = Instant::now();
        let w = printing_world(t0, "a.gcode", 1);
        let (mut s, h) = linked_screen(t0);
        s.set_gl_ok(false);
        cycle(&mut s, &w, t0);
        h.deliver(Some(model_3d(None, true)));
        cycle(&mut s, &w, t0);
        assert_eq!(s.cands, [CenterMode::Plain]);
        assert_eq!(s.page(), Some("PLAIN"));
        assert_eq!(s.key_labels().select, None);
        assert_key_labels_match_actions(&mut s, t0);
        assert_eq!(s.page(), Some("PLAIN"), "5 キーで MODEL に移らない");
        // サムネイルがあれば、GL が無くても Model(サムネイル)
        let (mut s, h) = linked_screen(t0);
        s.set_gl_ok(false);
        cycle(&mut s, &w, t0);
        h.deliver(Some(model_3d(Some([10, 200, 30]), true)));
        cycle(&mut s, &w, t0);
        assert_eq!(s.cands, [CenterMode::Model, CenterMode::Plain]);
        assert_key_labels_match_actions(&mut s, t0);
        // GL が使えると知らされれば、3D だけのモデルも候補になる
        let (mut s, h) = linked_screen(t0);
        s.set_gl_ok(false);
        cycle(&mut s, &w, t0);
        h.deliver(Some(model_3d(None, true)));
        cycle(&mut s, &w, t0);
        s.set_gl_ok(true);
        cycle(&mut s, &w, t0);
        assert_eq!(s.cands, [CenterMode::Model, CenterMode::Plain]);
    }

    /// GL の失敗の通知(`set_gl_ok(false)`)は、次の `observe` を待たずに候補・`5` キー・ラベル・`page()` に効く
    /// (実行ループはキー入力が tick より先)。GL が戻れば、すぐ候補が戻る。
    #[test]
    fn a_gl_change_updates_the_candidates_before_the_next_observe() {
        let t0 = Instant::now();
        let w = printing_world(t0, "a.gcode", 1);
        // 3D だけ(サムネイルなし): GL が失敗すると、直後から MODEL ではない
        let (mut s, h) = linked_screen(t0);
        cycle(&mut s, &w, t0);
        h.deliver(Some(model_3d(None, true)));
        cycle(&mut s, &w, t0);
        assert_eq!(s.page(), Some("MODEL"));
        assert_eq!(s.key_labels().select, Some("切替"));
        s.set_gl_ok(false);
        assert_eq!(s.cands, [CenterMode::Plain]);
        assert_eq!(s.page(), Some("PLAIN"));
        assert_eq!(s.key_labels().select, None);
        assert_eq!(select(&mut s, t0), Outcome::Ignored);
        assert_eq!(s.page(), Some("PLAIN"));
        // 描く前にも、ラベルと値が作り直される(次の tick で MODEL の絵に戻らない)
        cycle(&mut s, &w, t0);
        assert_eq!(s.page(), Some("PLAIN"));
        // GL が戻れば、すぐ候補に戻る
        s.set_gl_ok(true);
        assert_eq!(s.cands, [CenterMode::Model, CenterMode::Plain]);
        assert_eq!(s.page(), Some("MODEL"));
        assert_eq!(s.key_labels().select, Some("切替"));
        // 手で MODEL を選んでいても、候補から消えれば Plain へ移る
        assert_eq!(select(&mut s, t0), Outcome::Consumed);
        assert_eq!(s.page(), Some("PLAIN"));
        assert_eq!(select(&mut s, t0), Outcome::Consumed);
        assert_eq!(s.page(), Some("MODEL"));
        s.set_gl_ok(false);
        assert_eq!(s.page(), Some("PLAIN"));
        assert_key_labels_match_actions(&mut s, t0);
        // 同じ値を渡しても何も変わらない(手の選択を壊さない)
        let (mut s, h) = linked_screen(t0);
        cycle(&mut s, &w, t0);
        h.deliver(Some(model_3d(Some([10, 200, 30]), true)));
        cycle(&mut s, &w, t0);
        assert_eq!(select(&mut s, t0), Outcome::Consumed);
        assert_eq!(s.page(), Some("PLAIN"));
        s.set_gl_ok(true);
        assert_eq!(s.page(), Some("PLAIN"));
    }

    /// 下地: サムネイルがあれば中央の枠にサムネイルが出る(Gl を返すときも、CPU の `render` でも)。
    /// サムネイルが無い 3D は、GL の経路では枠だけ、CPU の経路では元の案 2(Plain)。
    #[test]
    fn the_base_shows_the_thumbnail_and_falls_back_to_plain_without_gl() {
        let t0 = Instant::now();
        let w = printing_world(t0, "a.gcode", 1);
        let green = [10, 200, 30, 255];
        // サムネイルあり: GL の経路(Gl の下地)も CPU の経路も、枠の真ん中がサムネイルの色
        let (mut s, h) = linked_screen(t0);
        cycle(&mut s, &w, t0);
        h.deliver(Some(model_3d(Some([10, 200, 30]), true)));
        cycle(&mut s, &w, t0);
        let mut c = Canvas::new(1920, 1080);
        assert_eq!(kind(&mut s, &w, &mut c, false), "gl");
        let (x, y) = frame_center(&c);
        assert_eq!(px(&c, x, y), green, "Gl の下地にサムネイル");
        let mut c2 = Canvas::new(1920, 1080);
        let mut t = TextEngine::new("Noto Sans CJK JP");
        s.render(&mut RenderContext {
            canvas: &mut c2,
            text: &mut t,
            world: &w,
            covered: false,
            force_overlay: false,
        });
        assert_eq!(px(&c2, x, y), green, "CPU の経路もサムネイル");
        // サムネイルなしの 3D
        let (mut s, h) = linked_screen(t0);
        cycle(&mut s, &w, t0);
        h.deliver(Some(model_3d(None, true)));
        cycle(&mut s, &w, t0);
        assert_eq!(s.page(), Some("MODEL"));
        let mut gl = Canvas::new(1920, 1080);
        assert_eq!(kind(&mut s, &w, &mut gl, false), "gl");
        assert_eq!(
            px(&gl, x, y),
            [10, 16, 26, 255],
            "GL の経路: 枠(背景色)だけ。3D は GL が描く"
        );
        let mut cpu = Canvas::new(1920, 1080);
        s.render(&mut RenderContext {
            canvas: &mut cpu,
            text: &mut t,
            world: &w,
            covered: false,
            force_overlay: false,
        });
        // 基準: モデルを持たない画面を同じ時刻・同じ World で描いたもの
        let mut base = visible_screen(t0);
        cycle(&mut base, &w, t0);
        let mut want = Canvas::new(1920, 1080);
        base.render(&mut RenderContext {
            canvas: &mut want,
            text: &mut t,
            world: &w,
            covered: false,
            force_overlay: false,
        });
        assert!(
            cpu.pixmap.data() == want.pixmap.data(),
            "CPU の経路は、モデルが無いときの Plain と同じ絵"
        );
    }

    /// 3D を重ねている間は、下地の Canvas を 10 fps で描き直さない(同じ絵なら前回のまま)。
    /// `invalidate`・Canvas を返した直後・描く値が変わったときは描き直す。
    #[test]
    fn the_base_canvas_is_not_repainted_every_frame_while_the_3d_runs() {
        let t0 = Instant::now();
        let w = printing_world(t0, "a.gcode", 1);
        let (mut s, h) = linked_screen(t0);
        cycle(&mut s, &w, t0);
        h.deliver(Some(model_3d(Some([10, 200, 30]), true)));
        cycle(&mut s, &w, t0);
        let mut c = Canvas::new(640, 360);
        let mark = |c: &mut Canvas| c.pixmap.data_mut()[..4].copy_from_slice(&[1, 2, 3, 255]);
        assert_eq!(kind(&mut s, &w, &mut c, false), "gl");
        s.mark_drawn();
        mark(&mut c);
        for _ in 0..3 {
            assert_eq!(kind(&mut s, &w, &mut c, false), "gl");
            s.mark_drawn();
        }
        assert_eq!(px(&c, 0, 0), [1, 2, 3, 255], "描き直していない");
        // 前の Gl が実際に描かれなかった(GL が外された)なら、描き直す
        assert_eq!(kind(&mut s, &w, &mut c, false), "gl"); // 前が描かれたので、描き直さない
        assert_eq!(px(&c, 0, 0), [1, 2, 3, 255]);
        assert_eq!(kind(&mut s, &w, &mut c, false), "gl"); // 前が描かれていない(draw の成功が無い)
        assert_ne!(
            px(&c, 0, 0),
            [1, 2, 3, 255],
            "描かれたことが確かめられないフレームのあとは描き直す"
        );
        s.mark_drawn();
        mark(&mut c);
        // 全部を描き直させる(アラートの演出など)と、描き直す
        s.invalidate();
        assert_eq!(kind(&mut s, &w, &mut c, false), "gl");
        s.mark_drawn();
        assert_ne!(px(&c, 0, 0), [1, 2, 3, 255]);
        // Canvas を返したフレーム(manager が位置をずらす・アラートを描く)のあとは、描き直す
        mark(&mut c);
        assert!(s.scene_has_input(), "Gl を返している間は入力を持つ");
        s.released.set(true);
        assert_eq!(kind(&mut s, &w, &mut c, false), "canvas");
        assert!(
            !s.scene_has_input(),
            "Gl を返さないときは、古いモデルを場面に持たせない"
        );
        s.released.set(false);
        assert_eq!(kind(&mut s, &w, &mut c, false), "gl");
        assert_ne!(
            px(&c, 0, 0),
            [1, 2, 3, 255],
            "Canvas のあとの Gl は描き直す"
        );
        // 描く値が変わった(進捗)ら描き直す
        mark(&mut c);
        let mut j = job("a.gcode", None);
        j.progress = Some(77);
        let mut p = online(t0, Some(j));
        p.generation = 2;
        let w2 = world(p);
        cycle(&mut s, &w2, t0 + Duration::from_secs(2));
        assert_eq!(kind(&mut s, &w2, &mut c, false), "gl");
        assert_ne!(px(&c, 0, 0), [1, 2, 3, 255]);
    }

    /// 回転の時間は、見えていて点灯中で覆われていない間だけ進む。復帰でまとめて進まない。10 fps。
    #[test]
    fn the_rotation_clock_runs_only_while_shown_lit_and_uncovered() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let w = printing_world(t0, "a.gcode", 1);
        let (mut s, h) = linked_screen(t0);
        s.set_presentation(false, false, true, t0);
        cycle(&mut s, &w, t0);
        h.deliver(Some(model_3d(Some([1, 2, 3]), true)));
        cycle(&mut s, &w, at(10));
        assert_eq!(s.active, Duration::ZERO, "見えていない間は進まない");
        s.set_presentation(true, false, true, at(10));
        cycle(&mut s, &w, at(12));
        assert_eq!(s.active, Duration::from_secs(2));
        s.set_presentation(true, true, true, at(13)); // 覆われた
        cycle(&mut s, &w, at(50));
        assert_eq!(s.active, Duration::from_secs(3));
        s.set_presentation(true, false, false, at(50)); // 消灯
        cycle(&mut s, &w, at(90));
        assert_eq!(s.active, Duration::from_secs(3));
        s.set_presentation(true, false, true, at(90)); // 復帰: 跳ばない
        assert_eq!(s.active, Duration::from_secs(3));
        cycle(&mut s, &w, at(91));
        assert_eq!(s.active, Duration::from_secs(4));
        assert_eq!(s.frame_interval(), Some(Duration::from_millis(100)));
        assert!(!s.needs_gl(), "GL が無くても画面は出す");
    }

    /// GL が使えなくなったあと(`release`)、サムネイルが無い 3D は候補から外れ、サムネイルがある 3D は残る(ラベルは変わる)。
    #[test]
    fn after_gl_is_gone_a_3d_without_a_thumbnail_leaves_the_candidates() {
        let t0 = Instant::now();
        let w = printing_world(t0, "a.gcode", 1);
        for (thumb, stays) in [(None, false), (Some([1, 2, 3]), true)] {
            let (mut s, h) = linked_screen(t0);
            cycle(&mut s, &w, t0);
            h.deliver(Some(model_3d(thumb, true)));
            cycle(&mut s, &w, t0);
            assert_eq!(s.cands[0], CenterMode::Model);
            s.released.set(true);
            cycle(&mut s, &w, t0 + Duration::from_secs(1));
            assert_eq!(s.cands[0] == CenterMode::Model, stays, "thumb={thumb:?}");
        }
    }

    /// 印刷済みの割合と色: 全層が分からなければ全部を薄く(None)、色は使用中のスロット(無ければ既定)。
    #[test]
    fn the_layer_ratio_and_the_color_come_from_the_job_and_the_loaded_slot() {
        use crate::printer::report::{AceBox, AceSlot, Drying};
        let t0 = Instant::now();
        let mut snap = online(t0, Some(job("a.gcode", None)));
        assert_eq!(layer_ratio(&snap), Some(0.1));
        if let Some(j) = snap.state.job.as_mut() {
            j.total_layers = Some(0);
        }
        assert_eq!(layer_ratio(&snap), None, "total_layers = 0 なら全部を薄く");
        if let Some(j) = snap.state.job.as_mut() {
            j.total_layers = Some(10);
            j.curr_layer = Some(99);
        }
        assert_eq!(layer_ratio(&snap), Some(1.0), "超えても 1");
        let slot = |index: u8, color: Option<[u8; 3]>, status: Option<u8>| AceSlot {
            index,
            material: None,
            color,
            status,
        };
        let ace = |loaded: Option<u8>, slots: Vec<AceSlot>| AceBox {
            id: 0,
            feed_code: None,
            loaded_slot: loaded,
            temp: None,
            drying: Drying::default(),
            slots,
        };
        assert_eq!(loaded_color(&snap), DEFAULT_COLOR, "箱が無い");
        snap.state.ace = vec![ace(
            Some(2),
            vec![
                slot(1, Some([9, 9, 9]), None),
                slot(2, Some([1, 2, 3]), None),
            ],
        )];
        assert_eq!(loaded_color(&snap), [1, 2, 3]);
        snap.state.ace = vec![ace(None, vec![slot(0, Some([1, 2, 3]), None)])];
        assert_eq!(loaded_color(&snap), DEFAULT_COLOR, "使用中が無い");
        snap.state.ace = vec![ace(Some(0), vec![slot(0, Some([0, 0, 0]), None)])];
        assert_eq!(loaded_color(&snap), DEFAULT_COLOR, "黒(抜いた直後の値)");
        snap.state.ace = vec![ace(Some(0), vec![slot(0, Some([1, 2, 3]), Some(7))])];
        assert_eq!(loaded_color(&snap), DEFAULT_COLOR, "空のスロット");
        snap.state.ace = vec![ace(Some(3), vec![slot(0, Some([1, 2, 3]), None)])];
        assert_eq!(loaded_color(&snap), DEFAULT_COLOR, "スロットの情報が無い");
    }

    /// 3D の領域は、どちらの解像度でも中央の枠の内側に収まる(枠線を覆わない)。
    #[test]
    fn the_3d_region_stays_inside_the_center_frame_at_both_resolutions() {
        for (w, h) in [(2560, 1080), (1920, 1080)] {
            let r = model_region(w, h);
            let (fx, fy, fw, fh) = layout(w, h).framed().frame;
            assert!(r.w > 100 && r.h > 100, "{r:?}");
            assert!(r.x as f32 > fx && r.y as f32 > fy, "{r:?}");
            let (right, bottom) = ((r.x + r.w) as f32, (r.y + r.h) as f32);
            assert!(right < fx + fw && bottom < fy + fh, "{r:?}");
            assert!(r.x + r.w <= w && r.y + r.h <= h);
        }
    }
}

#[cfg(test)]
#[path = "printer_camera_tests.rs"]
mod camera_tests;
