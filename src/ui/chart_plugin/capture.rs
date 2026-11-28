//! Triggered captures: trigger detection on host samples, capture slicing,
//! parameter snapshots/diffs and the capture-set file format.
//!
//! Times inside a capture are seconds relative to the trigger sample (t = 0).
//! The trigger is judged on already-acquired host samples, so its timing
//! resolution equals the host sampling period.

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// Capture-set file format marker and version.
pub const FILE_FORMAT: &str = "MemRW3-capture-set";
pub const FILE_VERSION: u32 = 1;
/// Captures kept in memory; the oldest is dropped first.
pub const MAX_CAPTURES: usize = 50;

/// Edge/level condition evaluated between consecutive samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TriggerEdge {
    Rising,  // 上升沿：前值 < 阈值 ≤ 当前值
    Falling, // 下降沿：前值 > 阈值 ≥ 当前值
    Either,  // 任一方向越过阈值
    Equals,  // 变为等于阈值（适合状态枚举）
    Change,  // 值发生变化，忽略阈值
}

impl TriggerEdge {
    pub const ALL: [TriggerEdge; 5] = [
        TriggerEdge::Rising,
        TriggerEdge::Falling,
        TriggerEdge::Either,
        TriggerEdge::Equals,
        TriggerEdge::Change,
    ];

    pub fn label(self) -> &'static str {
        match self {
            TriggerEdge::Rising => "上升越过",
            TriggerEdge::Falling => "下降越过",
            TriggerEdge::Either => "任意越过",
            TriggerEdge::Equals => "变为等于",
            TriggerEdge::Change => "值变化",
        }
    }

    pub fn uses_threshold(self) -> bool {
        self != TriggerEdge::Change
    }

    /// True when the step from `prev` to `cur` fires the trigger.
    pub fn fires(self, prev: f64, cur: f64, threshold: f64) -> bool {
        if !prev.is_finite() || !cur.is_finite() {
            return false;
        }
        let rising = prev < threshold && cur >= threshold;
        let falling = prev > threshold && cur <= threshold;
        match self {
            TriggerEdge::Rising => rising,
            TriggerEdge::Falling => falling,
            TriggerEdge::Either => rising || falling,
            TriggerEdge::Equals => prev != threshold && cur == threshold,
            TriggerEdge::Change => prev != cur,
        }
    }

    /// Human-readable condition, e.g. "state 变为等于 2".
    pub fn describe(self, curve: &str, threshold: f64) -> String {
        if self.uses_threshold() {
            format!("{curve} {} {}", self.label(), trim_number(threshold))
        } else {
            format!("{curve} {}", self.label())
        }
    }
}

/// Trigger timing and repetition settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TriggerWindow {
    pub pre_s: f64,  // 触发前保留时长 s，≥0
    pub post_s: f64, // 触发后采集时长 s，>0
}

/// First sample index (at or after `from`) whose step from the previous sample
/// fires the trigger; returns the trigger time.
pub fn find_trigger(
    data: &VecDeque<egui_plot::PlotPoint>,
    from: usize,
    edge: TriggerEdge,
    threshold: f64,
) -> Option<f64> {
    let start = from.max(1);
    (start..data.len())
        .find(|&i| edge.fires(data[i - 1].y, data[i].y, threshold))
        .map(|i| data[i].x)
}

/// Samples of one curve inside [t0 - pre, t0 + post], re-based to t0.
pub fn slice_relative(
    data: &VecDeque<egui_plot::PlotPoint>,
    t0: f64,
    window: TriggerWindow,
) -> Vec<[f64; 2]> {
    let (lo, hi) = (t0 - window.pre_s, t0 + window.post_s);
    let start = data.partition_point(|p| p.x < lo);
    data.iter()
        .skip(start)
        .take_while(|p| p.x <= hi)
        .filter(|p| p.x.is_finite() && p.y.is_finite())
        .map(|p| [p.x - t0, p.y])
        .collect()
}

/// One curve stored in a capture.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaptureCurve {
    pub curve: String,    // 曲线名
    pub variable: String, // 变量路径
    #[serde(default)]
    pub comment: String, // 中文注释
    pub color: [u8; 4],   // RGBA
    pub points: Vec<[f64; 2]>, // [相对触发 s, 值]
}

/// Value of one table variable when the trigger fired.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParamValue {
    pub variable: String, // 变量路径
    pub value: String,    // 十进制文本
}

