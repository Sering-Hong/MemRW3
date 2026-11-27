//! Acquisition health: toolbar summary, detail window and tuning hints.

use crate::model::AcqStatsSnapshot;
use crate::ui::theme;
use eframe::egui::{self, Color32, RichText, Ui};

/// Jitter ratio above which the period is flagged as unstable.
const JITTER_WARN: f64 = 0.3;
/// Table read share above which a lower table rate is suggested.
const TABLE_LOAD_WARN: f64 = 0.15;
/// Stream transfers above which grouping variables is suggested.
const STREAM_TRANSFERS_WARN: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthLevel {
    Idle,
    Good,
    Warn,
    Error,
}

/// Overall level used to colour the toolbar summary.
pub fn health_level(snapshot: &AcqStatsSnapshot, running: bool) -> HealthLevel {
    if !running || !snapshot.valid {
        return HealthLevel::Idle;
    }
    if snapshot.last_error.is_some() && snapshot.cycles == 0 {
        return HealthLevel::Error;
    }
    if snapshot.jitter_ratio() > JITTER_WARN || snapshot.latest_load() > TABLE_LOAD_WARN {
        return HealthLevel::Warn;
    }
    HealthLevel::Good
}

/// Toolbar text, e.g. "172 Hz · 5.8 ms".
pub fn summary_text(hz: f64, snapshot: &AcqStatsSnapshot, running: bool) -> String {
    if running && snapshot.valid && snapshot.period_mean_ms > 0.0 {
        format!("{hz:.0} Hz · {:.1} ms", snapshot.period_mean_ms)
    } else {
        format!("{hz:.0} Hz")
    }
}

/// Actionable hints derived from one snapshot; empty when nothing stands out.
pub fn health_hints(snapshot: &AcqStatsSnapshot) -> Vec<String> {
    let mut hints = Vec::new();
    if !snapshot.valid {
        return hints;
    }
    let load = snapshot.latest_load();
    if load > TABLE_LOAD_WARN {
        let gain_hz = if snapshot.period_mean_ms > 0.0 && load < 0.9 {
            snapshot.hz / (1.0 - load)
        } else {
            0.0
        };
        let mut hint = format!(
            "表格读取占用 {:.0}% 时间（{:.1} ms/次 × {:.0} 次/s）。降低表格刷新率或关闭不看的行",
            load * 100.0,
            snapshot.latest_read_ms,
            snapshot.latest_hz
        );
        if gain_hz > 0.0 {
            hint.push_str(&format!("，曲线最多可到约 {gain_hz:.0} Hz（估算）"));
        }
        hints.push(hint);
    }
    let stream = snapshot.stream_plan;
    if stream.peripheral > 0 {
        hints.push(format!(
            "曲线中有 {} 个外设寄存器逐字读取，每个多一次探针往返",
            stream.peripheral
        ));
    }
    if stream.transfers > STREAM_TRANSFERS_WARN {
        let per_transfer = snapshot.stream_read_ms / stream.transfers as f64;
        hints.push(format!(
            "曲线变量分散在 {} 段内存（约 {per_transfer:.2} ms/段）。把常看的变量放进同一个结构体可减少往返",
            stream.transfers
        ));
    }
    if snapshot.jitter_ratio() > JITTER_WARN {
        hints.push(format!(
            "周期抖动较大（P95 {:.1} ms，最大 {:.1} ms）。时间轴为主机时间，细节以固件统计为准",
            snapshot.period_p95_ms, snapshot.period_max_ms
        ));
    }
    hints
}

/// Variables sent to the AI for diagnosis, at most.
const AI_MAX_VARIABLES: usize = 200;

/// Data package for an AI acquisition diagnosis.
pub fn diagnosis_payload(
    snapshot: &AcqStatsSnapshot,
    pool: &crate::model::VariablePool,
    probe_speed_khz: u32,
) -> serde_json::Value {
    use serde_json::json;
    let plan = |p: crate::model::PlanCost| json!({"transfers": p.transfers, "words": p.words, "peripheral": p.peripheral});
    let mut variables: Vec<_> = pool
        .iter()
        .filter(|var| var.active_readers > 0)
        .map(|var| {
            json!({
                "variable": var.name,
                "address": format!("0x{:08X}", var.address),
                "size_bytes": var.size,
                "curve": var.stream_readers > 0,
                "table": var.latest_readers > 0,
            })
        })
        .collect();
    variables.sort_by(|x, y| x["address"].as_str().cmp(&y["address"].as_str()));
    variables.truncate(AI_MAX_VARIABLES);
    json!({
        "stats": {
            "curve_hz": snapshot.hz,
            "period_ms": {"mean": snapshot.period_mean_ms, "p95": snapshot.period_p95_ms, "max": snapshot.period_max_ms},
            "curve_read_ms_per_cycle": snapshot.stream_read_ms,
            "table_read_ms_per_poll": snapshot.latest_read_ms,
            "table_poll_hz": snapshot.latest_hz,
            "table_target_hz": snapshot.latest_target_hz,
            "table_load_fraction": snapshot.latest_load(),
            "curve_plan": plan(snapshot.stream_plan),
            "table_plan": plan(snapshot.latest_plan),
            "read_errors": snapshot.errors,
            "last_error": snapshot.last_error,
        },
        "probe_speed_khz": probe_speed_khz,
        "local_hints": health_hints(snapshot),
        "variables": variables,
        "model_note": "采集规则：曲线变量每周期读，仅表格变量按表格最高刷新率轮询。            RAM(0x10000000~0x3FFFFFFF)中间隔≤64字节的地址合并为一段（每段最多256字），每段一次探针往返；            外设地址逐字读取。耗时约=段数×单次往返+字数×每字传输时间。",
    })
}

