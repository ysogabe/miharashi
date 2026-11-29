//! 取得した状態(`PrinterSnapshot`)から描画用の `PrinterView` を作る(T3。画面は T4 でこれを呼ぶ)。
//!
//! `PrinterView` には、`report.rs` で掃除して伏せた値と、ここで整えた表示用の文字列(時刻・n 分前)だけが入る。
//! 探索の文書・認証情報・IP・deviceId は元の状態にも無い。
use super::report::{
    AceBox, ErrorSource, Job, JobEnd, JobState, PRINT_FILAMENT_RUNOUT_CODE, PrinterError,
    ReportKind, Temp,
};
use super::{Link, PrinterSnapshot, TempHistory, TempSample};
use chrono::{DateTime, Datelike, Local, TimeDelta};
use miharashi_render::printer::{
    AceView, CenterView, ErrorView, Freshness, JobResult, JobView, Phase, PrinterAlertKind,
    PrinterAlertView, PrinterView, SlotState, SlotView, StageTone, StageView, TempPoint,
    TempSeries, TempView,
};
use std::time::{Duration, Instant};

/// フィラメント切れ(`print` の code 10107)の案内文。
pub const FILAMENT_RUNOUT_GUIDE: &str = "フィラメントが切れました。交換して再開してください";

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

/// 表示にそのまま出してよい、知らない `state` の文字列(伏せの済んだ英数字・`_`・`-` だけ。24 文字まで)。
fn plain_state_text(s: &str) -> Option<String> {
    let t = s.trim();
    let ok = !t.is_empty()
        && t.chars().count() <= 24
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ' '));
    ok.then(|| t.to_string())
}

/// 今の状態の文言と色の種類。左のカラム・中央の状態の行・帯がこの 1 つの関数の結果を使う。
/// 再開中・一時停止中を先に見て、次に `state`(知っている語)、知らない語は `print_status` の準備中(4〜7・9)なら
/// 「準備中」、そうでなければ伏せの済んだ英字の値、`state` が無ければ `print_status` から決める。
pub fn job_stage(j: &Job) -> StageView {
    let from_status = |n: Option<u8>| match n {
        Some(2) => ("完了", StageTone::Done),
        Some(3) => ("中止", StageTone::Stopped),
        Some(4..=7 | 9) => ("準備中", StageTone::Preparing),
        // 1 と、状態が取れていない間(ジョブがある = 印刷の流れの中)
        _ => ("印刷中", StageTone::Printing),
    };
    let (label, tone): (String, StageTone) = if j.resuming {
        ("再開中".to_string(), StageTone::Paused)
    } else if j.paused {
        ("一時停止中".to_string(), StageTone::Paused)
    } else {
        match j.state_kind {
            Some(JobState::Preheating) => ("予熱中".to_string(), StageTone::Preparing),
            Some(JobState::AutoLeveling) => ("自動レベリング中".to_string(), StageTone::Preparing),
            Some(JobState::Printing) => ("印刷中".to_string(), StageTone::Printing),
            Some(JobState::Paused) => ("一時停止中".to_string(), StageTone::Paused),
            Some(JobState::Finished) => ("完了".to_string(), StageTone::Done),
            Some(JobState::Stopped | JobState::Canceled) => {
                ("中止".to_string(), StageTone::Stopped)
            }
            Some(JobState::Failed) => ("失敗".to_string(), StageTone::Failed),
            Some(JobState::Other) => {
                if matches!(j.print_status, Some(4..=7 | 9)) {
                    ("準備中".to_string(), StageTone::Preparing)
                } else if let Some(raw) = j.state.as_deref().and_then(plain_state_text) {
                    (raw, StageTone::Printing)
                } else {
                    let (l, t) = from_status(j.print_status);
                    (l.to_string(), t)
                }
            }
            None => {
                let (l, t) = from_status(j.print_status);
                (l.to_string(), t)
            }
        }
    };
    StageView { label, tone }
}

