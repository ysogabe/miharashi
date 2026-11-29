use crate::canvas::rgba;
use crate::{Canvas, TextEngine};

pub struct Series<'a> {
    pub name: &'a str,
    pub data: &'a [f32],
    pub color: [u8; 4],
}

/// 縦軸の決め方。
#[derive(Debug, Clone, Copy)]
pub enum Scale {
    /// 0..=max に固定
    Fixed(f32),
    /// 系列の最大値を切りのよい値へ切り上げる(最小値は `min`)
    Auto { min: f32 },
}

/// `v` 以上で、1/4 刻みが切りのよい値になる最大値(例: 237 -> 240、51 -> 60)。
pub fn nice_max(v: f32, min: f32) -> f32 {
    let v = v.max(min).max(f32::MIN_POSITIVE);
    let exp = 10f32.powf(v.log10().floor());
    for m in [1.0, 1.2, 1.6, 2.0, 2.4, 3.0, 4.0, 6.0, 8.0, 10.0] {
        if m * exp >= v * 0.9999 {
            return m * exp;
        }
    }
    10.0 * exp
}

/// 複数系列の時系列折れ線グラフ(値は 0..=max、軸ラベルは %)。凡例は右上。
#[allow(clippy::too_many_arguments)]
pub fn line_chart(
    c: &mut Canvas,
    t: &mut TextEngine,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    title: &str,
    series: &[Series],
    max: f32,
) {
    line_chart_ex(c, t, x, y, w, h, title, series, Scale::Fixed(max), "%");
}

/// `line_chart` の拡張版。縦軸の自動調整と、軸ラベルの単位(`unit`)を指定できる。
/// データが 2 点未満なら、プロット領域に "--" を出す。
#[allow(clippy::too_many_arguments)]
pub fn line_chart_ex(
    c: &mut Canvas,
    t: &mut TextEngine,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    title: &str,
    series: &[Series],
    scale: Scale,
    unit: &str,
) {
    let peak = series
        .iter()
        .flat_map(|s| s.data.iter().copied())
        .filter(|v| v.is_finite())
        .fold(0.0, f32::max);
    let max = scale.resolve(peak);
    let legend: Vec<(&str, [u8; 4])> = series.iter().map(|s| (s.name, s.color)).collect();
    let (px, py, pw, ph) = frame(c, t, (x, y, w, h), title, &legend, (0.0, max), unit);
    if series.iter().all(|s| s.data.len() < 2) {
        no_data(c, t, (px, py, pw, ph));
    }
    for s in series {
        if s.data.len() < 2 {
            continue;
        }
        let pts: Vec<(f32, f32)> = s
            .data
            .iter()
            .enumerate()
            .map(|(i, v)| {
                (
                    px + pw * i as f32 / (s.data.len() - 1) as f32,
                    py + ph * (1.0 - (v / max).clamp(0.0, 1.0)),
                )
            })
            .collect();
        draw_line(c, &pts, py + ph, s.color);
    }
}

impl Scale {
    fn resolve(self, peak: f32) -> f32 {
        match self {
            Self::Fixed(m) => m,
            Self::Auto { min } => nice_max(peak, min),
        }
    }
}

type Rect = (f32, f32, f32, f32);

/// 枠・題名・凡例・縦軸の目盛りを描き、プロット領域(x, y, 幅, 高さ)を返す。
#[allow(clippy::too_many_arguments)]
fn frame(
    c: &mut Canvas,
    t: &mut TextEngine,
    (x, y, w, h): Rect,
    title: &str,
    legend: &[(&str, [u8; 4])],
    (lo, max): (f32, f32),
    unit: &str,
) -> Rect {
    c.fill_rect(x, y, w, h, rgba(16, 24, 36, 255));
    c.stroke_rect(x, y, w, h, 1.0, rgba(60, 80, 105, 255));
    t.draw(c, title, x + 16.0, y + 10.0, 24.0, [180, 200, 220, 255]);

    // 凡例がタイトルまで届くときは、収まるまで文字と間隔を縮める(最小 60%)
    let legend_w: f32 = legend.iter().map(|(n, _)| t.measure(n, 22.0) + 50.0).sum();
    let room = w - 16.0 - (16.0 + t.measure(title, 24.0) + 16.0);
    let k = (room / legend_w).clamp(0.6, 1.0);
    let mut lx = x + w - 16.0;
    for (name, color) in legend.iter().rev() {
        let tw = t.measure(name, 22.0 * k);
        lx -= tw;
        t.draw(c, name, lx, y + 12.0 + 11.0 * (1.0 - k), 22.0 * k, *color);
        lx -= 22.0 * k;
        c.fill_rect(
            lx,
            y + 21.0,
            14.0 * k,
            6.0,
            rgba(color[0], color[1], color[2], 255),
        );
        lx -= 28.0 * k;
    }

    let (px, py, pw, ph) = (x + 84.0, y + 56.0, w - 108.0, h - 80.0);
    let ticks = axis_ticks(lo, max);
    let small = max < 10.0;
    for v in ticks {
        let gy = py + ph * (1.0 - (v - lo) / (max - lo));
        c.hline(px, gy, pw, rgba(50, 66, 86, 255));
        let label = if small {
            format!("{v:.1}{unit}")
        } else {
            format!("{v:.0}{unit}")
        };
        t.draw_right(c, &label, px - 8.0, gy - 11.0, 18.0, [130, 150, 170, 255]);
    }
    (px, py, pw, ph)
}

