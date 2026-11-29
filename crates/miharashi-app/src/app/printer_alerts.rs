//! 3D プリンタの全画面のアラートの枠(Issue #105、docs/printer/design.md「エラーとアラート」)。
//!
//! `ScreenManager` が毎周期 `update` を呼ぶ。発生(`PrinterError::occurrence`)ごとに `OccState` を持ち、
//! **その発生が開いている間は覚えておく**(`World.printer` の `errors` から消えたら捨てる)。だから、キーで閉じた
//! エラーが続いていても、何分たっても同じ発生は出ない。枠(`slot`)に入るのは、確かめられている `Pending` の最新の
//! 1 つ。地震・災害の枠とは別に持ち、どちらを見せるかは `ScreenManager::visible_alert` が決める。
//!
//! 切断・つなぎ直しでは、**一度全画面に描いた発生は出し直さない**(`Dismissed` にして同じ番号のまま持つ。画面の
//! 中のカードだけが続く)。一度も描いていない発生(地震・災害に隠れていた・描く前に消灯した)は、確かめられたあとに
//! 出せるよう `Pending` に戻し、回数の記録も戻す。
//!
//! 時計はこの帳簿の中で 1 つ(`update` に渡される周期の `now`)。キーで閉じたときの終わりの記録も、直近の周期の
//! `now` で付ける(`Instant::now()` を混ぜると、5 分・1 時間の窓がずれる)。
use crate::printer::PrinterSnapshot;
use crate::printer::report::ErrorSource;
use crate::printer::view::alert_view;
use miharashi_render::alert::AlertView;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};

/// 同じ(元・コード)の起き直しを抑える期間、同じ元を続けて出さない期間。
const SAME_WINDOW: Duration = Duration::from_secs(5 * 60);
/// 全体の回数の窓と、その中で出せる回数。
const GLOBAL_WINDOW: Duration = Duration::from_secs(60 * 60);
const GLOBAL_MAX: usize = 6;
/// 終わりの記録の最大件数。
const ENDS_MAX: usize = 32;

/// 発生ごとの状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OccState {
    /// まだ出していない
    Pending,
    /// 枠に入って表示中。`since` から `alerts.show_minutes` で期限
    Showing { since: Instant },
    /// キー・パネル・期限で閉じた(同じ発生は出し直さない)
    Dismissed,
    /// 抑えたので出さない(抑える期間が明けても出さない)。画面の中のカードには出る
    Suppressed,
}

struct Occ {
    state: OccState,
    source: ErrorSource,
    code: i64,
}

/// (元・コード)ごとの、前の発生の終わりの記録。
struct End {
    source: ErrorSource,
    code: i64,
    at: Instant,
}

/// 枠に入っている発生と、その絵。
struct Slot {
    occurrence: u64,
    view: AlertView,
    /// 一度でも画面に描かれたか(`mark_drawn`)。描く前に消灯・切断したら、見られていないので `Pending` に戻す
    drawn: Cell<bool>,
}

pub struct PrinterAlerts {
    stale_secs: u64,
    occ: BTreeMap<u64, Occ>,
    ends: VecDeque<End>,
    /// 全画面に出した時刻・元・発生(1 時間分)
    shown: VecDeque<(Instant, ErrorSource, u64)>,
    slot: Option<Slot>,
    /// 直近の `update` の時刻
    now: Option<Instant>,
    /// モニターが点いているか。消えている間、枠は `visible` から外す
    display_on: bool,
    /// 直近に見たスナップショットの `disconnects`(まだ見ていなければ `None`)
    seen_disconnects: Option<u64>,
}

impl PrinterAlerts {
    pub fn new(stale_secs: u64) -> Self {
        Self {
            stale_secs,
            occ: BTreeMap::new(),
            ends: VecDeque::new(),
            shown: VecDeque::new(),
            slot: None,
            now: None,
            display_on: true,
            seen_disconnects: None,
        }
    }

    /// いま全画面に出すプリンタのアラート(地震・災害との優先は呼び出し側)。消灯中は見えないので出さない
    /// (見えない枠で、巡回やキーのラベルが止まらないように)。
    pub fn visible(&self) -> Option<&AlertView> {
        self.slot
            .as_ref()
            .filter(|_| self.display_on)
            .map(|s| &s.view)
    }

    /// 見えている枠を画面に描いた(CPU の `render`・GPU の `render_composite` が、見えるアラートがプリンタのときに呼ぶ)。
    /// これ以降の切断・消灯では、その発生は「見られた」ものとして出し直さない。
    pub fn mark_drawn(&self) {
        if self.display_on
            && let Some(slot) = &self.slot
        {
            slot.drawn.set(true);
        }
    }

    /// モニターの点灯・消灯。`app.tick` が点灯中として枠に入れたあと、runtime が同じ周期のうちに消灯することがある。
    /// 一度も描かれずに消灯した枠は、見られていないので `Pending`(回数も戻す)に戻し、点灯後に出し直す。
    /// 描いたあとの消灯は枠を残す(期限は進む)。
    pub fn set_display_on(&mut self, on: bool) {
        self.display_on = on;
        if !on {
            self.release_undrawn();
        }
    }