pub fn level_color(level: HealthLevel, colors: theme::Palette) -> Color32 {
    match level {
        HealthLevel::Idle => colors.text_muted,
        HealthLevel::Good => colors.accent_hover,
        HealthLevel::Warn => colors.warning,
        HealthLevel::Error => colors.danger,
    }
}

/// Detail grid shown in the tooltip and in the pinned window.
pub fn health_details(ui: &mut Ui, snapshot: &AcqStatsSnapshot, running: bool) {
    let colors = theme::palette(ui);
    if !running || !snapshot.valid {
        ui.label(RichText::new("未在采集；开始采集后约 0.5 s 出现统计").color(colors.text_muted));
        if let Some(error) = &snapshot.last_error {
            ui.label(RichText::new(format!("最近错误：{error}")).color(colors.danger));
        }
        return;
    }
    egui::Grid::new("acq_health_grid")
        .num_columns(2)
        .spacing([16.0, 4.0])
        .show(ui, |ui| {
            row(ui, "曲线采样率", format!("{:.1} Hz", snapshot.hz));
            row(
                ui,
                "周期 均值/P95/最大",
                format!(
                    "{:.2} / {:.2} / {:.2} ms",
                    snapshot.period_mean_ms, snapshot.period_p95_ms, snapshot.period_max_ms
                ),
            );
            let stream = snapshot.stream_plan;
            row(
                ui,
                "曲线读取",
                format!(
                    "{:.2} ms/周期 · {} 段 {} 字（外设 {}）",
                    snapshot.stream_read_ms, stream.transfers, stream.words, stream.peripheral
                ),
            );
            let latest = snapshot.latest_plan;
            row(
                ui,
                "表格读取",
                format!(
                    "{:.2} ms/次 · {} 段 {} 字（外设 {}）",
                    snapshot.latest_read_ms, latest.transfers, latest.words, latest.peripheral
                ),
            );
            row(
                ui,
                "表格轮询",
                format!(
                    "{:.1} Hz（按表格最高刷新率 {} Hz）· 占用 {:.0}%",
                    snapshot.latest_hz,
                    snapshot.latest_target_hz,
                    snapshot.latest_load() * 100.0
                ),
            );
            row(ui, "读失败累计", snapshot.errors.to_string());
        });
    if let Some(error) = &snapshot.last_error {
        ui.label(RichText::new(format!("最近错误：{error}")).color(colors.danger));
    }
    let hints = health_hints(snapshot);
    if !hints.is_empty() {
        ui.add_space(4.0);
        ui.label(RichText::new("建议").strong());
        for hint in hints {
            ui.label(RichText::new(format!("• {hint}")).color(colors.warning));
        }
    }
    ui.add_space(4.0);
    ui.label(
        RichText::new("曲线变量每周期读取；只在表格中的变量按表格刷新率轮询。")
            .size(11.0)
            .color(colors.text_muted),
    );
}

fn row(ui: &mut Ui, name: &str, value: String) {
    ui.label(name);
    ui.label(RichText::new(value).monospace());
    ui.end_row();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::PlanCost;

    fn healthy() -> AcqStatsSnapshot {
        AcqStatsSnapshot {
            valid: true,
            cycles: 100,
            hz: 170.0,
            period_mean_ms: 5.8,
            period_p95_ms: 6.2,
            period_max_ms: 7.0,
            stream_read_ms: 5.0,
            latest_read_ms: 1.0,
            latest_hz: 10.0,
            latest_target_hz: 10,
            stream_plan: PlanCost {
                transfers: 2,
                words: 40,
                peripheral: 0,
            },
            ..Default::default()
        }
    }

    #[test]
    fn healthy_snapshot_has_no_hints() {
        let snap = healthy();
        assert!(health_hints(&snap).is_empty());
        assert_eq!(health_level(&snap, true), HealthLevel::Good);
        assert_eq!(summary_text(170.0, &snap, true), "170 Hz · 5.8 ms");
    }

    #[test]
    fn heavy_table_and_scattered_curves_produce_hints() {
        let mut snap = healthy();
        snap.latest_read_ms = 4.0;
        snap.latest_hz = 60.0;
        snap.stream_plan = PlanCost {
            transfers: 8,
            words: 20,
            peripheral: 1,
        };
        let hints = health_hints(&snap);
        assert_eq!(hints.len(), 3);
        assert!(hints[0].contains("24%"));
        assert_eq!(health_level(&snap, true), HealthLevel::Warn);
    }

    #[test]
    fn jitter_is_reported() {
        let mut snap = healthy();
        snap.period_p95_ms = 9.0;
        assert_eq!(health_hints(&snap).len(), 1);
    }

    #[test]
    fn idle_when_not_running() {
        let snap = healthy();
        assert_eq!(health_level(&snap, false), HealthLevel::Idle);
        assert_eq!(summary_text(0.0, &snap, false), "0 Hz");
    }
}
