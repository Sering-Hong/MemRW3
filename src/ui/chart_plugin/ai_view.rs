//! Read-only views of Chart data for the local AI interface: paged raw history,
//! curve inventory with recent sample rate, and triggered captures.
//!
//! Nothing here changes Chart state; trigger configuration lives in
//! `CaptureState::ai_configure`.

use super::capture::Capture;
use super::capture_ui::CaptureState;
use super::legend::ChartLegend;
use crate::ui::plugin::HistoryQuery;
use serde_json::{Value, json};

/// Most recent window of one curve ending before `query.before_s` (or at the
/// newest sample). Times are acquisition-relative seconds, values are raw.
pub fn history(legend: &ChartLegend, query: &HistoryQuery) -> Value {
    let data = &legend.data_history;
    let end = match query.before_s {
        Some(before) => data.partition_point(|p| p.x < before),
        None => data.len(),
    };
    let end_time = end.checked_sub(1).map(|i| data[i].x);
    let mut start = end_time.map_or(end, |t| data.partition_point(|p| p.x < t - query.seconds));
    let truncated = end - start > query.limit;
    if truncated {
        start = end - query.limit;
    }
    let window = data.range(start..end);
    let mut out = json!({
        "curve_name": legend.curve_name,
        "variable_id": legend.variable_id,
        "retained_points": data.len(),
        "first_retained_time_s": data.front().map(|p| p.x),
        "end_time_s": end_time,
        "requested_seconds": query.seconds,
        "before_s": query.before_s,
        "truncated": truncated,
        "has_older": start > 0,
        // Pass as before_s to read the preceding page.
        "next_before_s": if start > 0 && start < data.len() { Some(data[start].x) } else { None },
        "returned": end - start,
        "display_compressed": false,
        "retention_limited": legend.buffer_size > 0,
    });
    if query.columns {
        out["format"] = json!("columns");
        out["t"] = window.clone().map(|p| json!(p.x)).collect();
        out["v"] = window.map(|p| json!(p.y)).collect();
    } else {
        out["points"] = window
            .map(|p| json!({"time_s": p.x, "value": p.y}))
            .collect();
    }
    out
}

/// Samples per second over the newest second of a curve, None below 2 samples.
pub fn recent_rate_hz(legend: &ChartLegend) -> Option<f64> {
    let data = &legend.data_history;
    let last = data.back()?.x;
    let start = data.partition_point(|p| p.x < last - 1.0);
    let span = last - data.get(start)?.x;
    let count = data.len() - start;
    (count >= 2 && span > 0.0).then(|| (count - 1) as f64 / span)
}

pub fn curves(legends: &[ChartLegend]) -> Value {
    let rows: Vec<_> = legends
        .iter()
        .map(|l| {
            json!({
                "variable_id": l.variable_id,
                "curve_name": l.curve_name,
                "variable": l.variable_path,
                "comment": l.comment,
                "retained_points": l.data_history.len(),
                "first_time_s": l.data_history.front().map(|p| p.x),
                "last_time_s": l.data_history.back().map(|p| p.x),
                "recent_rate_hz": recent_rate_hz(l),
                "retention_limited": l.buffer_size > 0,
                "buffer_size": l.buffer_size,
            })
        })
        .collect();
    json!({"curves": rows, "rate_note": "recent_rate_hz counts host samples in the newest 1 s of each curve"})
}

fn capture_summary(c: &Capture) -> Value {
    json!({
        "id": c.id, "unix_ms": c.unix_ms, "session_time_s": c.session_time_s,
        "condition": c.condition, "pre_s": c.pre_s, "post_s": c.post_s,
        "truncated": c.truncated, "note": c.note,
        "curves": c.curves.iter().map(|k| json!({"curve": k.curve, "points": k.points.len()})).collect::<Vec<_>>(),
        "param_count": c.params.len(),
    })
}

pub fn captures(state: &CaptureState, legends: &[ChartLegend]) -> Value {
    let source = state
        .source
        .and_then(|id| legends.iter().find(|l| l.variable_id == id));
    json!({
        "trigger": {
            "source_variable_id": state.source,
            "source_curve": source.map(|l| l.curve_name.clone()),
            "edge": state.edge,
            "edge_label": state.edge.label(),
            "threshold": state.threshold,
            "pre_ms": state.pre_ms,
            "post_ms": state.post_ms,
            "continuous": state.continuous,
            "armed": state.armed,
            "status": state.status_text(),
        },
        "max_kept": super::capture::MAX_CAPTURES,
        "captures": state.captures.iter().map(capture_summary).collect::<Vec<_>>(),
        "time_note": "capture point times are seconds relative to the trigger sample (t=0)",
    })
}

