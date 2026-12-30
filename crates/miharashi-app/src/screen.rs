//! 実行ループ(runtime)と画面ロジックの境界。runtime は `App` だけを知る。
//! `App` を実装する `ScreenManager`(app/manager.rs)と、個々の画面(`Screen`)の契約もここに置く
//! (docs/DESIGN-screen-interface.md §3)。
use image::DynamicImage;
pub use miharashi_glscene::{GlScene, Region};
use miharashi_render::aircraft::RadarGeom;
use miharashi_render::photo_layout::PhotoLayout;
use miharashi_render::screens::Snapshot;
use miharashi_render::{Canvas, Pixmap, TextEngine};
use std::time::{Duration, Instant};

/// 画面の識別子。操作パネルとの約束なので、決めたら変えない(docs/DESIGN-screens.md §2)。
pub type ScreenId = &'static str;

/// 画面に渡す操作(ScreenManager が共通操作を取り除いたあとの意味)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenAction {
    /// 5: 決定・詳細(状況画面のページ切替)
    Select,
    /// 前の項目(写真画面の前の写真)
    Up,
    /// 次の項目(写真画面の次の写真)
    Down,
}

/// 画面が操作を受けた結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// 画面が処理した
    Consumed,
    /// 画面では使わない(ScreenManager が共通操作として扱う)
    Ignored,
}

/// 写真フィードの状態。写真画面が書き、状況画面の HEALTH と操作パネルが読む。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FeedState {
    /// 状況画面の HEALTH に出す状態("online" / "再接続中")。まだ何も届いていなければ None
    pub status: Option<&'static str>,
    /// 写真の (何枚目, 全体の枚数)。まだ写真が無ければ None
    pub position: Option<(usize, usize)>,
    /// 取得元に接続できているか
    pub online: bool,
    /// 接続できないときの知らせ(状態ログの feed=)
    pub notice: Option<String>,
}

/// 画面が読む共有データ。書くのは ScreenManager と Provider だけで、画面は読むだけ。
#[derive(Default)]
pub struct World {
    /// 実測値と時刻(日付・時刻は 1 秒ごとに ScreenManager が設定する)
    pub system: Snapshot,
    pub photo_feed: FeedState,
    /// T3 Agent 一覧。接続(`primary` と `extra_servers`)ごとに 1 要素。AgentProvider が更新し、画面は読むだけ。
    pub agents: Vec<crate::agents::ServerSnapshot>,
    /// だいだい画面の最新のフィード(カードは期限の確認前)。DaidaiProvider が更新し、画面は読むだけ。
    pub daidai: crate::daidai::DaidaiSnapshot,
    /// ローカル LLM の最新値(`[llm]`)。LlmProvider が更新し、画面は読むだけ。
    pub llm: crate::llm::LlmSnapshot,
    /// 3D プリンタの最新の状態(`[printer] enabled` のときだけ Some)。PrinterProvider が世代が変わったときだけ
    /// `Arc` を差し替え、画面は読むだけ。
    pub printer: Option<std::sync::Arc<crate::printer::PrinterSnapshot>>,
    /// 今の壁時計。ScreenManager が毎周期書く(`png` の fixture と動画の書き出しでは固定・仮想の時刻)。
    /// 画面は `Local::now()` を直接読まず、これを読む(None は ScreenManager を通さない試験だけ)。
    pub wall: Option<chrono::DateTime<chrono::Local>>,
}

impl World {
    /// 壁時計。ScreenManager が書いていなければ実時刻。
    pub fn wall(&self) -> chrono::DateTime<chrono::Local> {
        self.wall.unwrap_or_else(chrono::Local::now)
    }
}

/// 取得した値を `World` に写す。毎周期呼ぶので、ブロックしない。
pub trait Provider {
    fn update(&mut self, world: &mut World);
}

/// 描画に必要なものをまとめて画面に渡す。
pub struct RenderContext<'a> {
    pub canvas: &'a mut Canvas,
    pub text: &'a mut TextEngine,
    pub world: &'a World,
    /// アラートかメニューを重ねるか。重ねるときは ScreenManager が画面の上に描く
    pub covered: bool,
    /// GPU 経路の重ね絵を描き直させる(アラートが開いた・閉じた、キーが押された)
    pub force_overlay: bool,
}