/// 縦軸の目盛り(下から上へ)。`lo` が 0 なら 0..=max を 4 等分(従来どおり)。負の下限(`lo < 0`)
/// があれば、同じ間隔(`max / 4`)で下へ伸ばし、0 も目盛りの上に載せる。
fn axis_ticks(lo: f32, max: f32) -> Vec<f32> {
    if lo >= 0.0 || max <= 0.0 {
        return (0..=4).map(|i| max * i as f32 / 4.0).collect();
    }
    let step = max / 4.0;
    let below = (-lo / step).round() as i32;
    (-below..=4)
        .map(|i| {
            let v = step * i as f32;
            if v.abs() < step * 1e-3 { 0.0 } else { v }
        })
        .collect()
}

/// 縦軸の下限。値に負があれば(`min_v < 0`)、目盛りの間隔(`max / 4`)の整数倍で切り下げる
/// (最大 4 目盛り分まで)。負が無ければ 0。
fn axis_lo(min_v: f32, max: f32) -> f32 {
    if min_v >= 0.0 || max <= 0.0 || !max.is_finite() {
        return 0.0;
    }
    let step = max / 4.0;
    let k = ((-min_v / step) - 1e-4).ceil().clamp(1.0, 4.0);
    -k * step
}

/// プロット領域の中央に "--"。
fn no_data(c: &mut Canvas, t: &mut TextEngine, (px, py, pw, ph): Rect) {
    let mw = t.measure("--", 32.0);
    t.draw(
        c,
        "--",
        px + (pw - mw) / 2.0,
        py + ph / 2.0 - 20.0,
        32.0,
        [130, 150, 170, 255],
    );
}

fn draw_line(c: &mut Canvas, pts: &[(f32, f32)], baseline: f32, color: [u8; 4]) {
    c.fill_under(pts, baseline, rgba(color[0], color[1], color[2], 36));
    c.polyline(pts, 2.5, rgba(color[0], color[1], color[2], 255));
}

/// 時間軸の系列。`points` は (今から何秒前か, 値) で、古い順(秒前が大きい順)。
pub struct TimedSeries<'a> {
    pub name: &'a str,
    pub points: &'a [(f32, f32)],
    pub color: [u8; 4],
}

/// 時間軸に並べた折れ線グラフ。全系列で共通の横軸(右端が今、左端が `window_secs` 秒前)を使い、
/// 期間の外(古すぎる点・未来の点)・有限でない点は捨てる。隣り合う点の間が `gap_secs` を超えて空いて
/// いれば(取得できなかった区間)、そこで線を切る(欠測を詰めない)。1 点だけで孤立した点は小さな丸で
/// 描く。縦軸と枠は `line_chart_ex` と同じで、0 始まり(値に負があれば、目盛りの間隔の整数倍だけ
/// 下限を下げ、目盛りと点の座標の両方に反映する)。有効な点が 2 つ以上つながった線が 1 本も無ければ "--" を出す。
#[allow(clippy::too_many_arguments)]
pub fn timed_chart(
    c: &mut Canvas,
    t: &mut TextEngine,
    (x, y, w, h): Rect,
    title: &str,
    series: &[TimedSeries],
    window_secs: f32,
    gap_secs: f32,
    scale: Scale,
    unit: &str,
) {
    let runs: Vec<Vec<Vec<(f32, f32)>>> = series
        .iter()
        .map(|s| split_runs(s.points, window_secs, gap_secs))
        .collect();
    let peak = runs
        .iter()
        .flatten()
        .flatten()
        .map(|p| p.1)
        .fold(0.0, f32::max);
    let max = scale.resolve(peak);
    // 負の温度(レポートは -50°C まで受ける)があれば、縦軸の下限を下げる(無ければ 0 始まり)
    let lowest = runs
        .iter()
        .flatten()
        .flatten()
        .map(|p| p.1)
        .fold(0.0, f32::min);
    let lo = axis_lo(lowest, max);
    let legend: Vec<(&str, [u8; 4])> = series.iter().map(|s| (s.name, s.color)).collect();
    let (px, py, pw, ph) = frame(c, t, (x, y, w, h), title, &legend, (lo, max), unit);
    if runs.iter().flatten().all(|r| r.len() < 2) {
        no_data(c, t, (px, py, pw, ph));
    }
    for (s, runs) in series.iter().zip(&runs) {
        for run in runs {
            let pts: Vec<(f32, f32)> = run
                .iter()
                .map(|&(ago, v)| {
                    (
                        px + pw * (1.0 - ago / window_secs),
                        py + ph * (1.0 - ((v - lo) / (max - lo)).clamp(0.0, 1.0)),
                    )
                })
                .collect();
            match pts.as_slice() {
                [(x, y)] => {
                    c.fill_circle(*x, *y, 3.0, rgba(s.color[0], s.color[1], s.color[2], 255))
                }
                [] => {}
                _ => draw_line(c, &pts, py + ph, s.color),
            }
        }
    }
}