/// One triggered capture.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Capture {
    pub id: u64,             // 本次运行内序号
    pub unix_ms: u64,        // 触发时主机 Unix 毫秒
    pub session_time_s: f64, // 触发时刻，会话时间 s
    pub condition: String,   // 触发条件说明
    pub pre_s: f64,          // 触发前时长 s
    pub post_s: f64,         // 触发后时长 s
    #[serde(default)]
    pub truncated: bool, // 后段未采满就停止
    #[serde(default)]
    pub note: String, // 用户备注
    pub curves: Vec<CaptureCurve>, // 各曲线数据
    #[serde(default)]
    pub params: Vec<ParamValue>, // 触发时表格变量值
}

impl Capture {
    pub fn curve(&self, name: &str) -> Option<&CaptureCurve> {
        self.curves.iter().find(|c| c.curve == name)
    }

    pub fn param(&self, variable: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|p| p.variable == variable)
            .map(|p| p.value.as_str())
    }
}

/// Parameters whose value differs from `prev`: (variable, old, new).
/// Variables present in only one snapshot are reported with "—".
pub fn param_diff(prev: &Capture, cur: &Capture) -> Vec<(String, String, String)> {
    let mut diff = Vec::new();
    for param in &cur.params {
        match prev.param(&param.variable) {
            Some(old) if old == param.value => {}
            Some(old) => diff.push((param.variable.clone(), old.to_owned(), param.value.clone())),
            None => diff.push((param.variable.clone(), "—".into(), param.value.clone())),
        }
    }
    for param in &prev.params {
        if cur.param(&param.variable).is_none() {
            diff.push((param.variable.clone(), param.value.clone(), "—".into()));
        }
    }
    diff
}