/// 登録する画面 1 つ。画面の中の状態(ページ、写真)と、画面の中の操作、描画を受け持つ。
pub trait Screen {
    fn id(&self) -> ScreenId;
    fn title(&self) -> &'static str;
    /// 表示される直前。
    fn on_enter(&mut self, _now: Instant) {}
    /// 別の画面へ移る直前。
    fn on_leave(&mut self, _now: Instant) {}
    /// 画面が見えているか、上にアラート/メニューがあるか、出力が点灯中か。
    /// 非表示中もデータは取り込むが、復帰時に演出をまとめて再生しない。
    fn set_presentation(
        &mut self,
        _visible: bool,
        _covered: bool,
        _display_on: bool,
        _now: Instant,
    ) {
    }
    /// 表示中かどうかに関係なく、毎周期呼ぶ(写真の受信など)。
    /// 戻り値: 再描画が必要か(表示中の画面のものだけ使う)。
    fn tick(&mut self, _world: &World, _now: Instant) -> bool {
        false
    }
    /// 画面の中の操作。
    fn handle_action(&mut self, _action: ScreenAction, _now: Instant) -> Outcome {
        Outcome::Ignored
    }
    /// 今 5・8・2 を押すと何が起きるか(操作パネルのボタンのラベル)。`handle_action` で何もしないキーは None。
    fn key_labels(&self) -> KeyLabels {
        KeyLabels::default()
    }
    /// CPU で完成画面を描く。
    fn render(&mut self, ctx: &mut RenderContext<'_>);
    /// GPU 経路(`App::render_composite`)の描画。既定は `render` と同じで、Canvas が完成画面になる。
    fn render_composite(&mut self, ctx: &mut RenderContext<'_>) -> Composite<'_> {
        self.render(ctx);
        Composite::Canvas
    }
    /// 演出などで別のものを描いたあと、次の描画で全部を描き直させる(GPU 経路の背景や重ね絵)。
    fn invalidate(&mut self) {}
    /// 毎フレーム動かし続けているか(`App::animating`)。
    fn animating(&self) -> bool {
        false
    }
    /// GL が使えないと意味がない画面(3D だけの画面)。true なら、GL が使えない・3D が失敗した画面は
    /// `render_composite` でなく `render`(CPU の案内)で描き、自動巡回では飛ばす(docs/DESIGN-screen-plugin-v2.md §6)。
    /// GL の可否は ScreenManager が判断する(`needs_gl` の画面の描き分けは、画面に任せない)。
    fn needs_gl(&self) -> bool {
        false
    }
    /// この画面の 3D を GL で出せるか(ScreenManager が、GL が使えて、その画面の 3D が失敗していないときに真)。
    /// 周期の最初(`observe` より前)と、GL の可否が変わったときに渡す。`needs_gl` が偽でも、GL が無いときは 3D を
    /// 出せないのに、3D だけで中央の候補を作る画面(プリンタの `Model`)が、最初の候補決めからこれを使う。
    /// 描き分けは今までどおり ScreenManager が決める(これは候補・ラベルを決めるための通知だけ)。
    fn set_gl_ok(&mut self, _ok: bool) {}
    /// この画面が持つ `GlScene`(終了時の解放用)。`render_composite` が `Composite::Gl` で返す `scene` と同じもの。
    fn gl_scene(&mut self) -> Option<&mut dyn GlScene> {
        None
    }
    /// 3D が動き続けるか。`animating()` / `tick` とは分ける: ScreenManager が、GL が使えて失敗していない
    /// 点灯中のときだけ、`animating()` と `tick` の戻り値に足す(CPU 経路や失敗中に、動かない画面を描き直させない。§10)。
    fn scene_animating(&self) -> bool {
        false
    }
    /// 動き続ける間の描画の間隔の下限。None は表示の完了待ち(vsync)だけで間隔をとる。
    /// runtime が表示の完了後に残りを待つ(docs/DESIGN-screen-plugin-v2.md §10)。
    fn frame_interval(&self) -> Option<Duration> {
        None
    }
    /// 場面が今持っている GL オブジェクトの数(作成 − 削除。§3.3)。3D を持たない画面は None。
    fn gl_live_objects(&self) -> Option<i64> {
        None
    }
    /// その周期の `World` と `now` から、`is_empty` などの派生の状態を先に決める(周期の最初の Provider の取り込みの
    /// 直後、自動巡回の判定より前に `ScreenManager` が呼ぶ)。`tick` は画面の描き直しの判断もするので巡回のあとに走る。
    /// 巡回の判定が 1 周期前の値を見ないように、`is_empty` が `World` に左右される画面だけが持つ。
    fn observe(&mut self, _world: &World, _now: Instant) {}
    /// 出すものが無いか(自動巡回の `skip_if_empty`。航空機の画面で半径内に機体がいないとき)。
    fn is_empty(&self) -> bool {
        false
    }
    /// 操作パネルに出す画面の中のページ名(状況画面の OVERVIEW / DETAILS)。
    fn page(&self) -> Option<&'static str> {
        None
    }
    /// 状態ログに足す `k=v`(写真画面の photo=12)。表示中かどうかに関係なく出す。
    fn stats(&self, _out: &mut Vec<(&'static str, String)>) {}
    /// 状態ログの行の末尾側に足す `k=v`。`tools/soak_summary.py` は `photo`・`aircraft`・`feed`・`cpu` の並びを
    /// 前提にするので、あとから足す項目(`stats` の位置に入れると並びが崩れるもの)はこちらに出す。
    fn stats_tail(&self, _out: &mut Vec<(&'static str, String)>) {}
}

/// 画面ロジックに渡すキー操作(テンキーと操作パネルで共通。docs/DESIGN-screens.md §4.1)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyPress {
    /// 4: 前の画面
    Prev,
    /// 6: 次の画面
    Next,
    /// 5: 決定・詳細
    Select,
    /// 8: 前の項目
    Up,
    /// 2: 次の項目
    Down,
    /// 0: メニュー
    Menu,
}

/// runtime から見た画面ロジック。
pub trait App {
    /// キー入力を処理する。戻り値: 再描画が必要か。
    fn on_key(&mut self, key: KeyPress) -> bool;
    /// 実行ループから毎周期呼ぶ。戻り値: 再描画が必要か。
    fn tick(&mut self, now: Instant) -> bool;
    fn render(&mut self, canvas: &mut Canvas);
    /// GPU 経路(renderer = gles)の描画。写真の合成を GPU に任せられる画面は `Composite::Photo` を返し、
    /// `canvas` には透明背景の重ね絵だけを描く。既定は `render` と同じで、Canvas が完成画面になる。
    /// PoC-005 PR3 の内部用。#5 で画面の API が決まったら合わせる。
    fn render_composite(&mut self, canvas: &mut Canvas) -> Composite<'_> {
        self.render(canvas);
        Composite::Canvas
    }
    /// 毎フレーム動かし続けている画面か(航空機の画面の回る線)。true の間、実行ループは待ちを入れず、
    /// 表示の完了待ち(vsync)だけで間隔をとる。
    fn animating(&self) -> bool {
        false
    }
    /// 動き続けている間の描画の間隔の下限(`Screen::frame_interval`)。None なら vsync だけ。
    fn frame_interval(&self) -> Option<Duration> {
        None
    }
    /// 持っているすべての `GlScene`(終了時の解放用)。runtime が `drop(display)` の前に集めて `release` を呼ばせる。
    fn gl_scenes(&mut self) -> Vec<&mut dyn GlScene> {
        Vec::new()
    }
    /// 3D の描画が失敗した(panic・`Err`・GL エラー)。その場面の `release` は表示側で済んでいる。
    /// 今出していた画面を GL 失敗の扱いにする(再起動まで 3D を出さない)。キオスクは止めない。
    fn report_scene_failure(&mut self, _msg: &str) {}
    /// 画面を消している間でも点けて見せたいもの(アラート)があるか。
    fn wants_screen(&self) -> bool {
        false
    }
    /// runtime から出力の消灯・点灯を通知する。
    fn set_display_on(&mut self, _on: bool, _now: Instant) {}
    /// runtime から、モニターの手動オーバーライドが force_off か(キー操作では点かない)を通知する。
    /// 操作パネルのキーのラベル(`PanelView::keys`)を、消えているあいだの実際の動きに合わせるのに使う。
    fn set_display_forced_off(&mut self, _forced: bool) {}
    /// 状態ログ用。runtime は中身を解釈せず、`k=v` を並べて出す。
    fn stats(&self) -> Vec<(&'static str, String)>;
    /// 指定した id の画面にする(操作パネルの `POST /api/v1/screen`)。戻り値: 再描画が必要か。
    fn show_screen(&mut self, _id: &str) -> bool {
        false
    }
    /// 自動巡回を再開する(`on`)・止めたままにする(`!on`)(操作パネルの `POST /api/v1/rotation`)。
    /// 戻り値: 再描画が必要か(パネルへ送り直す)。
    fn set_rotation(&mut self, _on: bool) -> bool {
        false
    }
    /// 操作パネルの `/api/v1/status` に出す画面の状態。出さない画面ロジックは None。
    fn panel_view(&self) -> Option<PanelView> {
        None
    }
    /// 管理ページが取得の状態を読むための参照(`KioskApp` の実装は T4)。
    fn admin_sources(&self) -> crate::panel::AdminSources {
        Default::default()
    }
    /// 操作パネルの `daidai` ブロックと `POST /api/v1/daidai/ack` の元になる通知の帳簿(`[daidai]` が無効なら None)。
    fn notices(&self) -> Option<std::sync::Arc<crate::notices::NoticeBoard>> {
        None
    }
    /// 操作パネルの `llm` ブロックの元になる置き場(`[llm]` が無効なら None)。
    fn llm_board(&self) -> Option<std::sync::Arc<crate::llm::LlmBoard>> {
        None
    }
}

/// 登録されている画面 1 つ。`id` はパネルとの約束なので変えない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenInfo {
    pub id: &'static str,
    pub title: &'static str,
}

/// 画面の中の操作(5・8・2)の今の意味。値は全角 6 文字までの短いラベル。None は押しても何もしない。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyLabels {
    pub select: Option<&'static str>,
    pub up: Option<&'static str>,
    pub down: Option<&'static str>,
}

/// 操作パネルの 6 つのキー(`/api/v1/input` の `key` と同じ名前)の今の意味。None は押しても何もしない。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PanelKeys {
    pub prev: Option<&'static str>,
    pub next: Option<&'static str>,
    pub select: Option<&'static str>,
    pub up: Option<&'static str>,
    pub down: Option<&'static str>,
    pub menu: Option<&'static str>,
}

/// 操作パネルに見せる画面の状態(docs/panel/DESIGN.md §5.2)。変わったときだけパネルへ送る。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelView {
    /// 画面の一覧(切り替わる順)
    pub screens: Vec<ScreenInfo>,
    /// 表示中の画面(`screens` の添字)
    pub current: usize,
    /// 画面の中のページ名(状況画面の OVERVIEW / DETAILS)
    pub page: Option<&'static str>,
    /// 写真の (何枚目, 全体の枚数)。まだ写真が無ければ None
    pub photo: Option<(usize, usize)>,
    /// 写真の取得元に接続できているか
    pub feed_online: bool,
    /// 自動巡回の状態。巡回が無効なら None
    pub rotation: Option<PanelRotation>,
    /// メニューで選んでいる画面(`screens` の添字)。メニューが閉じていれば None
    pub menu: Option<usize>,
    /// 今のキーの意味(アラート・メニュー・表示中の画面で変わる)
    pub keys: PanelKeys,
}