/// Full capture; `curves` filters by curve name or variable path.
pub fn capture(state: &CaptureState, id: u64, curves: Option<&[String]>) -> Result<Value, String> {
    let c = state
        .captures
        .iter()
        .find(|c| c.id == id)
        .ok_or_else(|| format!("capture {id} not found; call list_captures"))?;
    let wanted = |name: &str, path: &str| {
        curves.is_none_or(|list| list.iter().any(|w| w == name || w == path))
    };
    let mut out = capture_summary(c);
    out["curves"] = c
        .curves
        .iter()
        .filter(|k| wanted(&k.curve, &k.variable))
        .map(|k| {
            json!({
                "curve": k.curve, "variable": k.variable, "comment": k.comment,
                "t": k.points.iter().map(|p| p[0]).collect::<Vec<_>>(),
                "v": k.points.iter().map(|p| p[1]).collect::<Vec<_>>(),
            })
        })
        .collect();
    out["params"] = c
        .params
        .iter()
        .map(|p| json!({"variable": p.variable, "value": p.value}))
        .collect();
    out["time_note"] = json!("t is seconds relative to the trigger sample (t=0)");
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legend(n: usize) -> ChartLegend {
        let mut l = ChartLegend::new(3, "speed".into());
        for i in 0..n {
            l.push_prepared(i as f64 / 100.0, i as f64);
        }
        l
    }

    fn query(seconds: f64, limit: usize, before_s: Option<f64>) -> HistoryQuery {
        HistoryQuery {
            seconds,
            limit,
            before_s,
            columns: true,
        }
    }

    #[test]
    fn pages_walk_backwards_without_gaps_or_overlap() {
        let l = legend(1000);
        let mut before = None;
        let mut seen = Vec::new();
        loop {
            let page = history(&l, &query(100.0, 300, before));
            let t: Vec<f64> = page["t"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_f64().unwrap())
                .collect();
            assert!(t.len() <= 300);
            seen.splice(0..0, t);
            match page["next_before_s"].as_f64() {
                Some(next) => before = Some(next),
                None => break,
            }
        }
        assert_eq!(seen.len(), 1000);
        assert!(seen.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn window_respects_seconds_and_columns_format() {
        let l = legend(1000);
        let page = history(&l, &query(1.0, 10000, Some(5.0)));
        let t = page["t"].as_array().unwrap();
        let (first, last) = (
            t.first().unwrap().as_f64().unwrap(),
            t.last().unwrap().as_f64().unwrap(),
        );
        assert!(last < 5.0 && last > 4.98, "{last}");
        assert!(first >= last - 1.0 - 1e-9 && first < last - 0.98, "{first}");
        assert_eq!(page["v"].as_array().unwrap().len(), t.len());
        assert_eq!(page["truncated"], false);
        assert_eq!(page["has_older"], true);
        let points = history(
            &l,
            &HistoryQuery {
                columns: false,
                ..query(0.05, 3, None)
            },
        );
        assert_eq!(points["points"].as_array().unwrap().len(), 3);
        assert_eq!(points["points"][2]["value"], 999.0);
    }

    #[test]
    fn empty_and_before_start_are_safe() {
        let empty = ChartLegend::new(1, "x".into());
        let page = history(&empty, &query(10.0, 10, None));
        assert_eq!(page["returned"], 0);
        assert!(page["next_before_s"].is_null());
        let l = legend(10);
        let page = history(&l, &query(10.0, 10, Some(-1.0)));
        assert_eq!(page["returned"], 0);
        assert_eq!(page["has_older"], false);
    }

    #[test]
    fn rate_uses_newest_second() {
        let l = legend(1000);
        let rate = recent_rate_hz(&l).unwrap();
        assert!((rate - 100.0).abs() < 1e-3, "{rate}");
        assert!(recent_rate_hz(&legend(1)).is_none());
    }
}