/// Short text for a diff, e.g. "kp 25→30, ki 0→0.1".
pub fn diff_text(diff: &[(String, String, String)]) -> String {
    if diff.is_empty() {
        return "无变化".into();
    }
    diff.iter()
        .map(|(name, old, new)| format!("{} {old}→{new}", short_name(name)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Last path segment of a variable, e.g. "g_pid.kp" → "kp".
pub fn short_name(path: &str) -> &str {
    path.rsplit('.').next().unwrap_or(path)
}

#[derive(Serialize, Deserialize)]
struct CaptureFile {
    format: String,         // 固定为 FILE_FORMAT
    version: u32,           // 文件版本
    captures: Vec<Capture>, // 捕获列表
}

pub fn to_file_json(captures: &[Capture]) -> Result<String, String> {
    serde_json::to_string_pretty(&CaptureFile {
        format: FILE_FORMAT.into(),
        version: FILE_VERSION,
        captures: captures.to_vec(),
    })
    .map_err(|e| e.to_string())
}

pub fn from_file_json(text: &str) -> Result<Vec<Capture>, String> {
    let file: CaptureFile =
        serde_json::from_str(text).map_err(|e| format!("不是有效的捕获文件：{e}"))?;
    if file.format != FILE_FORMAT {
        return Err(format!("文件格式不符：{}", file.format));
    }
    if file.version > FILE_VERSION {
        return Err(format!(
            "文件版本 {} 高于本程序支持的 {FILE_VERSION}",
            file.version
        ));
    }
    Ok(file.captures)
}

/// Long-format CSV: capture,note,curve,variable,t_ms,value.
pub fn write_csv(out: &mut impl std::io::Write, captures: &[Capture]) -> std::io::Result<usize> {
    writeln!(out, "capture,note,curve,variable,t_ms,value")?;
    let mut rows = 0;
    for capture in captures {
        for curve in &capture.curves {
            for [t, v] in &curve.points {
                writeln!(
                    out,
                    "{},{},{},{},{},{}",
                    capture.id,
                    csv_field(&capture.note),
                    csv_field(&curve.curve),
                    csv_field(&curve.variable),
                    t * 1000.0,
                    v
                )?;
                rows += 1;
            }
        }
    }
    Ok(rows)
}

fn csv_field(text: &str) -> String {
    if text.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_owned()
    }
}

fn trim_number(value: f64) -> String {
    let s = format!("{value:.6}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() || s == "-" {
        "0".into()
    } else {
        s.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_plot::PlotPoint;

    fn series(values: &[(f64, f64)]) -> VecDeque<PlotPoint> {
        values.iter().map(|&(t, y)| PlotPoint::new(t, y)).collect()
    }

    fn capture(id: u64, params: &[(&str, &str)]) -> Capture {
        Capture {
            id,
            unix_ms: 0,
            session_time_s: 0.0,
            condition: String::new(),
            pre_s: 0.1,
            post_s: 0.5,
            truncated: false,
            note: String::new(),
            curves: vec![CaptureCurve {
                curve: "pos".into(),
                variable: "g.pos".into(),
                comment: String::new(),
                color: [1, 2, 3, 255],
                points: vec![[0.0, 1.0], [0.01, 2.0]],
            }],
            params: params
                .iter()
                .map(|(v, x)| ParamValue {
                    variable: (*v).into(),
                    value: (*x).into(),
                })
                .collect(),
        }
    }

    #[test]
    fn edges_fire_only_on_the_crossing_step() {
        assert!(TriggerEdge::Rising.fires(0.9, 1.0, 1.0));
        assert!(!TriggerEdge::Rising.fires(1.0, 1.2, 1.0));
        assert!(!TriggerEdge::Rising.fires(1.2, 0.5, 1.0));
        assert!(TriggerEdge::Falling.fires(1.2, 1.0, 1.0));
        assert!(!TriggerEdge::Falling.fires(1.0, 0.5, 1.0));
        assert!(TriggerEdge::Either.fires(0.0, 2.0, 1.0));
        assert!(TriggerEdge::Either.fires(2.0, 0.0, 1.0));
        assert!(TriggerEdge::Equals.fires(1.0, 2.0, 2.0));
        assert!(!TriggerEdge::Equals.fires(2.0, 2.0, 2.0));
        assert!(TriggerEdge::Change.fires(3.0, 4.0, 0.0));
        assert!(!TriggerEdge::Change.fires(3.0, 3.0, 0.0));
        assert!(!TriggerEdge::Change.fires(f64::NAN, 3.0, 0.0));
    }

    #[test]
    fn find_trigger_starts_after_the_given_index() {
        let data = series(&[(0.0, 0.0), (0.1, 2.0), (0.2, 0.0), (0.3, 2.0)]);
        assert_eq!(find_trigger(&data, 0, TriggerEdge::Rising, 1.0), Some(0.1));
        assert_eq!(find_trigger(&data, 2, TriggerEdge::Rising, 1.0), Some(0.3));
        assert_eq!(find_trigger(&data, 4, TriggerEdge::Rising, 1.0), None);
    }

    #[test]
    fn slice_is_rebased_to_the_trigger() {
        let data = series(&[(0.8, 0.0), (0.9, 1.0), (1.0, 2.0), (1.1, 3.0), (1.6, 4.0)]);
        let window = TriggerWindow {
            pre_s: 0.1,
            post_s: 0.1,
        };
        let points = slice_relative(&data, 1.0, window);
        let times: Vec<f64> = points.iter().map(|p| (p[0] * 1e6).round() / 1e6).collect();
        assert_eq!(times, vec![-0.1, 0.0, 0.1]);
        assert_eq!(points[1][1], 2.0);
    }

    #[test]
    fn param_diff_reports_changed_added_and_removed() {
        let prev = capture(1, &[("pid.kp", "25"), ("pid.ki", "0"), ("old", "1")]);
        let cur = capture(2, &[("pid.kp", "30"), ("pid.ki", "0"), ("new", "5")]);
        let diff = param_diff(&prev, &cur);
        assert_eq!(
            diff,
            vec![
                ("pid.kp".into(), "25".into(), "30".into()),
                ("new".into(), "—".into(), "5".into()),
                ("old".into(), "1".into(), "—".into()),
            ]
        );
        assert_eq!(diff_text(&diff[..1]), "kp 25→30");
        assert_eq!(diff_text(&[]), "无变化");
    }

    #[test]
    fn file_round_trip_and_version_checks() {
        let captures = vec![capture(1, &[("kp", "25")]), capture(2, &[("kp", "30")])];
        let text = to_file_json(&captures).unwrap();
        assert_eq!(from_file_json(&text).unwrap(), captures);
        let newer = text.replace("\"version\": 1", "\"version\": 99");
        assert!(from_file_json(&newer).unwrap_err().contains("版本"));
        assert!(from_file_json("{}").is_err());
    }

    #[test]
    fn csv_has_one_row_per_sample_and_escapes_notes() {
        let mut c = capture(7, &[]);
        c.note = "kp=25, 第一发".into();
        let mut out = Vec::new();
        let rows = write_csv(&mut out, &[c]).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert_eq!(rows, 2);
        assert!(text.contains("7,\"kp=25, 第一发\",pos,g.pos,0,1"));
        assert!(text.contains(",10,2"));
    }

    #[test]
    fn condition_text_omits_threshold_for_change() {
        assert_eq!(
            TriggerEdge::Equals.describe("state", 2.0),
            "state 变为等于 2"
        );
        assert_eq!(TriggerEdge::Change.describe("state", 2.0), "state 值变化");
        assert_eq!(
            TriggerEdge::Rising.describe("pos", -1.5),
            "pos 上升越过 -1.5"
        );
    }
}