/// 操作パネルに見せる自動巡回の状態。
/// 戻るまでの残り秒数は `/status` を組み立てるときに計算する。ここに秒数を入れると毎秒 SSE を送ることになるので、
/// 操作したときにしか変わらない「戻る時刻」を持つ
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelRotation {
    On,
    Paused {
        until: Instant,
    },
    /// 操作パネルから止めたまま(`POST /api/v1/rotation`)。時間では戻らない
    Off,
}

/// 写真のフレームの中身。
#[derive(Clone, Copy)]
pub enum PhotoData<'a> {
    /// CPU で合成した完成フレーム
    Frame(&'a Pixmap),
    /// デコードしただけの写真と配置。GPU で完成フレームを作る(PoC-005 PR3b)
    Source {
        image: &'a DynamicImage,
        layout: &'a PhotoLayout,
    },
    /// 前回までに GPU に渡した
    Resident,
}

/// 写真のフレーム。`id` が同じなら同じ画像(GPU は転送し直さない)。
#[derive(Clone, Copy)]
pub struct PhotoRef<'a> {
    pub id: u64,
    pub data: PhotoData<'a>,
}

/// `App::render_composite` の結果。
pub enum Composite<'a> {
    /// `canvas` が完成画面
    Canvas,
    /// 写真(フェード中は旧フレームと混ぜる)の上に `canvas`(透明背景の重ね絵)を重ねる
    Photo {
        photo: PhotoRef<'a>,
        /// (旧フレーム, 新フレームの不透明度 0〜1)
        old: Option<(PhotoRef<'a>, f32)>,
        /// 今回 `canvas` を描き直したか(false なら前回の重ね絵を使う)
        overlay_changed: bool,
    },
    /// 航空機の画面。`canvas`(不透明の背景)の上に、回る線と点を GPU で描く(PoC-005 PR4a)
    Radar {
        /// 今回 `canvas` を描き直したか(false なら前回の背景を使う)
        background_changed: bool,
        geom: RadarGeom,
        /// 回る線の角度 [rad]。北 0、時計回り
        sweep: f32,
    },
    /// Agent card surfaces are cached independently and positioned by the GPU.
    Agents {
        background_changed: bool,
        cards: &'a [miharashi_render::agents::AgentCardSurface],
        scrim_alpha: f32,
        focus_card_id: Option<u64>,
    },
    /// 3D を含む画面(docs/DESIGN-screen-plugin-v2.md §2)。下地 → 3D → 最上段の重ね絵の順に出す
    Gl(GlComposite<'a>),
}

/// `Composite::Gl` の中身。
pub struct GlComposite<'a> {
    /// 3D の下に出す下地。None なら黒。`Gl` は入れ子にできない(ScreenManager が検出して失敗扱いにする)
    pub base: Option<Box<Composite<'a>>>,
    /// 画面が持つ 3D(`Screen::gl_scene` と同じもの)
    pub scene: &'a mut dyn GlScene,
    /// 3D を置く画面上の矩形(画素。原点は左上)
    pub region: Region,
    /// アラート・メニューの重ね絵。画面は `Top::Off` で返し、ScreenManager が埋める
    pub top: Top<'a>,
}

