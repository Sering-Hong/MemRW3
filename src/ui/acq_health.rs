//! Acquisition health: toolbar summary, detail window and tuning hints.

use crate::model::{AcqStatsSnapshot, HssStats, RecState, RecStats};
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
    if let Some(hss) = &snapshot.hss {
        // Host loop jitter does not matter: HSS samples are probe-timed.
        let bad = !hss.active || hss.lost_total > 0 || hss.backwards > 0;
        return if bad || snapshot.latest_load() > TABLE_LOAD_WARN {
            HealthLevel::Warn
        } else {
            HealthLevel::Good
        };
    }
    if snapshot.jitter_ratio() > JITTER_WARN || snapshot.latest_load() > TABLE_LOAD_WARN {
        return HealthLevel::Warn;
    }
    if let Some(rec) = &snapshot.rec {
        if matches!(rec.state, RecState::Invalid(_)) || rec.lost_total > 0 {
            return HealthLevel::Warn;
        }
    }
    HealthLevel::Good
}

/// Recorder actively feeding curves.
fn rec_feeding(snapshot: &AcqStatsSnapshot) -> Option<&RecStats> {
    snapshot
        .rec
        .as_ref()
        .filter(|rec| rec.state == RecState::Active && !rec.matched.is_empty())
}

/// Toolbar text, e.g. "172 Hz · 5.8 ms".
pub fn summary_text(hz: f64, snapshot: &AcqStatsSnapshot, running: bool) -> String {
    if let Some(hss) = snapshot.hss.as_ref().filter(|_| running && snapshot.valid) {
        return if hss.active {
            format!(
                "J-Link {:.0} Hz · 表格 {:.0} Hz",
                hss.records_hz, snapshot.latest_hz
            )
        } else {
            format!("{hz:.0} Hz · HSS 未启动")
        };
    }
    if let Some(rec) = rec_feeding(snapshot).filter(|_| running && snapshot.valid) {
        return format!("固件 {:.0} Hz · 轮询 {hz:.0} Hz", rec.frames_hz);
    }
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
    if let Some(hss) = &snapshot.hss {
        hints.extend(hss_hints(hss));
        return hints;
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
    if let Some(rec) = &snapshot.rec {
        hints.extend(rec_hints(rec));
    }
    if snapshot.jitter_ratio() > JITTER_WARN {
        hints.push(format!(
            "周期抖动较大（P95 {:.1} ms，最大 {:.1} ms）。时间轴为主机时间，细节以固件统计为准",
            snapshot.period_p95_ms, snapshot.period_max_ms
        ));
    }
    hints
}

fn hss_hints(hss: &HssStats) -> Vec<String> {
    let mut hints = Vec::new();
    if let Some(error) = &hss.error {
        hints.push(error.clone());
    }
    if !hss.active {
        return hints;
    }
    if hss.measured_period_us > f64::from(hss.period_us) * 1.2 {
        hints.push(format!(
            "探针实际采样间隔 {:.0} µs，慢于设置的 {} µs：已到这台 J-Link 的上限，可减少曲线或降低采样率",
            hss.measured_period_us, hss.period_us
        ));
    }
    if hss.lost_total > 0 {
        hints.push(format!(
            "HSS 时间戳出现 {} 次缺口，估算丢点 {}。降低采样率、减少曲线或表格刷新",
            hss.gaps_total, hss.lost_total
        ));
    }
    if hss.backwards > 0 {
        hints.push(format!(
            "HSS 时间戳倒退 {} 次：记录格式可能与解码不符，曲线不可信，请反馈",
            hss.backwards
        ));
    }
    hints
}

fn rec_hints(rec: &RecStats) -> Vec<String> {
    let mut hints = Vec::new();
    match &rec.state {
        RecState::Absent => {}
        RecState::Invalid(reason) => hints.push(format!(
            "ELF 中有固件记录，但目标上不可用：{reason}。曲线按主机轮询采集"
        )),
        RecState::Active => {
            if rec.unmatched > 0 {
                hints.push(format!(
                    "固件记录有 {} 个通道没有对应曲线；把这些变量加入图表才会以 1 kHz 显示（按地址和宽度匹配）",
                    rec.unmatched
                ));
            }
            if rec.lost_total > 0 {
                hints.push(format!(
                    "固件记录累计丢帧 {}（积压峰值 {}/{} 帧）。减少表格刷新或曲线、加大固件缓冲",
                    rec.lost_total, rec.backlog_peak, rec.capacity
                ));
            }
            if rec.tick_gaps > 0 {
                hints.push(format!(
                    "固件 tick 间隔异常 {} 次：控制任务有超过 2 个周期没调用记录（不是丢帧）",
                    rec.tick_gaps
                ));
            }
        }
    }
    if rec.restarts > 0 {
        hints.push(format!(
            "检测到固件重启 {} 次，已重新读取头部",
            rec.restarts
        ));
    }
    hints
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
            if let Some(hss) = &snapshot.hss {
                let state = if hss.active {
                    format!(
                        "{:.0} Hz（设置 {} µs，实测间隔 {:.0} µs）· {} 条曲线",
                        hss.records_hz, hss.period_us, hss.measured_period_us, hss.curves
                    )
                } else {
                    "未启动，曲线按轮询采集".to_owned()
                };
                row(ui, "J-Link HSS", state);
                if hss.active {
                    row(
                        ui,
                        "HSS 规划",
                        format!(
                            "{} 块 · {} 字节/条（合并间隔 {} 字节）· {:.2} ms/次读取",
                            hss.blocks, hss.record_bytes, hss.merge_gap, hss.read_ms
                        ),
                    );
                    row(
                        ui,
                        "HSS 丢点",
                        format!("缺口 {} 次 · 估算丢点 {}", hss.gaps_total, hss.lost_total),
                    );
                }
            }
            if let Some(rec) = &snapshot.rec {
                let state = match &rec.state {
                    RecState::Absent => "无".to_owned(),
                    RecState::Invalid(_) => "不可用".to_owned(),
                    RecState::Active => format!(
                        "{:.0} Hz（标称 {} µs）· 接管 {} 条曲线 · 通道 {}",
                        rec.frames_hz,
                        rec.period_us,
                        rec.matched.len(),
                        rec.channels
                    ),
                };
                row(ui, "固件记录", state);
                if rec.state == RecState::Active {
                    row(
                        ui,
                        "固件记录读取",
                        format!(
                            "{:.2} ms/周期 · 积压峰值 {}/{} 帧 · 丢帧 {}",
                            rec.read_ms, rec.backlog_peak, rec.capacity, rec.lost_total
                        ),
                    );
                }
            }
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
        RichText::new(
            "曲线变量每周期读取；只在表格中的变量按表格刷新率轮询。固件记录接管的曲线用固件 tick 作时间轴。",
        )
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
    fn recorder_changes_summary_and_hints() {
        let mut snap = healthy();
        snap.rec = Some(RecStats {
            state: RecState::Active,
            channels: 4,
            matched: vec![0x2000_0000, 0x2000_0004],
            unmatched: 2,
            period_us: 1000,
            frames_hz: 999.6,
            capacity: 256,
            ..Default::default()
        });
        assert_eq!(
            summary_text(170.0, &snap, true),
            "固件 1000 Hz · 轮询 170 Hz"
        );
        assert_eq!(health_level(&snap, true), HealthLevel::Good);
        assert_eq!(health_hints(&snap).len(), 1);
        snap.rec.as_mut().unwrap().lost_total = 3;
        assert_eq!(health_level(&snap, true), HealthLevel::Warn);
        snap.rec = Some(RecStats {
            state: RecState::Invalid("未初始化".into()),
            ..Default::default()
        });
        assert_eq!(summary_text(170.0, &snap, true), "170 Hz · 5.8 ms");
        assert!(health_hints(&snap)[0].contains("未初始化"));
    }

    #[test]
    fn hss_changes_summary_level_and_hints() {
        let mut snap = healthy();
        snap.period_p95_ms = 9.0; // host jitter is ignored in HSS mode
        snap.hss = Some(HssStats {
            active: true,
            period_us: 1000,
            measured_period_us: 1000.0,
            records_hz: 999.8,
            curves: 13,
            ..Default::default()
        });
        assert_eq!(
            summary_text(400.0, &snap, true),
            "J-Link 1000 Hz · 表格 10 Hz"
        );
        assert_eq!(health_level(&snap, true), HealthLevel::Good);
        assert!(health_hints(&snap).is_empty());
        let hss = snap.hss.as_mut().unwrap();
        hss.measured_period_us = 2000.0;
        hss.lost_total = 5;
        hss.gaps_total = 1;
        assert_eq!(health_hints(&snap).len(), 2);
        assert_eq!(health_level(&snap, true), HealthLevel::Warn);
        snap.hss = Some(HssStats {
            error: Some("HSS 未启动：该目标/探针不支持 HSS".into()),
            ..Default::default()
        });
        assert_eq!(summary_text(300.0, &snap, true), "300 Hz · HSS 未启动");
        assert!(health_hints(&snap)[0].contains("不支持"));
    }

    #[test]
    fn idle_when_not_running() {
        let snap = healthy();
        assert_eq!(health_level(&snap, false), HealthLevel::Idle);
        assert_eq!(summary_text(0.0, &snap, false), "0 Hz");
    }
}
