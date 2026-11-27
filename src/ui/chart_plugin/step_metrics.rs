//! Step-response metrics over the A/B measurement interval.
//!
//! The interval start A is taken as the step instant. The final value is the
//! target curve's last sample in the interval, or, without a target curve,
//! the mean of the feedback's last 10 % of samples.

/// Fraction of the interval used as the "steady" tail.
const TAIL_FRACTION: f64 = 0.1;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StepMetrics {
    pub initial: f64,               // A 处反馈值，变量单位
    pub final_value: f64,           // 终值，变量单位
    pub step: f64,                  // 阶跃量 = 终值 − 初值
    pub rise_time: Option<f64>,     // 10%→90% 上升时间 s
    pub overshoot: f64,             // 超调量，变量单位(≥0)
    pub overshoot_pct: f64,         // 超调占阶跃量 %
    pub settling_time: Option<f64>, // 从 A 到不再出带 s
    pub steady_error: f64,          // 尾段均值 − 终值
    pub samples: usize,             // 区间反馈样本数
}

/// Compute step metrics; `None` when the interval has too few samples or no step.
pub fn step_metrics(
    feedback: &[(f64, f64)],
    target: Option<&[(f64, f64)]>,
    a: f64,
    b: f64,
    band: f64,
) -> Option<StepMetrics> {
    if !a.is_finite() || !b.is_finite() || !band.is_finite() {
        return None;
    }
    let (a, b) = (a.min(b), a.max(b));
    let window: Vec<(f64, f64)> = feedback
        .iter()
        .copied()
        .filter(|(t, y)| t.is_finite() && y.is_finite() && *t >= a && *t <= b)
        .collect();
    if window.len() < 3 {
        return None;
    }
    let initial = window[0].1;
    let tail_len = ((window.len() as f64 * TAIL_FRACTION).ceil() as usize).max(1);
    let tail = &window[window.len() - tail_len..];
    let tail_mean = tail.iter().map(|(_, y)| y).sum::<f64>() / tail.len() as f64;
    let final_value = target
        .and_then(|points| {
            points
                .iter()
                .rev()
                .find(|(t, y)| t.is_finite() && y.is_finite() && *t >= a && *t <= b)
                .map(|(_, y)| *y)
        })
        .unwrap_or(tail_mean);
    let step = final_value - initial;
    if step.abs() <= f64::EPSILON * final_value.abs().max(1.0) {
        return None;
    }
    let dir = step.signum();
    let progress = |y: f64| (y - initial) * dir / step.abs();

    let t10 = window
        .iter()
        .find(|(_, y)| progress(*y) >= 0.1)
        .map(|p| p.0);
    let t90 = window
        .iter()
        .find(|(_, y)| progress(*y) >= 0.9)
        .map(|p| p.0);
    let rise_time = match (t10, t90) {
        (Some(t10), Some(t90)) if t90 >= t10 => Some(t90 - t10),
        _ => None,
    };

    let overshoot = window
        .iter()
        .map(|(_, y)| (y - final_value) * dir)
        .fold(0.0_f64, f64::max);

    let band = band.abs();
    let last_outside = window
        .iter()
        .rposition(|(_, y)| (y - final_value).abs() > band);
    let settling_time = match last_outside {
        None => Some(0.0),
        Some(index) if index + 1 < window.len() => Some(window[index + 1].0 - a),
        Some(_) => None,
    };

    Some(StepMetrics {
        initial,
        final_value,
        step,
        rise_time,
        overshoot,
        overshoot_pct: overshoot / step.abs() * 100.0,
        settling_time,
        steady_error: tail_mean - final_value,
        samples: window.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// First-order-ish step from 0 to 100 with one overshoot sample, 1 ms grid.
    fn response() -> Vec<(f64, f64)> {
        let mut points = Vec::new();
        for i in 0..=100 {
            let t = i as f64 * 0.001;
            let y = match i {
                0..=9 => 0.0,
                10..=19 => (i - 9) as f64 * 10.0, // 10..100
                20 => 104.0,
                21 => 101.0,
                _ => 100.0,
            };
            points.push((t, y));
        }
        points
    }

    #[test]
    fn measures_rise_overshoot_and_settling() {
        let fb = response();
        let target = vec![(0.0, 100.0), (0.1, 100.0)];
        let m = step_metrics(&fb, Some(&target), 0.0, 0.1, 2.0).unwrap();
        assert_eq!(m.initial, 0.0);
        assert_eq!(m.final_value, 100.0);
        // 10% reached at i=10 (y=10), 90% at i=18 (y=90).
        assert!((m.rise_time.unwrap() - 0.008).abs() < 1e-9);
        assert!((m.overshoot - 4.0).abs() < 1e-9);
        assert!((m.overshoot_pct - 4.0).abs() < 1e-9);
        // Last sample outside ±2 is i=20 (104); settles at i=21.
        assert!((m.settling_time.unwrap() - 0.021).abs() < 1e-9);
        assert!(m.steady_error.abs() < 1e-9);
    }

    #[test]
    fn negative_steps_are_measured_with_direction() {
        let fb: Vec<(f64, f64)> = response().into_iter().map(|(t, y)| (t, -y)).collect();
        let m = step_metrics(&fb, None, 0.0, 0.1, 2.0).unwrap();
        assert_eq!(m.final_value, -100.0);
        assert!((m.overshoot - 4.0).abs() < 1e-9);
        assert!(m.rise_time.is_some());
    }

    #[test]
    fn unsettled_response_reports_none() {
        let fb = vec![(0.0, 0.0), (0.01, 50.0), (0.02, 80.0), (0.03, 95.0)];
        let target = vec![(0.0, 100.0)];
        let m = step_metrics(&fb, Some(&target), 0.0, 0.03, 2.0).unwrap();
        assert_eq!(m.settling_time, None);
        assert!((m.rise_time.unwrap() - 0.02).abs() < 1e-9);
        assert!((m.steady_error + 5.0).abs() < 1e-9);
    }

    #[test]
    fn no_step_or_too_few_samples_is_none() {
        let flat = vec![(0.0, 1.0), (0.1, 1.0), (0.2, 1.0)];
        assert!(step_metrics(&flat, None, 0.0, 0.2, 0.1).is_none());
        assert!(step_metrics(&flat[..2], None, 0.0, 0.2, 0.1).is_none());
    }

    #[test]
    fn reversed_cursors_are_accepted() {
        let fb = response();
        let a = step_metrics(&fb, None, 0.1, 0.0, 2.0).unwrap();
        let b = step_metrics(&fb, None, 0.0, 0.1, 2.0).unwrap();
        assert_eq!(a, b);
    }
}