/// 最上段の重ね絵(アラート・メニュー)。透明背景の premultiplied RGBA8 で、画面と同じ大きさ。
pub enum Top<'a> {
    /// 重ねない
    Off,
    /// 前回の重ね絵のまま重ねる(前回が `Upload` か `Keep` のときだけ)
    Keep,
    /// この絵を転送して重ねる。`Off` の次のフレームと、`Gl` 以外のフレームのあとは必ずこちら
    Upload(&'a Pixmap),
}

/// 画面のテストで使う: `key_labels()` が None のキーは `handle_action` でも何もしない(Ignored)、
/// ラベルのあるキーは必ず処理する(Consumed)。押すたびに意味が変わる画面もあるので、毎回ラベルを取り直す。
#[cfg(test)]
pub fn assert_key_labels_match_actions(screen: &mut dyn Screen, now: Instant) {
    for action in [
        ScreenAction::Select,
        ScreenAction::Up,
        ScreenAction::Down,
        ScreenAction::Select,
    ] {
        let labels = screen.key_labels();
        let label = match action {
            ScreenAction::Select => labels.select,
            ScreenAction::Up => labels.up,
            ScreenAction::Down => labels.down,
        };
        if let Some(label) = label {
            assert!(label.chars().count() <= 6, "{label} は 6 文字まで");
        }
        let outcome = screen.handle_action(action, now);
        assert_eq!(
            outcome == Outcome::Consumed,
            label.is_some(),
            "{}: {action:?} のラベル {label:?} と処理 {outcome:?} が食い違う",
            screen.id()
        );
    }
}