/// ジョブの表示用の値。`remain_at` は、残り時間を最後に有効な値で更新した時刻(`PrinterSnapshot::remain_at`)。
/// 終了予定は「その時刻 + 残り時間」で決めるので、描く時刻が進んでも(STALE・切断中に新しい報告が無くても)
/// 動かない。`None`(前回のジョブなど)なら終了予定を出さない。
fn job_view(j: &Job, remain_at: Option<Instant>, clock: &Clock) -> JobView {
    let eta = j
        .remain_time_min
        .filter(|_| j.end.is_none())
        .zip(remain_at)
        .and_then(|(m, at)| {
            let base = clock.wall_ago(clock.now.saturating_duration_since(at));
            let d = TimeDelta::try_minutes(i64::from(m))?;
            base.checked_add_signed(d)
        })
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
        resuming: j.resuming,
        result: j.end.map(|e| match e {
            JobEnd::Finished => JobResult::Finished,
            JobEnd::Stopped => JobResult::Stopped,
            JobEnd::Failed => JobResult::Failed,
        }),
        stage: Some(job_stage(j)),
    }
}

fn temp_view(t: Temp) -> TempView {
    TempView {
        current: t.current,
        target: t.target,
    }
}

/// 温度の履歴を古い順の系列にする。点ごとに、描く時刻からの経過(秒)を持つ(時間軸に並べるのは描く側)。
/// 欠けた点は直前の値で埋め、先頭の欠けは捨てる。
fn series(h: &TempHistory, now: Instant) -> TempSeries {
    fn fill(
        h: &TempHistory,
        now: Instant,
        pick: impl Fn(&TempSample) -> Option<i32>,
    ) -> Vec<TempPoint> {
        let mut last: Option<f32> = None;
        let mut out = Vec::new();
        for s in h.iter() {
            // 描く時刻より後の点(未来)は、期間の外として捨てる(0 秒前に丸めて混ぜない)
            let Some(ago) = now.checked_duration_since(s.at) else {
                continue;
            };
            if let Some(v) = pick(s) {
                last = Some(v as f32);
            }
            if let Some(value) = last {
                out.push(TempPoint {
                    ago_secs: ago.as_secs_f32(),
                    value,
                });
            }
        }
        out
    }
    TempSeries {
        nozzle: fill(h, now, |s| s.nozzle),
        bed: fill(h, now, |s| s.bed),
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
                state: match s.and_then(|s| s.status) {
                    Some(4) => SlotState::Runout,
                    Some(7) => SlotState::Empty,
                    _ => SlotState::Normal,
                },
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

/// エラーのカードの内容。ファイル名・進捗・レイヤー・温度は、エラーが開いた時点で `report.rs` が残した値
/// (`PrinterError::at_open`)から取る。あとでジョブや温度が変わっても、画面の中のカードと全画面のアラートは
/// 同じ発生時の値を出す。
pub fn alert_view(e: &PrinterError, confirmed: bool) -> PrinterAlertView {
    let at = &e.at_open;
    let runout =
        e.source == ErrorSource::Report(ReportKind::Print) && e.code == PRINT_FILAMENT_RUNOUT_CODE;
    PrinterAlertView {
        kind: match e.source {
            _ if runout => PrinterAlertKind::FilamentRunout,
            ErrorSource::Report(_) => PrinterAlertKind::Printer,
            ErrorSource::AceFeed => PrinterAlertKind::Ace,
            ErrorSource::JobFailed => PrinterAlertKind::JobFailed,
        },
        code: e.code,
        // フィラメント切れは、プリンタの英語の原文(`Filament is runout`)の代わりに案内文を出す
        message: if runout {
            FILAMENT_RUNOUT_GUIDE.to_string()
        } else {
            e.msg.clone()
        },
        time: DateTime::<Local>::from(e.opened_at)
            .format("%H:%M")
            .to_string(),
        filename: at.filename.clone(),
        progress: at.progress,
        layer: at.layer,
        total_layers: at.total_layers,
        nozzle: at.nozzle,
        bed: at.bed,
        confirmed,
    }
}

/// 画面の中に出すエラー: 確かめられているもののうち、発生番号が最大(最新)のもの。
/// 切断中は、確かめられていないものの最新を「未確認」として出す。戻り値の `bool` は確かめられているか。
/// 画面が、カードを畳んだ発生番号の判定(`5` キー)にも使う。
pub(crate) fn shown_error(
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
    // 畳むのは、確かめられているエラーだけ(切断中の「未確認」は、畳まずに灰色のカードで出す)
    let error = shown_error(snap, clock.now, stale_secs).map(|(e, confirmed)| ErrorView {
        card: alert_view(e, confirmed),
        folded: folded && confirmed,
    });
    let (phase, freshness) = match (snap.last_info_at, &snap.link) {
        // まだ一度も有効な info を受けていない。再購読に成功していれば、`Offline` のままでも「状態を待っています」
        (None, Link::Offline { reason, .. }) if !snap.subscribed => (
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
                    secs: u32::try_from(clock.now.saturating_duration_since(last).as_secs())
                        .unwrap_or(u32::MAX),
                },
                _ => Freshness::Live,
            };
            let phase = match st.job.as_ref().filter(|j| j.end.is_none()) {
                Some(j) => Phase::Printing(job_view(j, snap.remain_at, clock)),
                None => Phase::Idle {
                    last: st
                        .job
                        .as_ref()
                        .filter(|j| j.end.is_some())
                        .or(st.last_job.as_ref())
                        .map(|j| job_view(j, None, clock)),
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
        temps: series(&snap.temps, clock.now),
        ace: ace_view(&st.ace),
        error,
        center,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::printer::report::{
        AceSlot, ApplyCtx, Drying, ErrorContext, Outcome, PrinterState, Redactor, ReportKind,
        apply_report,
    };
    use crate::printer::{LinkError, TempSample};
    use chrono::TimeZone;
    use miharashi_render::printer::TempPoint;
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
            model_name: None,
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
            resuming: false,
            end: None,
        }
    }

    fn online(c: &Clock, job: Option<Job>) -> PrinterSnapshot {
        PrinterSnapshot {
            link: Link::Online,
            subscribed: true,
            last_info_at: Some(c.now),
            remain_at: Some(c.now),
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
            at_open: ErrorContext::default(),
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
        assert_eq!(v.freshness, Freshness::Stale { secs: 190 });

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
        // カードのファイル名は、発生時に残した値
        s.state.errors[1].at_open.filename = Some("sample.gcode".to_string());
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
        let values = |p: &[TempPoint]| p.iter().map(|p| p.value).collect::<Vec<_>>();
        assert_eq!(
            values(&t.nozzle),
            [20.0, 20.0, 30.0],
            "先頭の欠けは捨て、途中は直前の値"
        );
        assert_eq!(values(&t.bed), [25.0, 26.0]);
    }

    /// 温度の点は、取得した時刻から「描く時刻の何秒前か」を持つ。描く時刻が進むと秒前が増える。
    #[test]
    fn temperature_points_carry_their_age_at_the_drawing_time() {
        let c = clock();
        let mut s = online(&c, None);
        for ago in [300u64, 290, 20] {
            s.temps.push(TempSample {
                at: c.now - Duration::from_secs(ago),
                nozzle: Some(100),
                bed: None,
            });
        }
        let ages = |c: &Clock| {
            view(&s, c)
                .temps
                .nozzle
                .iter()
                .map(|p| p.ago_secs)
                .collect::<Vec<_>>()
        };
        assert_eq!(ages(&c), [300.0, 290.0, 20.0]);
        let later = Clock {
            now: c.now + Duration::from_secs(60),
            wall: c.wall,
        };
        assert_eq!(ages(&later), [360.0, 350.0, 80.0]);
        assert!(view(&s, &c).temps.bed.is_empty());
    }

    /// 描く時刻より後の点(時計が戻った・先の時刻の点)は、0 秒前に丸めず、系列から除く。
    #[test]
    fn temperature_points_in_the_future_are_dropped() {
        let c = clock();
        let mut s = online(&c, None);
        for (ago, v) in [(20i64, 100), (0, 101), (-5, 150), (-1, 160)] {
            let at = if ago >= 0 {
                c.now - Duration::from_secs(ago as u64)
            } else {
                c.now + Duration::from_secs(-ago as u64)
            };
            s.temps.push(TempSample {
                at,
                nozzle: Some(v),
                bed: None,
            });
        }
        let t = view(&s, &c).temps;
        let got: Vec<(f32, f32)> = t.nozzle.iter().map(|p| (p.ago_secs, p.value)).collect();
        assert_eq!(got, [(20.0, 100.0), (0.0, 101.0)]);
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

    /// 終了予定は、残り時間を最後に更新した時刻が基準。描く時刻だけ進めても(STALE・切断)動かない。
    #[test]
    fn eta_is_fixed_by_the_last_remain_update_not_by_the_drawing_time() {
        let c = clock();
        let s = online(&c, Some(printing_job()));
        let eta = |s: &PrinterSnapshot, clock: &Clock| match view(s, clock).phase {
            Phase::Printing(j) => (j.eta, j.remain_min),
            p => panic!("{p:?}"),
        };
        assert_eq!(eta(&s, &c), (Some("13:30".to_string()), Some(90)));
        // 同じスナップショットで、時計だけ 10 分・100 分進める(壁時計も同じだけ進む): 終了予定も残り時間も動かない
        for secs in [600, 6_000] {
            let later = Clock {
                now: c.now + Duration::from_secs(secs),
                wall: c.wall + TimeDelta::seconds(secs as i64),
            };
            assert_eq!(
                eta(&s, &later),
                (Some("13:30".to_string()), Some(90)),
                "{secs}"
            );
            // 切断中も同じ
            let off = PrinterSnapshot {
                link: Link::Offline {
                    since: later.now,
                    reason: LinkError::Timeout,
                },
                ..s.clone()
            };
            assert_eq!(
                eta(&off, &later),
                (Some("13:30".to_string()), Some(90)),
                "{secs}"
            );
        }
        // 5 分前に更新した値なら、いまの時計からは 85 分先(= 同じ 13:30 近辺ではなく、基準から数える)
        let mut old = online(&c, Some(printing_job()));
        old.remain_at = Some(c.now - Duration::from_secs(300));
        assert_eq!(eta(&old, &c).0.as_deref(), Some("13:25"));
        // 基準の時刻が無い(残り時間を一度も受けていない)なら出さない
        let mut none = online(&c, Some(printing_job()));
        none.remain_at = None;
        assert_eq!(eta(&none, &c).0, None);
    }

    /// 畳んだ確認済みのエラーのあとに切断しても、未確認のエラーは畳まない(帯にせず、OFFLINE と灰色のカード)。
    #[test]
    fn disconnecting_after_a_folded_error_shows_the_grey_card_not_the_band() {
        let c = clock();
        let mut s = online(&c, Some(printing_job()));
        s.state.errors = vec![error(7, 1, ErrorSource::Report(ReportKind::Info))];
        // つながっている間は、畳む指定が効く
        let v = view_of(&s, &c, 60, CenterView::Plain, true);
        assert!(
            v.error
                .as_ref()
                .is_some_and(|e| e.folded && e.card.confirmed)
        );
        // 切断: 同じ畳む指定でも、未確認のカードは畳まない
        s.link = Link::Offline {
            since: c.now,
            reason: LinkError::Mqtt,
        };
        let v = view_of(&s, &c, 60, CenterView::Plain, true);
        let e = v.error.as_ref().expect("未確認のエラー");
        assert!(!e.folded && !e.card.confirmed && e.card.code == 7);
        assert!(matches!(v.freshness, Freshness::Offline { .. }));
        // つなぎ直して、まだ確かめられていない間も畳まない(出さない)
        s.link = Link::Online;
        s.unconfirmed = BTreeSet::from([1]);
        assert!(view_of(&s, &c, 60, CenterView::Plain, true).error.is_none());
    }

    /// 初回の接続に失敗したあと、再購読できたら(`Offline` のまま)「状態を待っています」。
    #[test]
    fn a_resubscribed_but_never_connected_link_waits_for_the_first_info() {
        let c = clock();
        let off = |subscribed: bool| PrinterSnapshot {
            link: Link::Offline {
                since: c.now,
                reason: LinkError::Unreachable,
            },
            subscribed,
            ..PrinterSnapshot::initial()
        };
        assert_eq!(
            view(&off(false), &c).phase,
            Phase::Connecting {
                failure: Some("unreachable".to_string())
            }
        );
        assert_eq!(view(&off(true), &c).phase, Phase::WaitingInfo);
        // 一度 info を受けたあとの切断は、購読の有無によらず最後の値の OFFLINE
        let mut seen = online(&c, Some(printing_job()));
        seen.link = Link::Offline {
            since: c.now,
            reason: LinkError::Unreachable,
        };
        for subscribed in [false, true] {
            seen.subscribed = subscribed;
            let v = view(&seen, &c);
            assert!(matches!(v.phase, Phase::Printing(_)));
            assert!(matches!(v.freshness, Freshness::Offline { .. }));
        }
    }

    fn info_with_error(code: i64, file: &str, progress: u32, nozzle: i32, bed: i32) -> Vec<u8> {
        serde_json::json!({
            "type": "info", "code": code, "msg": "boom",
            "data": {
                "state": "busy",
                "project": {
                    "filename": file, "state": "printing", "print_status": 1, "task_id": 1,
                    "progress": progress, "curr_layer": progress, "total_layers": 100
                },
                "temp": {"curr_nozzle_temp": nozzle, "curr_hotbed_temp": bed}
            }
        })
        .to_string()
        .into_bytes()
    }

    /// カードのファイル名・進捗・レイヤー・温度は、エラーが開いた時点(そのレポートを反映したあと)の値。
    /// あとでジョブや温度が変わっても、画面の中のカードと全画面のアラート(`alert_view`)は同じ値のまま。
    #[test]
    fn the_card_keeps_the_values_from_when_the_error_opened() {
        let c = clock();
        let redactor = Redactor::without_secrets();
        let counter = std::sync::atomic::AtomicU64::new(0);
        let unconfirmed = BTreeSet::new();
        let fresh = BTreeSet::new();
        let mut state = PrinterState::default();
        let apply = |state: &mut PrinterState, b: Vec<u8>| {
            let ctx = ApplyCtx {
                redactor: &redactor,
                occurrences: &counter,
                now: SystemTime::from(wall()),
                unconfirmed: &unconfirmed,
                fresh_feed: &fresh,
            };
            assert!(matches!(apply_report(state, &b, &ctx), Outcome::Applied(_)));
        };
        apply(&mut state, info_with_error(5, "a.gcode", 42, 215, 60));
        // 同じエラーが続く間に、ジョブが替わり、温度が変わる
        apply(&mut state, info_with_error(5, "b.gcode", 7, 30, 25));
        assert_eq!(
            state.job.as_ref().and_then(|j| j.filename.as_deref()),
            Some("b.gcode")
        );
        let snap = PrinterSnapshot {
            state,
            ..online(&c, None)
        };
        let v = view(&snap, &c);
        let card = &v.error.as_ref().expect("エラーのカード").card;
        assert_eq!(card.filename.as_deref(), Some("a.gcode"));
        assert_eq!(
            (card.progress, card.layer, card.total_layers),
            (Some(42), Some(42), Some(100))
        );
        assert_eq!((card.nozzle, card.bed), (Some(215), Some(60)));
        // 全画面のアラートが使う関数も、同じ値を返す
        assert_eq!(*card, alert_view(&snap.state.errors[0], true));
        // 別のコードで開き直した発生は、そのときの値
        let mut state = snap.state;
        apply(&mut state, info_with_error(9, "b.gcode", 8, 31, 26));
        let snap = PrinterSnapshot {
            state,
            ..online(&c, None)
        };
        let card = view(&snap, &c).error.expect("新しい発生").card;
        assert_eq!(card.code, 9);
        assert_eq!(card.filename.as_deref(), Some("b.gcode"));
        assert_eq!(
            (card.progress, card.nozzle, card.bed),
            (Some(8), Some(31), Some(26))
        );
    }

    /// 取得してからの経過は、1 分未満なら秒で持つ。
    #[test]
    fn stale_keeps_the_age_in_seconds() {
        let c = clock();
        let s = online(&c, Some(printing_job()));
        for (stale_secs, age, want) in [(30, 45, 45), (60, 60, 60), (60, 190, 190)] {
            let later = Clock {
                now: c.now + Duration::from_secs(age),
                wall: c.wall,
            };
            assert_eq!(
                view_of(&s, &later, stale_secs, CenterView::Plain, false).freshness,
                Freshness::Stale { secs: want }
            );
        }
    }

    #[test]
    fn clock_text_has_the_weekday() {
        assert_eq!(clock_text(&wall()), "2026/01/01 (木)  12:00");
    }

    fn print_error(code: i64) -> PrinterError {
        PrinterError {
            source: ErrorSource::Report(ReportKind::Print),
            code,
            msg: "Filament is runout".to_string(),
            occurrence: 1,
            opened_at: SystemTime::UNIX_EPOCH,
            at_open: ErrorContext::default(),
        }
    }

    /// フィラメント切れ(`print` の 10107)は専用の見出しと案内文。原文の英語は出さない。ほかのコードは今までどおり。
    #[test]
    fn filament_runout_has_its_own_heading_and_guide() {
        let v = alert_view(&print_error(PRINT_FILAMENT_RUNOUT_CODE), true);
        assert_eq!(v.kind, PrinterAlertKind::FilamentRunout);
        assert_eq!(v.kind.heading(), "フィラメント切れ");
        assert_eq!(v.message, FILAMENT_RUNOUT_GUIDE);
        assert_eq!(v.code, 10107);
        let other = alert_view(&print_error(12345), true);
        assert_eq!(other.kind, PrinterAlertKind::Printer);
        assert_eq!(other.message, "Filament is runout");
        // 同じコードでも、元が違えば(info など)ふつうのエラー
        let mut e = print_error(PRINT_FILAMENT_RUNOUT_CODE);
        e.source = ErrorSource::Report(ReportKind::Info);
        assert_eq!(alert_view(&e, true).kind, PrinterAlertKind::Printer);
    }

    /// スロットの `status` 4(切れた)・7(空)は、材質・色より先に出す(抜いた直後は材質が空・色 0,0,0)。
    #[test]
    fn slot_status_runout_and_empty_are_shown_before_material_and_color() {
        let slot = |index: u8, material: Option<&str>, color: [u8; 3], status: u8| AceSlot {
            index,
            material: material.map(str::to_string),
            color: Some(color),
            status: Some(status),
        };
        let b = AceBox {
            id: 0,
            feed_code: None,
            loaded_slot: None,
            temp: None,
            drying: Drying::default(),
            slots: vec![
                slot(0, Some("PETG"), [255, 255, 255], 4),
                slot(1, None, [0, 0, 0], 7),
                slot(2, Some("PLA"), [10, 20, 30], 7),
                slot(3, Some("PLA"), [10, 20, 30], 5),
            ],
        };
        let v = ace_view(&[b]).expect("箱");
        let states: Vec<_> = v.slots.iter().map(|s| s.state).collect();
        assert_eq!(
            states,
            [
                SlotState::Runout,
                SlotState::Empty,
                SlotState::Empty,
                SlotState::Normal
            ]
        );
        // 材質・色は持ったまま(出し分けは描く側)
        assert_eq!(v.slots[0].material.as_deref(), Some("PETG"));
    }

    /// 再開の途中(`pause` = 3)は、一時停止に準じて「再開中」。
    /// 今の状態の文言と色の種類(左のカラム・中央の行・帯が同じ関数の結果を使う)。
    #[test]
    fn the_stage_label_comes_from_the_state_then_the_print_status() {
        let stage = |kind: Option<JobState>, state: &str, status: Option<u8>, f: fn(&mut Job)| {
            let mut j = printing_job();
            j.state = Some(state.to_string());
            j.state_kind = kind;
            j.print_status = status;
            f(&mut j);
            let s = job_stage(&j);
            (s.label, s.tone)
        };
        let no = |_: &mut Job| {};
        let t = |l: &str, tone| (l.to_string(), tone);
        use StageTone::*;
        // 実機の準備の流れ: preheating(6)→ auto_leveling(9)→ preheating(6)→ printing(1)
        assert_eq!(
            stage(Some(JobState::Preheating), "preheating", Some(6), no),
            t("予熱中", Preparing)
        );
        assert_eq!(
            stage(Some(JobState::AutoLeveling), "auto_leveling", Some(9), no),
            t("自動レベリング中", Preparing)
        );
        assert_eq!(
            stage(Some(JobState::Printing), "printing", Some(1), no),
            t("印刷中", Printing)
        );
        assert_eq!(
            stage(Some(JobState::Paused), "paused", Some(1), no),
            t("一時停止中", Paused)
        );
        assert_eq!(
            stage(Some(JobState::Finished), "finished", Some(2), no),
            t("完了", Done)
        );
        for w in ["stopped", "stoped", "canceled", "cancelled"] {
            let k = if w.starts_with("st") {
                JobState::Stopped
            } else {
                JobState::Canceled
            };
            assert_eq!(stage(Some(k), w, None, no), t("中止", Stopped), "{w}");
        }
        assert_eq!(
            stage(Some(JobState::Failed), "failed", None, no),
            t("失敗", Failed)
        );
        // 再開中(pause = 3)・一時停止(pause = 1)は state より先
        assert_eq!(
            stage(Some(JobState::Printing), "printing", Some(1), |j| {
                j.paused = true;
                j.resuming = true;
            }),
            t("再開中", Paused)
        );
        assert_eq!(
            stage(Some(JobState::Printing), "printing", Some(1), |j| j
                .paused =
                true),
            t("一時停止中", Paused)
        );
        // 知らない state: print_status の準備中(4〜7・9)なら「準備中」、そうでなければ英字の値をそのまま
        for n in [4, 5, 6, 7, 9] {
            assert_eq!(
                stage(Some(JobState::Other), "heating_bed", Some(n), no),
                t("準備中", Preparing),
                "{n}"
            );
        }
        assert_eq!(
            stage(Some(JobState::Other), "heating_bed", Some(1), no),
            t("heating_bed", Printing)
        );
        // 伏せ字・長すぎる値・記号は出さず、print_status から決める
        assert_eq!(
            stage(Some(JobState::Other), "***", Some(1), no),
            t("印刷中", Printing)
        );
        assert_eq!(
            stage(Some(JobState::Other), &"x".repeat(40), None, no),
            t("印刷中", Printing)
        );
        // state が無ければ print_status から
        for (n, want) in [
            (1, t("印刷中", Printing)),
            (2, t("完了", Done)),
            (3, t("中止", Stopped)),
            (4, t("準備中", Preparing)),
            (9, t("準備中", Preparing)),
        ] {
            assert_eq!(stage(None, "", Some(n), no), want, "{n}");
        }
        assert_eq!(stage(None, "", None, no), t("印刷中", Printing));
    }

    /// 組み立てた `JobView` にも同じ文言が入る(左のカラムと中央が食い違わない元)。
    #[test]
    fn the_job_view_carries_the_stage() {
        let c = clock();
        let mut j = printing_job();
        j.state = Some("preheating".to_string());
        j.state_kind = Some(JobState::Preheating);
        j.print_status = Some(6);
        let v = job_view(&j, None, &c);
        assert_eq!(v.stage, Some(job_stage(&j)));
        assert_eq!(v.stage.as_ref().map(|s| s.label.as_str()), Some("予熱中"));
    }

    #[test]
    fn resuming_job_is_shown_as_paused_with_the_resuming_label() {
        let c = clock();
        let mut job = printing_job();
        job.paused = true;
        job.resuming = true;
        let s = online(&c, Some(job));
        let v = view_of(&s, &c, 60, CenterView::Plain, false);
        let Phase::Printing(j) = v.phase else {
            panic!("印刷中");
        };
        assert!(j.paused && j.resuming);
    }
}
