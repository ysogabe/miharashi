//! `miharashi png` が書く PRINTER 画面の見本(偽のデータ)。
//!
//! 値はすべて作り物で、実機のファイル名・IP・識別子・カメラの映像は使わない。偽のスナップショットを本番と同じ
//! `view_of` に通して描くので、状態の表の各行の描き分けも本番と同じ経路になる。
use super::report::{
    AceBox, AceSlot, Drying, ErrorSource, Job, JobEnd, PrinterError, PrinterState, ReportKind, Temp,
};
use super::view::{Clock, view_of};
use super::{Link, LinkError, PrinterSnapshot, TempSample};
use chrono::{DateTime, Local, TimeZone};
use miharashi_render::canvas::rgba;
use miharashi_render::printer::{
    CenterView, FrameContent, FrameView, PrinterAlertView, PrinterView, printer_screen,
};
use miharashi_render::{Canvas, Pixmap, TextEngine};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

/// 見本のジョブ名(長い日本語。実機のファイル名ではない)。
const SAMPLE_NAME: &str = "長い日本語のファイル名の例_PETG_0.2mm.gcode";
/// 見本のエラーの原文(作り物。長くて折り返す)。
const SAMPLE_MESSAGE: &str = "ノズルの温度が上がりません(見本の文言です)。ヒーターの断線の可能性があります。電源を切って内部の配線を確認してください。";
/// 見本の `stale_secs`。
const STALE_SECS: u64 = 60;

/// 固定の壁時計(いつ作っても同じ絵にする)。
fn fixed_wall() -> DateTime<Local> {
    Local
        .with_ymd_and_hms(2026, 1, 1, 12, 0, 0)
        .single()
        .unwrap_or_else(Local::now)
}

fn sample_job() -> Job {
    Job {
        filename: Some(SAMPLE_NAME.to_string()),
        state: Some("printing".to_string()),
        state_kind: None,
        task_id: Some(1),
        print_status: Some(1),
        progress: Some(42),
        curr_layer: Some(123),
        total_layers: Some(456),
        print_time_min: Some(61),
        remain_time_min: Some(83),
        paused: false,
        end: None,
    }
}

fn sample_ace() -> Vec<AceBox> {
    let slot = |index: u8, material: &str, color: [u8; 3]| AceSlot {
        index,
        material: Some(material.to_string()),
        color: Some(color),
        status: Some(5),
    };
    vec![AceBox {
        id: 0,
        feed_code: None,
        loaded_slot: Some(1),
        temp: Some(32),
        drying: Drying {
            status: Some(1),
            target_temp: Some(55),
            duration_min: Some(240),
            remain_min: Some(95),
        },
        slots: vec![
            slot(0, "PLA", [240, 240, 240]),
            slot(1, "PETG", [230, 70, 50]),
            slot(2, "TPU", [30, 30, 30]),
            slot(3, "ABS", [50, 120, 220]),
        ],
    }]
}

/// 温度の履歴(30 分): 昇温して、目標の近くで揺れる。
fn sample_temps(now: Instant) -> super::TempHistory {
    let mut h = super::TempHistory::default();
    for i in 0..180u64 {
        let ago = Duration::from_secs((179 - i) * 10);
        let ramp = (i as f32 / 20.0).min(1.0);
        let wobble = ((i as f32) * 0.7).sin() * 2.0;
        h.push(TempSample {
            at: now.checked_sub(ago).unwrap_or(now),
            nozzle: Some((25.0 + ramp * 190.0 + wobble) as i32),
            bed: Some((25.0 + ramp * 35.0 + wobble / 4.0) as i32),
        });
    }
    h
}

fn sample_error(wall: &DateTime<Local>) -> PrinterError {
    PrinterError {
        source: ErrorSource::Report(ReportKind::Tempature),
        code: 20101,
        msg: SAMPLE_MESSAGE.to_string(),
        occurrence: 1,
        opened_at: SystemTime::from(*wall),
    }
}