    /// 枠に入っている(表示中の)発生。
    #[cfg(test)]
    pub fn showing(&self) -> Option<u64> {
        self.slot.as_ref().map(|s| s.occurrence)
    }

    /// 発生の状態(テスト用)。
    #[cfg(test)]
    pub fn state_of(&self, occurrence: u64) -> Option<OccState> {
        self.occ.get(&occurrence).map(|o| o.state)
    }

    /// この 1 時間に全画面に出した回数(テスト用)。
    #[cfg(test)]
    pub fn shown_len(&self) -> usize {
        self.shown.len()
    }

    /// 終わりの記録の件数(テスト用)。
    #[cfg(test)]
    pub fn ends_len(&self) -> usize {
        self.ends.len()
    }

    /// 見えているアラートを閉じた(キー・パネルからの画面の選択)。発生は `Dismissed` にして、覚えておく。
    /// 戻り値: 閉じたものがあったか。
    pub fn dismiss_visible(&mut self) -> bool {
        let Some(slot) = self.slot.take() else {
            return false;
        };
        self.dismiss(slot.occurrence);
        true
    }

    fn dismiss(&mut self, occurrence: u64) {
        if let Some(o) = self.occ.get_mut(&occurrence) {
            o.state = OccState::Dismissed;
            let (source, code) = (o.source, o.code);
            if let Some(now) = self.now {
                self.record_end(source, code, now);
            }
        }
    }

    /// 枠を空ける。描いていなければ `Pending` に戻して全画面の回数も戻す(あとで出せる)。描いたあとなら `Dismissed`
    /// (同じ番号のまま持ち、全画面には戻さない。終わりの記録は付けない: 閉じたのではなく、つながりが切れただけ)。
    fn release_slot(&mut self) {
        let Some(slot) = self.slot.take() else {
            return;
        };
        let Some(o) = self.occ.get_mut(&slot.occurrence) else {
            return;
        };
        if !matches!(o.state, OccState::Showing { .. }) {
            return;
        }
        if slot.drawn.get() {
            o.state = OccState::Dismissed;
        } else {
            o.state = OccState::Pending;
            let n = slot.occurrence;
            self.shown.retain(|(_, _, shown)| *shown != n);
        }
    }

    /// 描かれていない枠だけを空ける(消灯)。
    fn release_undrawn(&mut self) {
        if self.slot.as_ref().is_some_and(|s| !s.drawn.get()) {
            self.release_slot();
        }
    }

    /// 終わりの記録は(元・コード)ごとに 1 つ。最大 32 件(古いものから捨てる)。
    fn record_end(&mut self, source: ErrorSource, code: i64, at: Instant) {
        self.ends
            .retain(|e| !(e.source == source && e.code == code));
        self.ends.push_back(End { source, code, at });
        while self.ends.len() > ENDS_MAX {
            self.ends.pop_front();
        }
    }

