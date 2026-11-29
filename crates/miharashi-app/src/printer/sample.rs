//! `miharashi png` が書く PRINTER 画面の見本(偽のデータ)。
//!
//! 値はすべて作り物で、実機のファイル名・IP・識別子・カメラの映像は使わない。偽のスナップショットを本番と同じ
//! `view_of` に通して描くので、状態の表の各行の描き分けも本番と同じ経路になる。
use super::model3mf::{Limits, fixture, load_archive};
use super::report::{
    AceBox, AceSlot, Drying, ErrorContext, ErrorSource, Job, JobEnd, JobState, PrinterError,
    PrinterState, ReportKind, Temp,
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
/// 長いジョブ名の見本(作り物。1920×1080 の中央のカードでも「…」で切れる長さ)。
const LONG_NAME: &str = "見本の長いファイル名_PETG_0.2mm_ベンチ_ブラケット_ケース_ふた_底_試作_第3版_最終_確認用_仮_2色_白_赤_見本の長いファイル名_PETG_0.2mm_ベンチ_ブラケット_ケース.gcode";
/// 長いエラーの原文の見本(作り物。120 文字を超える)。
const LONG_MESSAGE: &str = "見本のエラーの原文です。ノズルの温度が上がりません。ヒーターの断線の可能性があります。電源を切って内部の配線を確認してください。それでも直らないときは、販売店かメーカーの窓口に連絡して、表示されたコードを伝えてください。この文章は見本で、実機の原文ではありません。";
/// 長い見本を描く画面の大きさ。
const LONG_SIZE: (u32, u32) = (1920, 1080);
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
        model_name: None,
        state: Some("printing".to_string()),
        state_kind: Some(JobState::Printing),
        task_id: Some(1),
        print_status: Some(1),
        progress: Some(42),
        curr_layer: Some(123),
        total_layers: Some(456),
        print_time_min: Some(61),
        remain_time_min: Some(83),
        paused: false,
        resuming: false,
        end: None,
    }
}