fn base_snapshot(now: Instant, job: Option<Job>) -> PrinterSnapshot {
    PrinterSnapshot {
        generation: 1,
        link: Link::Online,
        subscribed: true,
        last_info_at: Some(now),
        state: PrinterState {
            model_name: Some("Kobra 3".to_string()),
            firmware: Some("1.0.0".to_string()),
            printer_state: Some(if job.is_some() { "busy" } else { "free" }.to_string()),
            job,
            nozzle: Temp {
                current: Some(215),
                target: Some(220),
            },
            bed: Temp {
                current: Some(60),
                target: Some(60),
            },
            ace: sample_ace(),
            ..PrinterState::default()
        },
        temps: sample_temps(now),
        camera_present: true,
        ..PrinterSnapshot::initial()
    }
}

/// 見本の作り物のサムネイル(3D の下地)。実際のモデルの絵ではない。
fn fake_thumbnail() -> Arc<Pixmap> {
    let mut c = Canvas::new(640, 640);
    c.clear(rgba(40, 52, 70, 255));
    c.fill_rect(0.0, 440.0, 640.0, 200.0, rgba(58, 72, 94, 255));
    c.fill_round_rect(150.0, 250.0, 340.0, 220.0, 24.0, rgba(214, 90, 70, 255));
    c.fill_round_rect(210.0, 150.0, 220.0, 130.0, 20.0, rgba(236, 120, 96, 255));
    c.fill_circle(320.0, 360.0, 56.0, rgba(40, 52, 70, 255));
    Arc::new(c.pixmap)
}

fn framed(label: &str, content: FrameContent) -> CenterView {
    CenterView::Framed(FrameView {
        label: label.to_string(),
        content,
    })
}

/// 見本の名前と、その view。状態の表の各行と中央の候補を並べる。
fn views(clock: &Clock) -> Vec<(&'static str, PrinterView)> {
    let (now, wall) = (clock.now, clock.wall);
    let v = |s: &PrinterSnapshot, center: CenterView, folded: bool| {
        view_of(s, clock, STALE_SECS, center, folded)
    };
    let printing = base_snapshot(now, Some(sample_job()));
    let finished = Job {
        end: Some(JobEnd::Finished),
        remain_time_min: Some(0),
        progress: Some(100),
        ..sample_job()
    };
    let idle = PrinterSnapshot {
        state: PrinterState {
            ace: sample_ace(),
            ..base_snapshot(now, Some(finished)).state
        },
        ..base_snapshot(now, None)
    };
    // STALE: 最後の info が 3 分前
    let stale_clock = Clock {
        now: now + Duration::from_secs(180),
        wall,
    };
    let offline = PrinterSnapshot {
        link: Link::Offline {
            since: stale_clock.now,
            reason: LinkError::Unreachable,
        },
        ..printing.clone()
    };
    let mut errored = printing.clone();
    errored.state.errors = vec![sample_error(&wall)];
    let mut offline_error = offline.clone();
    offline_error.state.errors = vec![sample_error(&wall)];
    let stale_view = view_of(
        &printing,
        &stale_clock,
        STALE_SECS,
        CenterView::Plain,
        false,
    );
    let offline_view = view_of(&offline, &stale_clock, STALE_SECS, CenterView::Plain, false);
    let offline_error_view = view_of(
        &offline_error,
        &stale_clock,
        STALE_SECS,
        CenterView::Plain,
        false,
    );
    let thumb = framed("3D", FrameContent::Image(fake_thumbnail()));
    vec![
        ("printer", v(&printing, CenterView::Plain, false)),
        ("printer-idle", v(&idle, CenterView::Plain, false)),
        ("printer-stale", stale_view),
        ("printer-offline", offline_view),
        ("printer-offline-error", offline_error_view),
        ("printer-error", v(&errored, CenterView::Plain, false)),
        ("printer-error-folded", v(&errored, CenterView::Plain, true)),
        ("printer-3d-thumb", v(&printing, thumb, false)),
        (
            "printer-camera",
            v(
                &printing,
                framed(
                    "カメラ",
                    FrameContent::Message("カメラに接続しています".to_string()),
                ),
                false,
            ),
        ),
        (
            "printer-connecting",
            v(&PrinterSnapshot::initial(), CenterView::Plain, false),
        ),
        (
            "printer-waiting",
            v(
                &PrinterSnapshot {
                    subscribed: true,
                    ..PrinterSnapshot::initial()
                },
                CenterView::Plain,
                false,
            ),
        ),
    ]
}

