//! 取得した状態(`PrinterSnapshot`)から描画用の `PrinterView` を作る(T3。画面は T4 でこれを呼ぶ)。
//!
//! `PrinterView` には、`report.rs` で掃除して伏せた値と、ここで整えた表示用の文字列(時刻・n 分前)だけが入る。
//! 探索の文書・認証情報・IP・deviceId は元の状態にも無い。
use super::report::{AceBox, ErrorSource, Job, JobEnd, PrinterError, PrinterState, Temp};
use super::{Link, PrinterSnapshot, TempHistory};
use chrono::{DateTime, Datelike, Local, TimeDelta};
use miharashi_render::printer::{
    AceView, CenterView, ErrorView, Freshness, JobResult, JobView, Phase, PrinterAlertKind,
    PrinterAlertView, PrinterView, SlotView, TempSeries, TempView,
};
use std::time::{Duration, Instant};

/// 表示に使う時刻の元(`Instant` と壁時計の対)。試験と見本の PNG が固定できるよう、引数で受ける。
#[derive(Debug, Clone, Copy)]
pub struct Clock {
    pub now: Instant,
    pub wall: DateTime<Local>,
}

impl Clock {
    /// `ago` 前の壁時計。
    fn wall_ago(&self, ago: Duration) -> DateTime<Local> {
        TimeDelta::from_std(ago)
            .ok()
            .and_then(|d| self.wall.checked_sub_signed(d))
            .unwrap_or(self.wall)
    }
}

/// 右上の日付と時刻("2026/01/01 (木)  12:00")。
pub fn clock_text(wall: &DateTime<Local>) -> String {
    let wd =
        ["月", "火", "水", "木", "金", "土", "日"][wall.weekday().num_days_from_monday() as usize];
    format!(
        "{} ({wd})  {}",
        wall.format("%Y/%m/%d"),
        wall.format("%H:%M")
    )
}

/// 終了予定などの時刻。今日なら "14:32"、別の日なら "01/02 14:32"。
fn time_text(t: &DateTime<Local>, today: &DateTime<Local>) -> String {
    if t.date_naive() == today.date_naive() {
        t.format("%H:%M").to_string()
    } else {
        t.format("%m/%d %H:%M").to_string()
    }
}

fn job_view(j: &Job, clock: &Clock) -> JobView {
    let eta = j
        .remain_time_min
        .filter(|_| j.end.is_none())
        .and_then(|m| TimeDelta::try_minutes(i64::from(m)))
        .and_then(|d| clock.wall.checked_add_signed(d))
        .map(|t| time_text(&t, &clock.wall));
    JobView {
        name: j.filename.clone().unwrap_or_default(),
        progress: j.progress,
        layer: j.curr_layer,
        total_layers: j.total_layers,
        remain_min: j.remain_time_min,
        elapsed_min: j.print_time_min,
        eta,
        paused: j.paused,
        result: j.end.map(|e| match e {
            JobEnd::Finished => JobResult::Finished,
            JobEnd::Stopped => JobResult::Stopped,
            JobEnd::Failed => JobResult::Failed,
        }),
    }
}

fn temp_view(t: Temp) -> TempView {
    TempView {
        current: t.current,
        target: t.target,
    }
}

/// 温度の履歴を古い順の系列にする。欠けた点は直前の値で埋め、先頭の欠けは捨てる。
fn series(h: &TempHistory) -> TempSeries {
    fn fill<'a>(it: impl Iterator<Item = Option<i32>> + 'a) -> Vec<f32> {
        let mut last: Option<f32> = None;
        let mut out = Vec::new();
        for v in it {
            if let Some(v) = v {
                last = Some(v as f32);
            }
            if let Some(l) = last {
                out.push(l);
            }
        }
        out
    }
    TempSeries {
        nozzle: fill(h.iter().map(|s| s.nozzle)),
        bed: fill(h.iter().map(|s| s.bed)),
    }
}

/// 表示する ACE の箱: 給紙中のスロットがある箱、なければ最初の箱。
fn ace_view(boxes: &[AceBox]) -> Option<AceView> {
    let b = boxes
        .iter()
        .find(|b| b.loaded_slot.is_some())
        .or_else(|| boxes.first())?;
    let slots = (0..4u8)
        .map(|i| {
            let s = b.slots.iter().find(|s| s.index == i);
            SlotView {
                number: i + 1,
                material: s.and_then(|s| s.material.clone()),
                color: s.and_then(|s| s.color),
                loaded: b.loaded_slot == Some(i),
            }
        })
        .collect();
    // 乾燥中: 状態が 0 でなく、残りがある(状態の値の意味は実機の資料に無いので「0 以外」とみなす)
    let drying = b
        .drying
        .status
        .is_some_and(|s| s != 0)
        .then_some(b.drying.remain_min)
        .flatten()
        .filter(|m| *m > 0);
    Some(AceView {
        slots,
        temp: b.temp,
        drying_remain_min: drying,
    })
}

