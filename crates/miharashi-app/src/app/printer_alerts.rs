//! 3D プリンタの全画面のアラートの枠(Issue #105、docs/printer/design.md「エラーとアラート」)。
//!
//! `ScreenManager` が毎周期 `update` を呼ぶ。発生(`PrinterError::occurrence`)ごとに `OccState` を持ち、
//! **その発生が開いている間は覚えておく**(`World.printer` の `errors` から消えたら捨てる)。だから、キーで閉じた
//! エラーが続いていても、何分たっても同じ発生は出ない。枠(`slot`)に入るのは、確かめられている `Pending` の最新の
//! 1 つ。地震・災害の枠とは別に持ち、どちらを見せるかは `ScreenManager::visible_alert` が決める。
//!
//! 時計はこの帳簿の中で 1 つ(`update` に渡される周期の `now`)。キーで閉じたときの終わりの記録も、直近の周期の
//! `now` で付ける(`Instant::now()` を混ぜると、5 分・1 時間の窓がずれる)。
use crate::printer::PrinterSnapshot;
use crate::printer::report::ErrorSource;
use crate::printer::view::alert_view;
use miharashi_render::alert::AlertView;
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
    /// 回数(同じ元・全体)に数え済みか。切断で `Pending` に戻って出し直しても、2 度は数えない
    counted: bool,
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
}

pub struct PrinterAlerts {
    stale_secs: u64,
    occ: BTreeMap<u64, Occ>,
    ends: VecDeque<End>,
    /// 全画面に出した時刻と元(1 時間分)
    shown: VecDeque<(Instant, ErrorSource)>,
    slot: Option<Slot>,
    /// 直近の `update` の時刻
    now: Option<Instant>,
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
        }
    }

    /// いま全画面に出すプリンタのアラート(地震・災害との優先は呼び出し側)。
    pub fn visible(&self) -> Option<&AlertView> {
        self.slot.as_ref().map(|s| &s.view)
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
        self.ends
            .retain(|e| now.saturating_duration_since(e.at) < SAME_WINDOW);
        self.shown
            .retain(|(t, _)| now.saturating_duration_since(*t) < GLOBAL_WINDOW);
        let Some(snap) = snap else {
            return;
        };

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

        // 3. つながりと鮮度。STALE は何も動かさない(見えているものは残し、新しくは出さない)
        let online = matches!(snap.link, crate::printer::Link::Online);
        if online && snap.is_stale(now, self.stale_secs) {
            return;
        }
        let confirmed: BTreeSet<u64> = snap
            .confirmed_errors(now, self.stale_secs)
            .iter()
            .map(|e| e.occurrence)
            .collect();

        // 確かめられていない(切断・つなぎ直しの未確認)`Showing` は `Pending` に戻し、枠を空ける
        for (n, o) in self.occ.iter_mut() {
            if matches!(o.state, OccState::Showing { .. }) && !confirmed.contains(n) {
                o.state = OccState::Pending;
            }
        }
        if self
            .slot
            .as_ref()
            .is_some_and(|s| !confirmed.contains(&s.occurrence))
        {
            self.slot = None;
        }
        if !online {
            return;
        }

        // 4. 新しい発生(確かめられているものだけ)。抑えに当たれば `Suppressed`、そうでなければ `Pending`
        for e in snap.confirmed_errors(now, self.stale_secs) {
            if self.occ.contains_key(&e.occurrence) {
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
                    counted: false,
                },
            );
        }

        // 5. 枠: 表示中の絵は原文の更新に追従する。空いていて、点灯中で、地震・災害の枠が無ければ、
        //    確かめられている `Pending` の最新を入れる
        if self.slot.is_none() && display_on && !quake_active {
            let next = self
                .occ
                .iter()
                .rev()
                .find(|(n, o)| o.state == OccState::Pending && confirmed.contains(n))
                .map(|(n, _)| *n);
            if let Some(n) = next
                && let Some(e) = open.get(&n)
            {
                self.show(e, now);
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
        if !o.counted {
            o.counted = true;
            self.shown.push_back((now, o.source));
        }
        self.slot = Some(Slot {
            occurrence,
            view: AlertView::Printer(alert_view(e, true)),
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
        let same_source = self
            .shown
            .iter()
            .any(|(t, s)| *s == source && now.saturating_duration_since(*t) < SAME_WINDOW);
        recent_end || same_source || self.shown.len() >= GLOBAL_MAX
    }
}