/// 全画面のアラートの見本(確かめられたエラー)。
fn alert_sample(clock: &Clock) -> Option<PrinterAlertView> {
    let mut s = base_snapshot(clock.now, Some(sample_job()));
    s.state.errors = vec![sample_error(&clock.wall)];
    view_of(&s, clock, STALE_SECS, CenterView::Plain, false)
        .error
        .map(|e| e.card)
}

/// 見本の PNG を `out` に書く。名前は `printer*` と `alert-printer`。
pub fn write_fixtures(
    out: &std::path::Path,
    size: (u32, u32),
    text: &mut TextEngine,
) -> Result<(), String> {
    let clock = Clock {
        now: Instant::now(),
        wall: fixed_wall(),
    };
    let mut c = Canvas::new(size.0, size.1);
    for (name, view) in views(&clock) {
        printer_screen(&mut c, text, &view);
        c.save_png(&out.join(format!("{name}.png")))?;
    }
    // 全画面のアラート: 印刷中の画面の上に暗幕とカードを重ねる
    let alert = alert_sample(&clock).ok_or("見本のエラーのカードを作れない")?;
    let printing = base_snapshot(clock.now, Some(sample_job()));
    printer_screen(
        &mut c,
        text,
        &view_of(&printing, &clock, STALE_SECS, CenterView::Plain, false),
    );
    miharashi_render::alert::overlay(
        &mut c,
        text,
        &miharashi_render::alert::AlertView::Printer(alert),
    );
    c.save_png(&out.join("alert-printer.png"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixtures_cover_every_state_row_and_come_from_the_real_conversion() {
        let clock = Clock {
            now: Instant::now(),
            wall: fixed_wall(),
        };
        let names: Vec<_> = views(&clock).into_iter().map(|(n, _)| n).collect();
        for want in [
            "printer",
            "printer-idle",
            "printer-stale",
            "printer-offline",
            "printer-error",
            "printer-error-folded",
            "printer-3d-thumb",
        ] {
            assert!(names.contains(&want), "{want}");
        }
        assert!(alert_sample(&clock).is_some_and(|a| a.confirmed));
    }

    /// 見本の文字列は、本番の伏せる処理(`Redactor`)を通しても変わらない = IP・URL・MAC・長い英数字の並びを含まない。
    #[test]
    fn fixture_strings_contain_nothing_the_redactor_would_mask() {
        use super::super::report::Redactor;
        let clock = Clock {
            now: Instant::now(),
            wall: fixed_wall(),
        };
        let r = Redactor::without_secrets();
        let mut strings: Vec<String> = Vec::new();
        for (_, v) in views(&clock) {
            strings.extend(v.model_name);
            if let Some(ace) = v.ace {
                strings.extend(ace.slots.into_iter().filter_map(|s| s.material));
            }
            if let Some(e) = v.error {
                strings.push(e.card.message);
                strings.extend(e.card.filename);
            }
            if let miharashi_render::printer::Phase::Printing(j) = v.phase {
                strings.push(j.name);
            }
        }
        strings.push(SAMPLE_NAME.to_string());
        assert!(strings.len() > 10);
        for s in strings {
            assert_eq!(r.clean(&s, 200), s, "{s}");
        }
    }
}