fn long_job() -> Job {
    Job {
        filename: Some(LONG_NAME.to_string()),
        model_name: None,
        ..sample_job()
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

fn sample_error_with(wall: &DateTime<Local>, msg: &str, filename: &str) -> PrinterError {
    PrinterError {
        source: ErrorSource::Report(ReportKind::Tempature),
        code: 20101,
        msg: msg.to_string(),
        occurrence: 1,
        opened_at: SystemTime::from(*wall),
        // 開いた時点のジョブ・温度(見本の値)
        at_open: ErrorContext {
            filename: Some(filename.to_string()),
            progress: Some(42),
            layer: Some(123),
            total_layers: Some(456),
            nozzle: Some(215),
            bed: Some(60),
        },
    }
}

fn sample_error(wall: &DateTime<Local>) -> PrinterError {
    sample_error_with(wall, SAMPLE_MESSAGE, SAMPLE_NAME)
}

/// フィラメント切れの見本(実機の電文に似せた作り物): 一時停止中で、スロット 1 が切れ(status 4)、
/// スロット 3 が空(status 7、抜いた直後なので材質が空・色 0,0,0)。`resuming` なら再開の途中(エラーは閉じている)。
fn runout_snapshot(now: Instant, wall: &DateTime<Local>, resuming: bool) -> PrinterSnapshot {
    let job = Job {
        state: Some("paused".to_string()),
        paused: true,
        resuming,
        ..sample_job()
    };
    let mut s = base_snapshot(now, Some(job));
    if let Some(b) = s.state.ace.first_mut() {
        b.loaded_slot = None;
        if let Some(slot) = b.slots.get_mut(0) {
            slot.status = Some(4);
        }
        if let Some(slot) = b.slots.get_mut(2) {
            slot.material = None;
            slot.color = Some([0, 0, 0]);
            slot.status = Some(7);
        }
    }
    if !resuming {
        s.state.errors = vec![PrinterError {
            source: ErrorSource::Report(ReportKind::Print),
            code: 10107,
            msg: "Filament is runout".to_string(),
            occurrence: 1,
            opened_at: SystemTime::from(*wall),
            at_open: ErrorContext {
                filename: Some(SAMPLE_NAME.to_string()),
                progress: Some(42),
                layer: Some(123),
                total_layers: Some(456),
                nozzle: Some(215),
                bed: Some(60),
            },
        }];
    }
    s
}

fn base_snapshot(now: Instant, job: Option<Job>) -> PrinterSnapshot {
    PrinterSnapshot {
        generation: 1,
        link: Link::Online,
        subscribed: true,
        last_info_at: Some(now),
        remain_at: Some(now),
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

/// 見本の作り物のサムネイル(3D の下地)。実際のモデルの絵ではない。偽の .gcode.3mf(メモリ上)に PNG として入れ、
/// 本番と同じ読み込み(`model3mf::load_archive`)を通して取り出す。
fn fake_thumbnail() -> Arc<Pixmap> {
    Arc::new(thumbnail_via_loader().unwrap_or_else(fake_picture))
}

/// 偽の .gcode.3mf を作って本番の読み込みに通し、サムネイルを取り出す(失敗したら `None`)。
fn thumbnail_via_loader() -> Option<Pixmap> {
    let bytes = fixture::standard_3mf(Some(&fixture::png_of(&fake_picture())));
    load_archive(
        std::io::Cursor::new(&bytes[..]),
        bytes.len() as u64,
        &Limits::PRODUCTION,
    )
    .ok()?
    .thumbnail
    .ok()
}

fn fake_picture() -> Pixmap {
    let mut c = Canvas::new(640, 640);
    c.clear(rgba(40, 52, 70, 255));
    c.fill_rect(0.0, 440.0, 640.0, 200.0, rgba(58, 72, 94, 255));
    c.fill_round_rect(150.0, 250.0, 340.0, 220.0, 24.0, rgba(214, 90, 70, 255));
    c.fill_round_rect(210.0, 150.0, 220.0, 130.0, 20.0, rgba(236, 120, 96, 255));
    c.fill_circle(320.0, 360.0, 56.0, rgba(40, 52, 70, 255));
    c.pixmap
}

fn framed(label: &str, content: FrameContent) -> CenterView {
    CenterView::Framed(FrameView {
        label: label.to_string(),
        content,
    })
}

/// 見本の名前と、その view。状態の表の各行と中央の候補を並べる。
/// 印刷の準備中のジョブ(層・残り時間はまだ無い)。実機の `state` と `print_status` の組(POC-009 付録 B)。
fn preparing_job(kind: JobState, state: &str, print_status: u8) -> Job {
    Job {
        state: Some(state.to_string()),
        state_kind: Some(kind),
        print_status: Some(print_status),
        progress: Some(0),
        curr_layer: None,
        total_layers: None,
        print_time_min: None,
        remain_time_min: None,
        ..sample_job()
    }
}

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
    let runout = runout_snapshot(now, &wall, false);
    let resuming = runout_snapshot(now, &wall, true);
    let preheating = base_snapshot(
        now,
        Some(preparing_job(JobState::Preheating, "preheating", 6)),
    );
    let leveling = base_snapshot(
        now,
        Some(preparing_job(JobState::AutoLeveling, "auto_leveling", 9)),
    );
    vec![
        ("printer", v(&printing, CenterView::Plain, false)),
        (
            "printer-filament-runout",
            v(&runout, CenterView::Plain, false),
        ),
        ("printer-resuming", v(&resuming, CenterView::Plain, false)),
        (
            "printer-preheating",
            v(&preheating, CenterView::Plain, false),
        ),
        (
            "printer-auto-leveling",
            v(&leveling, CenterView::Plain, false),
        ),
        (
            "printer-preheating-camera",
            v(
                &preheating,
                framed(
                    "カメラ",
                    FrameContent::Message("カメラに接続しています".to_string()),
                ),
                false,
            ),
        ),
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

/// 長いジョブ名・長いエラーの原文の見本(1920×1080 用)。名前は `printer-long-*`。
fn long_views(clock: &Clock) -> Vec<(&'static str, PrinterView)> {
    let mut s = base_snapshot(clock.now, Some(long_job()));
    let name_only = view_of(&s, clock, STALE_SECS, CenterView::Plain, false);
    s.state.errors = vec![sample_error_with(&clock.wall, LONG_MESSAGE, LONG_NAME)];
    let v = |folded: bool| view_of(&s, clock, STALE_SECS, CenterView::Plain, folded);
    vec![
        ("printer-long-name", name_only),
        ("printer-long-error", v(false)),
        ("printer-long-error-folded", v(true)),
    ]
}

/// 長い原文の全画面のアラート。
fn long_alert(clock: &Clock) -> Option<PrinterAlertView> {
    let mut s = base_snapshot(clock.now, Some(long_job()));
    s.state.errors = vec![sample_error_with(&clock.wall, LONG_MESSAGE, LONG_NAME)];
    view_of(&s, clock, STALE_SECS, CenterView::Plain, false)
        .error
        .map(|e| e.card)
}

/// 全画面のアラートの見本(確かめられたエラー)。
fn alert_sample(clock: &Clock) -> Option<PrinterAlertView> {
    let mut s = base_snapshot(clock.now, Some(sample_job()));
    s.state.errors = vec![sample_error(&clock.wall)];
    view_of(&s, clock, STALE_SECS, CenterView::Plain, false)
        .error
        .map(|e| e.card)
}

/// フィラメント切れの全画面のアラートの見本。
fn runout_alert(clock: &Clock) -> Option<PrinterAlertView> {
    let s = runout_snapshot(clock.now, &clock.wall, false);
    view_of(&s, clock, STALE_SECS, CenterView::Plain, false)
        .error
        .map(|e| e.card)
}

/// 見本の PNG を `out` に書く。名前は `printer*` と `alert-printer*`。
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
    c.save_png(&out.join("alert-printer.png"))?;
    // フィラメント切れ(実機の電文に似せた見本)の全画面のアラート。下の画面は、一時停止中・スロット 1 が切れ
    let alert = runout_alert(&clock).ok_or("見本のフィラメント切れのカードを作れない")?;
    let paused = runout_snapshot(clock.now, &clock.wall, true);
    printer_screen(
        &mut c,
        text,
        &view_of(&paused, &clock, STALE_SECS, CenterView::Plain, false),
    );
    miharashi_render::alert::overlay(
        &mut c,
        text,
        &miharashi_render::alert::AlertView::Printer(alert),
    );
    c.save_png(&out.join("alert-printer-filament.png"))?;
    // 長いジョブ名・長い原文(1920×1080。カードと畳んだ帯に収まる)
    let mut c = Canvas::new(LONG_SIZE.0, LONG_SIZE.1);
    for (name, view) in long_views(&clock) {
        printer_screen(&mut c, text, &view);
        c.save_png(&out.join(format!("{name}-1920.png")))?;
    }
    let alert = long_alert(&clock).ok_or("見本の長いエラーのカードを作れない")?;
    let printing = base_snapshot(clock.now, Some(long_job()));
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
    c.save_png(&out.join("alert-printer-long-1920.png"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `printer-3d-thumb` のサムネイルは、偽の 3MF を本番の読み込みに通して取り出したもの(元の絵への黙った
    /// 切り替えではない)。
    #[test]
    fn the_thumbnail_sample_comes_through_the_real_loader() {
        let via = thumbnail_via_loader().expect("偽の 3MF から読める");
        let picture = fake_picture();
        assert_eq!((via.width(), via.height()), (640, 640));
        assert!(via.data() == picture.data(), "PNG を通しても同じ絵(可逆)");
    }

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
            "printer-filament-runout",
            "printer-resuming",
            "printer-preheating",
            "printer-auto-leveling",
            "printer-preheating-camera",
        ] {
            assert!(names.contains(&want), "{want}");
        }
        assert!(alert_sample(&clock).is_some_and(|a| a.confirmed));
        let runout = runout_alert(&clock).expect("フィラメント切れのカード");
        assert_eq!(
            runout.kind,
            miharashi_render::printer::PrinterAlertKind::FilamentRunout
        );
        assert_eq!(runout.message, super::super::view::FILAMENT_RUNOUT_GUIDE);
    }

    /// 長いジョブ名は「…」で終わり、長い原文(120 文字超)はカード・全画面のアラート・畳んだ帯のどれでも
    /// 枠に収まる(1920×1080)。
    #[test]
    fn long_names_and_messages_fit_the_card_and_the_folded_band_at_1920() {
        use miharashi_render::printer::{
            MESSAGE_CHARS, alert_card_rect, card_message_lines, card_text_width, card_unit,
            folded_band_text, job_name_box, job_name_text, layout,
        };
        let clock = Clock {
            now: Instant::now(),
            wall: fixed_wall(),
        };
        assert!(LONG_MESSAGE.chars().count() > MESSAGE_CHARS);
        let mut t = TextEngine::new("Noto Sans CJK JP");
        let l = layout(LONG_SIZE.0, LONG_SIZE.1);
        // ジョブ名: 枠に収まり、切れたら「…」
        let (name, size) = job_name_text(&mut t, &l, LONG_NAME);
        let (_, max_w) = job_name_box(l.plain().job, l.k);
        assert!(name.ends_with('…'), "{name}");
        assert!(t.measure(&name, size) <= max_w + 0.01);
        // カード(画面の中・全画面)の原文: 3 行以内で、各行が幅に収まり、末尾は「…」
        for rect in [l.card(), alert_card_rect(LONG_SIZE.0, LONG_SIZE.1)] {
            let lines = card_message_lines(&mut t, rect, LONG_MESSAGE);
            assert!((1..=3).contains(&lines.len()), "{lines:?}");
            let size = 38.0 * card_unit(rect);
            for line in &lines {
                assert!(
                    t.measure(line, size) <= card_text_width(rect) + 0.01,
                    "{line}"
                );
            }
            assert!(lines.last().is_some_and(|x| x.ends_with('…')), "{lines:?}");
        }
        // 見本の view は、この長い値をそのまま持つ(カードのファイル名・原文)
        let views = long_views(&clock);
        let (_, folded) = views
            .iter()
            .find(|(n, _)| *n == "printer-long-error-folded")
            .expect("畳んだ見本");
        assert!(folded.error.as_ref().is_some_and(|e| e.folded
            && e.card.message == LONG_MESSAGE
            && e.card.filename.as_deref() == Some(LONG_NAME)));
        // 畳んだ帯: 時計の手前の幅に収まる
        let band = folded_band_text(&mut t, &l, folded).expect("確かめられたエラーは帯");
        assert!(t.measure(&band.text, band.size) <= band.room + 0.01);
        assert!(long_alert(&clock).is_some_and(|a| a.confirmed));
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
        strings.push(LONG_NAME.to_string());
        strings.push(LONG_MESSAGE.to_string());
        assert!(strings.len() > 10);
        for s in strings {
            assert_eq!(r.clean(&s, 200), s, "{s}");
        }
    }
}