/// エラーのカードの内容。ジョブ・温度はいまの状態から取る。
pub fn alert_view(state: &PrinterState, e: &PrinterError, confirmed: bool) -> PrinterAlertView {
    let job = state.job.as_ref();
    PrinterAlertView {
        kind: match e.source {
            ErrorSource::Report(_) => PrinterAlertKind::Printer,
            ErrorSource::AceFeed => PrinterAlertKind::Ace,
            ErrorSource::JobFailed => PrinterAlertKind::JobFailed,
        },
        code: e.code,
        message: e.msg.clone(),
        time: DateTime::<Local>::from(e.opened_at)
            .format("%H:%M")
            .to_string(),
        filename: job.and_then(|j| j.filename.clone()),
        progress: job.and_then(|j| j.progress),
        layer: job.and_then(|j| j.curr_layer),
        total_layers: job.and_then(|j| j.total_layers),
        nozzle: state.nozzle.current,
        bed: state.bed.current,
        confirmed,
    }
}

/// 画面の中に出すエラー: 確かめられているもののうち、発生番号が最大(最新)のもの。
/// 切断中は、確かめられていないものの最新を「未確認」として出す。
fn shown_error(
    snap: &PrinterSnapshot,
    now: Instant,
    stale_secs: u64,
) -> Option<(&PrinterError, bool)> {
    let confirmed = snap
        .confirmed_errors(now, stale_secs)
        .into_iter()
        .max_by_key(|e| e.occurrence);
    if let Some(e) = confirmed {
        return Some((e, true));
    }
    if matches!(snap.link, Link::Offline { .. }) {
        return snap
            .state
            .errors
            .iter()
            .max_by_key(|e| e.occurrence)
            .map(|e| (e, false));
    }
    None
}