    /// 毎周期。`snap` は `World.printer`、`quake_active` は地震・災害の枠が出ているか。
    /// `alert_len` は `alerts.show_minutes`。
    pub fn update(
        &mut self,
        snap: Option<&PrinterSnapshot>,
        now: Instant,
        display_on: bool,
        quake_active: bool,
        alert_len: Duration,
    ) {
        self.now = Some(now);
        self.display_on = display_on;
        self.ends
            .retain(|e| now.saturating_duration_since(e.at) < SAME_WINDOW);
        self.shown
            .retain(|(t, _, _)| now.saturating_duration_since(*t) < GLOBAL_WINDOW);
        let Some(snap) = snap else {
            return;
        };

        // 0. 切断をまたいだ。Provider は最新の値しか写さないので、周期が止まっている間(VT が無効など)に切断・
        //    つなぎ直し・確かめ直しまで進むと、この周期の値は Online で確かめ済みに見える。鮮度や確かめ直しの判定より
        //    前に枠を空け(描いたものは `Dismissed`、描いていないものは `Pending`)、復帰後に同じ発生を出し直さない
        if self
            .seen_disconnects
            .is_some_and(|seen| seen != snap.disconnects)
        {
            self.release_slot();
        }
        self.seen_disconnects = Some(snap.disconnects);

        // 1. 閉じた発生(`errors` から消えた)を捨てる。閉じた根拠は `errors` の側にあるので、切断・STALE・
        //    つなぎ直しの未確認では捨てない(捨てるとつなぎ直しで「続き」にならない)
        let open: BTreeMap<u64, &crate::printer::report::PrinterError> = snap
            .state
            .errors
            .iter()
            .map(|e| (e.occurrence, e))
            .collect();
        let gone: Vec<u64> = self
            .occ
            .keys()
            .copied()
            .filter(|o| !open.contains_key(o))
            .collect();
        for occurrence in gone {
            if let Some(o) = self.occ.remove(&occurrence) {
                self.record_end(o.source, o.code, now);
            }
            if self
                .slot
                .as_ref()
                .is_some_and(|s| s.occurrence == occurrence)
            {
                self.slot = None;
            }
        }

        // 2. 期限(`Showing` になってから `alert_len`)。地震・災害に隠れている間も数える
        let expired: Vec<u64> = self
            .occ
            .iter()
            .filter_map(|(n, o)| match o.state {
                OccState::Showing { since }
                    if now.saturating_duration_since(since) >= alert_len =>
                {
                    Some(*n)
                }
                _ => None,
            })
            .collect();
        for occurrence in expired {
            self.dismiss(occurrence);
            if self
                .slot
                .as_ref()
                .is_some_and(|s| s.occurrence == occurrence)
            {
                self.slot = None;
            }
        }

        // 3. 新しい発生(つながっていて、確かめ直し待ちでないもの)。**初めて見た時点**で、再発の抑えを判定して覚える。
        //    STALE の間も見つける(終わりの記録は 5 分で消えるので、鮮度が戻るまで待つと抑えが外れる)。
        //    全画面に出すのは、鮮度が戻って確かめられてから(下の 5)
        let online = matches!(snap.link, crate::printer::Link::Online);
        if online {
            for e in &snap.state.errors {
                if self.occ.contains_key(&e.occurrence) || snap.unconfirmed.contains(&e.occurrence)
                {
                    continue;
                }
                let state = if self.suppressed(e.source, e.code, now) {
                    OccState::Suppressed
                } else {
                    OccState::Pending
                };
                self.occ.insert(
                    e.occurrence,
                    Occ {
                        state,
                        source: e.source,
                        code: e.code,
                    },
                );
            }
        }

        // 4. つながりと鮮度。STALE は何も動かさない(見えているものは残し、新しくは出さない)
        if online && snap.is_stale(now, self.stale_secs) {
            return;
        }
        let confirmed: BTreeSet<u64> = snap
            .confirmed_errors(now, self.stale_secs)
            .iter()
            .map(|e| e.occurrence)
            .collect();

        // 確かめられていない(切断・つなぎ直しの未確認)枠は空ける。描いたものは `Dismissed` のまま持ち(つなぎ直して
        // 確かめられても全画面には戻さない)、描いていないものは `Pending` に戻す
        if self
            .slot
            .as_ref()
            .is_some_and(|s| !confirmed.contains(&s.occurrence))
        {
            self.release_slot();
        }
        if !online {
            return;
        }

        // 5. 枠: 表示中の絵は原文の更新に追従する。空いていて、点灯中で、地震・災害の枠が無ければ、
        //    確かめられている `Pending` の最新を入れる。入れる直前に、同じ元・全体の回数をもう一度確かめる
        //    (同じ周期に 2 件開いたとき、片方を出したあとの回数で残りが上限を超えることがある)
        if self.slot.is_none() && display_on && !quake_active {
            while let Some((n, source)) = self
                .occ
                .iter()
                .rev()
                .find(|(n, o)| o.state == OccState::Pending && confirmed.contains(n))
                .map(|(n, o)| (*n, o.source))
            {
                if self.over_limit(source, now) {
                    if let Some(o) = self.occ.get_mut(&n) {
                        o.state = OccState::Suppressed;
                    }
                    continue;
                }
                if let Some(e) = open.get(&n) {
                    self.show(e, now);
                }
                break;
            }
        }
        if let Some(slot) = self.slot.as_mut()
            && let Some(e) = open.get(&slot.occurrence)
        {
            let view = AlertView::Printer(alert_view(e, true));
            if slot.view != view {
                slot.view = view;
            }
        }
    }

    fn show(&mut self, e: &crate::printer::report::PrinterError, now: Instant) {
        let occurrence = e.occurrence;
        let Some(o) = self.occ.get_mut(&occurrence) else {
            return;
        };
        o.state = OccState::Showing { since: now };
        self.shown.push_back((now, o.source, occurrence));
        self.slot = Some(Slot {
            occurrence,
            view: AlertView::Printer(alert_view(e, true)),
            drawn: Cell::new(false),
        });
    }

    /// 新しい発生を抑えるか。次のどれかに当たれば抑える。
    /// - 同じ(元・コード)の前の発生の終わりから 5 分以内に始まった
    /// - 同じ元の全画面のアラートを 5 分以内に出した
    /// - 全体で 1 時間に 6 回出した
    fn suppressed(&self, source: ErrorSource, code: i64, now: Instant) -> bool {
        let recent_end = self.ends.iter().any(|e| {
            e.source == source
                && e.code == code
                && now.saturating_duration_since(e.at) < SAME_WINDOW
        });
        recent_end || self.over_limit(source, now)
    }

    /// 全画面に出す回数の上限に当たるか(同じ元は 5 分に 1 回・全体で 1 時間に 6 回)。見つけたときと、枠に入れる
    /// 直前の両方で確かめる。
    fn over_limit(&self, source: ErrorSource, now: Instant) -> bool {
        let same_source = self
            .shown
            .iter()
            .any(|(t, s, _)| *s == source && now.saturating_duration_since(*t) < SAME_WINDOW);
        same_source || self.shown.len() >= GLOBAL_MAX
    }
}