/// 期間内(`0..=window_secs`。未来の点も捨てる)の有限な点だけを残し、`gap_secs` を超えて空いた
/// ところで連なりを分ける。
/// 戻りの点は (秒前, 値) のまま(`0..=window_secs` の範囲)。
pub fn split_runs(points: &[(f32, f32)], window_secs: f32, gap_secs: f32) -> Vec<Vec<(f32, f32)>> {
    let mut runs: Vec<Vec<(f32, f32)>> = Vec::new();
    let mut prev: Option<f32> = None;
    for &(ago, v) in points {
        if !ago.is_finite() || !v.is_finite() || !(0.0..=window_secs).contains(&ago) {
            continue;
        }
        let cut = prev.is_none_or(|p| (p - ago).abs() > gap_secs);
        if cut {
            runs.push(Vec::new());
        }
        if let Some(r) = runs.last_mut() {
            r.push((ago, v));
        }
        prev = Some(ago);
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_runs_drops_old_and_non_finite_points_and_cuts_at_gaps() {
        let w = 1800.0;
        let pts = [
            (2000.0, 50.0), // 期間外
            (1790.0, 20.0),
            (1780.0, 21.0),
            (1770.0, 22.0),
            // ここから 600 秒の欠測
            (1170.0, 30.0),
            (1160.0, f32::NAN), // 捨てる
            (1150.0, 31.0),
            (f32::NAN, 5.0), // 捨てる
            (10.0, 40.0),
        ];
        let runs = split_runs(&pts, w, 40.0);
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0], [(1790.0, 20.0), (1780.0, 21.0), (1770.0, 22.0)]);
        assert_eq!(runs[1], [(1170.0, 30.0), (1150.0, 31.0)]);
        assert_eq!(runs[2], [(10.0, 40.0)]);
        // ちょうど gap の間隔なら続ける(超えたときだけ切る)
        let runs = split_runs(&[(100.0, 1.0), (60.0, 2.0), (19.0, 3.0)], w, 40.0);
        assert_eq!(runs.len(), 2);
        assert!(split_runs(&[], w, 40.0).is_empty());
        // 未来の点(秒前が負)も期間外として捨てる。ちょうど 0 は残す
        let runs = split_runs(
            &[(30.0, 1.0), (0.0, 2.0), (-5.0, 3.0), (-1.0, 4.0)],
            w,
            40.0,
        );
        assert_eq!(runs, [vec![(30.0, 1.0), (0.0, 2.0)]]);
    }

    fn px(c: &Canvas, x: f32, y: f32) -> [u8; 4] {
        let (x, y) = (x as u32, y as u32);
        let i = ((y * c.width() + x) * 4) as usize;
        let d = c.pixmap.data();
        [d[i], d[i + 1], d[i + 2], d[i + 3]]
    }

    /// 同じ点を、時間軸で描いたときと(今は古い値が混ざらず)欠測が詰まらないこと。
    #[test]
    fn timed_chart_keeps_the_time_axis_and_leaves_a_gap_for_missing_samples() {
        let mut t = TextEngine::new("Noto Sans CJK JP");
        let (w, h) = (700.0, 300.0);
        let mut draw = |points: &[(f32, f32)]| {
            let mut c = Canvas::new(w as u32, h as u32);
            c.clear(rgba(0, 0, 0, 255));
            let s = [TimedSeries {
                name: "a",
                points,
                color: [255, 0, 0, 255],
            }];
            timed_chart(
                &mut c,
                &mut t,
                (0.0, 0.0, w, h),
                "t",
                &s,
                1800.0,
                40.0,
                Scale::Fixed(100.0),
                "",
            );
            c
        };
        // プロット領域: x 84..(84+592)、y 56..(56+220)
        let (px0, pw, py0, ph) = (84.0, w - 108.0, 56.0, h - 80.0);
        let at = |ago: f32| px0 + pw * (1.0 - ago / 1800.0);
        let row = py0 + ph * 0.5 + 0.0; // 値 50 の高さ
        // 全期間にわたって 50 の水平線(10 秒おき)
        let full: Vec<(f32, f32)> = (0..180).map(|i| (1790.0 - i as f32 * 10.0, 50.0)).collect();
        let c = draw(&full);
        assert_eq!(px(&c, at(900.0), row)[0], 255, "中ほども線がある");
        // 600 秒〜1200 秒前が欠測: そこには線がない
        let gapped: Vec<(f32, f32)> = full
            .iter()
            .copied()
            .filter(|(ago, _)| !(600.0..=1200.0).contains(ago))
            .collect();
        let c = draw(&gapped);
        assert_eq!(px(&c, at(1500.0), row)[0], 255, "前半の線");
        assert_eq!(px(&c, at(100.0), row)[0], 255, "後半の線");
        assert_ne!(px(&c, at(900.0), row)[0], 255, "欠測の区間は空く");
        // 期間より古い点は描かない(左端にはみ出さない)
        let old = [
            (2400.0, 50.0),
            (2390.0, 50.0),
            (1000.0, 50.0),
            (990.0, 50.0),
        ];
        let c = draw(&old);
        assert_ne!(px(&c, at(1795.0), row)[0], 255);
        assert_eq!(px(&c, at(995.0), row)[0], 255);
    }

    /// 負の値があるとき、縦軸の下限を下げる(目盛りと点の両方に反映)。負が無ければ 0 始まりのまま。
    #[test]
    fn timed_chart_extends_the_axis_below_zero_for_negative_values() {
        assert_eq!(axis_lo(0.0, 100.0), 0.0);
        assert_eq!(axis_lo(5.0, 100.0), 0.0);
        assert_eq!(axis_lo(-10.0, 100.0), -25.0);
        assert_eq!(axis_lo(-25.0, 100.0), -25.0);
        assert_eq!(axis_lo(-26.0, 100.0), -50.0);
        assert_eq!(axis_lo(-1e6, 100.0), -100.0);
        assert_eq!(axis_ticks(0.0, 100.0), [0.0, 25.0, 50.0, 75.0, 100.0]);
        let ticks = axis_ticks(-25.0, 100.0);
        assert_eq!(ticks, [-25.0, 0.0, 25.0, 50.0, 75.0, 100.0]);

        let mut t = TextEngine::new("Noto Sans CJK JP");
        let (w, h) = (700.0, 300.0);
        let mut draw = |v: f32| {
            let mut c = Canvas::new(w as u32, h as u32);
            c.clear(rgba(0, 0, 0, 255));
            let pts: Vec<(f32, f32)> = (0..180).map(|i| (1790.0 - i as f32 * 10.0, v)).collect();
            let s = [TimedSeries {
                name: "a",
                points: &pts,
                color: [255, 0, 0, 255],
            }];
            timed_chart(
                &mut c,
                &mut t,
                (0.0, 0.0, w, h),
                "t",
                &s,
                1800.0,
                40.0,
                Scale::Fixed(100.0),
                "",
            );
            c
        };
        let (px0, pw, py0, ph) = (84.0, w - 108.0, 56.0, h - 80.0);
        let mid = px0 + pw * 0.5;
        // 0 と -10: -10 のときは下限が -25 に下がり、-10 の線は底(-25)より上の 0.12 の高さにある
        let neg = draw(-10.0);
        let row = py0 + ph * (1.0 - 15.0 / 125.0);
        assert_eq!(
            px(&neg, mid, row)[0],
            255,
            "-10 は 0 より下の目盛りの間に描く"
        );
        assert_ne!(px(&neg, mid, py0 + ph - 2.0)[0], 255);
        let zero = draw(0.0);
        let row0 = py0 + ph; // 負が無いので 0 は底
        assert_eq!(px(&zero, mid, row0 - 1.0)[0], 255);
        // 同じ 0 始まりのままなら、0 の線と -10 の線は違う絵になる
        assert_ne!(neg.pixmap.data(), zero.pixmap.data());
    }
}