/// `PrinterSnapshot` から描画用の値を作る。`center` は呼び出し側(画面)が決めた中央の表示、
/// `folded` はエラーのカードを上端の帯に畳んでいるか。
pub fn view_of(
    snap: &PrinterSnapshot,
    clock: &Clock,
    stale_secs: u64,
    center: CenterView,
    folded: bool,
) -> PrinterView {
    let st = &snap.state;
    let error = shown_error(snap, clock.now, stale_secs).map(|(e, confirmed)| ErrorView {
        card: alert_view(st, e, confirmed),
        folded,
    });
    let (phase, freshness) = match (snap.last_info_at, &snap.link) {
        // まだ一度も有効な info を受けていない
        (None, Link::Offline { reason, .. }) => (
            Phase::Connecting {
                failure: Some(reason.as_str().to_string()),
            },
            Freshness::Live,
        ),
        (None, Link::Connecting) if !snap.subscribed => {
            (Phase::Connecting { failure: None }, Freshness::Live)
        }
        (None, _) => (Phase::WaitingInfo, Freshness::Live),
        (Some(last), link) => {
            let freshness = match link {
                Link::Offline { reason, .. } => Freshness::Offline {
                    reason: reason.as_str().to_string(),
                    last_seen: Some(
                        clock
                            .wall_ago(clock.now.saturating_duration_since(last))
                            .format("%H:%M")
                            .to_string(),
                    ),
                },
                _ if snap.is_stale(clock.now, stale_secs) => Freshness::Stale {
                    minutes: u32::try_from(
                        clock.now.saturating_duration_since(last).as_secs() / 60,
                    )
                    .unwrap_or(u32::MAX)
                    .max(1),
                },
                _ => Freshness::Live,
            };
            let phase = match st.job.as_ref().filter(|j| j.end.is_none()) {
                Some(j) => Phase::Printing(job_view(j, clock)),
                None => Phase::Idle {
                    last: st
                        .job
                        .as_ref()
                        .filter(|j| j.end.is_some())
                        .or(st.last_job.as_ref())
                        .map(|j| job_view(j, clock)),
                },
            };
            (phase, freshness)
        }
    };
    PrinterView {
        phase,
        freshness,
        clock: clock_text(&clock.wall),
        model_name: st.model_name.clone(),
        nozzle: temp_view(st.nozzle),
        bed: temp_view(st.bed),
        temps: series(&snap.temps),
        ace: ace_view(&st.ace),
        error,
        center,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::printer::report::{AceSlot, Drying, ReportKind};
    use crate::printer::{LinkError, TempSample};
    use chrono::TimeZone;
    use std::collections::BTreeSet;
    use std::time::SystemTime;

    fn wall() -> DateTime<Local> {
        Local
            .with_ymd_and_hms(2026, 1, 1, 12, 0, 0)
            .single()
            .unwrap_or_else(Local::now)
    }

    fn clock() -> Clock {
        Clock {
            now: Instant::now(),
            wall: wall(),
        }
    }

    fn printing_job() -> Job {
        Job {
            filename: Some("sample.gcode".to_string()),
            state: Some("printing".to_string()),
            state_kind: None,
            task_id: Some(1),
            print_status: Some(1),
            progress: Some(42),
            curr_layer: Some(10),
            total_layers: Some(100),
            print_time_min: Some(30),
            remain_time_min: Some(90),
            paused: false,
            end: None,
        }
    }

    fn online(c: &Clock, job: Option<Job>) -> PrinterSnapshot {
        PrinterSnapshot {
            link: Link::Online,
            subscribed: true,
            last_info_at: Some(c.now),
            state: PrinterState {
                job,
                ..PrinterState::default()
            },
            ..PrinterSnapshot::initial()
        }
    }

    fn view(s: &PrinterSnapshot, c: &Clock) -> PrinterView {
        view_of(s, c, 60, CenterView::Plain, false)
    }

    fn error(code: i64, occurrence: u64, source: ErrorSource) -> PrinterError {
        PrinterError {
            source,
            code,
            msg: "msg".to_string(),
            occurrence,
            opened_at: SystemTime::from(wall()),
        }
    }

    #[test]
    fn never_connected_states_map_to_the_waiting_rows() {
        let c = clock();
        let v = |s: &PrinterSnapshot| view(s, &c).phase;
        assert_eq!(
            v(&PrinterSnapshot::initial()),
            Phase::Connecting { failure: None }
        );
        let subscribed = PrinterSnapshot {
            subscribed: true,
            ..PrinterSnapshot::initial()
        };
        assert_eq!(v(&subscribed), Phase::WaitingInfo);
        let failed = PrinterSnapshot {
            link: Link::Offline {
                since: c.now,
                reason: LinkError::Unreachable,
            },
            ..PrinterSnapshot::initial()
        };
        assert_eq!(
            v(&failed),
            Phase::Connecting {
                failure: Some("unreachable".to_string())
            }
        );
    }

    #[test]
    fn printing_idle_stale_and_offline_keep_the_last_values() {
        let c = clock();
        let s = online(&c, Some(printing_job()));
        let v = view(&s, &c);
        let Phase::Printing(j) = &v.phase else {
            panic!("{:?}", v.phase)
        };
        assert_eq!((j.progress, j.eta.as_deref()), (Some(42), Some("13:30")));
        assert_eq!(v.freshness, Freshness::Live);

        // STALE: 最後の値のまま、n 分前
        let later = Clock {
            now: c.now + Duration::from_secs(190),
            wall: c.wall,
        };
        let v = view(&s, &later);
        assert!(matches!(v.phase, Phase::Printing(_)));
        assert_eq!(v.freshness, Freshness::Stale { minutes: 3 });

        // 切断: 種類と最後に取れた時刻
        let off = PrinterSnapshot {
            link: Link::Offline {
                since: later.now,
                reason: LinkError::Timeout,
            },
            ..s.clone()
        };
        let v = view(&off, &later);
        assert!(matches!(v.phase, Phase::Printing(_)));
        assert_eq!(
            v.freshness,
            Freshness::Offline {
                reason: "timeout".to_string(),
                last_seen: Some("11:56".to_string())
            }
        );

        // 待機中: 終わったジョブが前回のジョブ
        let done = Job {
            end: Some(JobEnd::Finished),
            ..printing_job()
        };
        let v = view(&online(&c, Some(done)), &c);
        let Phase::Idle { last: Some(j) } = &v.phase else {
            panic!("{:?}", v.phase)
        };
        assert_eq!(j.result, Some(JobResult::Finished));
        assert_eq!(j.eta, None, "終わったジョブに終了予定は出さない");
        // ジョブなし: last_job
        let mut s = online(&c, None);
        s.state.last_job = Some(printing_job());
        assert!(matches!(view(&s, &c).phase, Phase::Idle { last: Some(_) }));
        assert!(matches!(
            view(&online(&c, None), &c).phase,
            Phase::Idle { last: None }
        ));
    }

    #[test]
    fn eta_shows_the_date_when_it_is_another_day() {
        let c = clock();
        let mut j = printing_job();
        j.remain_time_min = Some(13 * 60);
        let s = online(&c, Some(j));
        let Phase::Printing(j) = view(&s, &c).phase else {
            panic!()
        };
        assert_eq!(j.eta.as_deref(), Some("01/02 01:00"));
        // 溢れる残り時間でも落ちない
        let mut j = printing_job();
        j.remain_time_min = Some(u32::MAX);
        let _ = view(&online(&c, Some(j)), &c);
    }

    #[test]
    fn errors_are_confirmed_when_online_and_unconfirmed_when_offline() {
        let c = clock();
        let mut s = online(&c, Some(printing_job()));
        s.state.errors = vec![
            error(11, 1, ErrorSource::Report(ReportKind::Info)),
            error(22, 2, ErrorSource::AceFeed),
        ];
        let v = view(&s, &c);
        let e = v.error.as_ref().map(|e| (&e.card, e.folded));
        let Some((card, false)) = e else {
            panic!("{e:?}")
        };
        assert_eq!(
            (card.code, card.kind, card.confirmed),
            (22, PrinterAlertKind::Ace, true)
        );
        assert_eq!(card.filename.as_deref(), Some("sample.gcode"));
        assert_eq!(card.time, "12:00");
        // 畳む
        assert!(
            view_of(&s, &c, 60, CenterView::Plain, true)
                .error
                .is_some_and(|e| e.folded)
        );
        // 未確認(つなぎ直したあとまだ確かめていない)は出さない
        s.unconfirmed = BTreeSet::from([1, 2]);
        assert!(view(&s, &c).error.is_none());
        // 切断中は灰色の「未確認」
        s.link = Link::Offline {
            since: c.now,
            reason: LinkError::Mqtt,
        };
        let v = view(&s, &c);
        assert!(
            v.error
                .is_some_and(|e| !e.card.confirmed && e.card.code == 22)
        );
        // STALE では確かめられたエラーを新しく出さない
        let mut s = online(&c, Some(printing_job()));
        s.state.errors = vec![error(11, 1, ErrorSource::JobFailed)];
        let later = Clock {
            now: c.now + Duration::from_secs(120),
            wall: c.wall,
        };
        assert!(view(&s, &later).error.is_none());
    }

    #[test]
    fn temperature_history_is_forward_filled() {
        let c = clock();
        let mut s = online(&c, None);
        for (n, b) in [
            (None, None),
            (Some(20), None),
            (None, Some(25)),
            (Some(30), Some(26)),
        ] {
            s.temps.push(TempSample {
                at: c.now,
                nozzle: n,
                bed: b,
            });
        }
        let t = view(&s, &c).temps;
        assert_eq!(
            t.nozzle,
            [20.0, 20.0, 30.0],
            "先頭の欠けは捨て、途中は直前の値"
        );
        assert_eq!(t.bed, [25.0, 26.0]);
    }

    #[test]
    fn ace_view_picks_the_loaded_box_and_fills_four_slots() {
        let slot = |i: u8, m: &str| AceSlot {
            index: i,
            material: Some(m.to_string()),
            color: Some([1, 2, 3]),
            status: None,
        };
        let b = |id: u8, loaded: Option<u8>, slots: Vec<AceSlot>| AceBox {
            id,
            feed_code: None,
            loaded_slot: loaded,
            temp: Some(30),
            drying: Drying {
                status: Some(1),
                remain_min: Some(45),
                ..Drying::default()
            },
            slots,
        };
        let boxes = [
            b(0, None, vec![slot(0, "PLA")]),
            b(1, Some(2), vec![slot(0, "PETG"), slot(2, "TPU")]),
        ];
        let v = ace_view(&boxes).unwrap_or_default();
        assert_eq!(v.slots.len(), 4);
        assert_eq!(v.slots[0].material.as_deref(), Some("PETG"));
        assert!(
            v.slots[1].material.is_none(),
            "index が飛んでも位置は index のまま"
        );
        assert!(v.slots[2].loaded && !v.slots[0].loaded);
        assert_eq!((v.temp, v.drying_remain_min), (Some(30), Some(45)));
        assert!(ace_view(&[]).is_none());
        // 乾燥していない(状態 0)なら残りは出さない
        let mut idle = b(0, None, vec![]);
        idle.drying.status = Some(0);
        assert_eq!(ace_view(&[idle]).and_then(|a| a.drying_remain_min), None);
    }

    #[test]
    fn clock_text_has_the_weekday() {
        assert_eq!(clock_text(&wall()), "2026/01/01 (木)  12:00");
    }
}
