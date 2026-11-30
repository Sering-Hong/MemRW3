//! Acquisition health statistics shared between the probe worker and the UI.
//!
//! The worker records every streaming cycle into an [`AcqStatsAccumulator`]
//! and periodically publishes a [`AcqStatsSnapshot`] through [`AcqMonitor`].
//! The UI only ever reads snapshots, so the hot path never waits on the UI.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// Latest-only (table) poll rate used before the UI reports one, Hz.
pub const DEFAULT_LATEST_POLL_HZ: u32 = 30;
/// Upper bound for the latest-only poll rate, Hz.
pub const MAX_LATEST_POLL_HZ: u32 = 60;
/// Snapshot publish interval.
const PUBLISH_INTERVAL: Duration = Duration::from_millis(500);
/// Cycle gaps longer than this are pauses, not sampling periods.
const MAX_PERIOD_MS: f64 = 1000.0;

/// Read plan cost of one class of slots (curves or table).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlanCost {
    pub transfers: usize,  // 探针往返次数(块数)
    pub words: usize,      // 传输的 32 位字数
    pub peripheral: usize, // 外设区逐字读取数
}

/// Firmware recorder statistics published to the acquisition-health UI.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecStats {
    pub state: RecState,
    pub channels: usize,   // 固件登记通道数
    pub matched: Vec<u64>, // 已接管的曲线变量地址
    pub unmatched: usize,  // 未匹配到曲线的通道数
    pub period_us: u32,    // 固件标称周期 µs
    pub frames_hz: f64,    // 实际收到帧率 Hz
    pub lost_total: u64,   // 累计丢帧
    pub restarts: u64,     // 检测到固件重启次数
    pub read_ms: f64,      // 平均每周期读取 ms
    pub backlog_peak: u32, // 窗口内最大积压帧
    pub capacity: u32,     // 缓冲帧数
    pub tick_gaps: u64,    // 相邻帧 tick 间隔异常次数
}

/// J-Link HSS statistics; present only in J-Link high-speed mode.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HssStats {
    pub active: bool,            // HSS 正在供给曲线
    pub error: Option<String>,   // 未启动或中断原因
    pub period_us: u32,          // 请求周期 µs
    pub measured_period_us: f64, // 观测最小间隔 µs
    pub records_hz: f64,         // 实际采样率 Hz
    pub curves: usize,           // 覆盖曲线数
    pub blocks: usize,           // 内存块数
    pub record_bytes: usize,     // 每条记录字节
    pub merge_gap: u64,          // 合并间隔 字节
    pub lost_total: u64,         // 累计估算丢点
    pub gaps_total: u64,         // 累计缺口次数
    pub backwards: u64,          // 时间戳倒退次数
    pub read_ms: f64,            // 平均每次读取 ms
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum RecState {
    /// ELF has no recorder symbol.
    #[default]
    Absent,
    /// Symbol found but the header is not usable yet.
    Invalid(String),
    Active,
}

/// One published statistics window.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AcqStatsSnapshot {
    pub valid: bool,                // 窗口内是否有周期
    pub cycles: u64,                // 窗口内曲线周期数
    pub hz: f64,                    // 曲线采样率 Hz
    pub period_mean_ms: f64,        // 周期均值 ms
    pub period_p95_ms: f64,         // 周期 P95 ms
    pub period_max_ms: f64,         // 周期最大 ms
    pub stream_read_ms: f64,        // 曲线读取 ms/周期
    pub latest_read_ms: f64,        // 表格读取 ms/次
    pub latest_hz: f64,             // 表格实际轮询 Hz
    pub latest_target_hz: u32,      // 表格目标轮询 Hz
    pub stream_plan: PlanCost,      // 曲线读取规划
    pub latest_plan: PlanCost,      // 表格读取规划
    pub errors: u64,                // 累计读失败次数
    pub last_error: Option<String>, // 最近一次读失败
    pub rec: Option<RecStats>,      // 固件记录；None=ELF 无记录符号
    pub hss: Option<HssStats>,      // J-Link 高速模式；None=标准模式
}

impl AcqStatsSnapshot {
    /// Share of wall time spent reading table slots, 0..1.
    pub fn latest_load(&self) -> f64 {
        (self.latest_read_ms * self.latest_hz / 1000.0).clamp(0.0, 1.0)
    }

    /// Period jitter as (P95 - mean) / mean; 0 when unknown.
    pub fn jitter_ratio(&self) -> f64 {
        if self.period_mean_ms > 0.0 {
            ((self.period_p95_ms - self.period_mean_ms) / self.period_mean_ms).max(0.0)
        } else {
            0.0
        }
    }
}

/// Worker-side accumulator; pure logic so it can be tested without a probe.
pub struct AcqStatsAccumulator {
    window_start: Option<Instant>,
    last_cycle_start: Option<Instant>,
    periods_ms: Vec<f64>,
    stream_ms_sum: f64,
    stream_count: u64,
    latest_ms_sum: f64,
    latest_count: u64,
    stream_plan: PlanCost,
    latest_plan: PlanCost,
    errors: u64,
    last_error: Option<String>,
}

impl Default for AcqStatsAccumulator {
    fn default() -> Self {
        Self {
            window_start: None,
            last_cycle_start: None,
            periods_ms: Vec::with_capacity(512),
            stream_ms_sum: 0.0,
            stream_count: 0,
            latest_ms_sum: 0.0,
            latest_count: 0,
            stream_plan: PlanCost::default(),
            latest_plan: PlanCost::default(),
            errors: 0,
            last_error: None,
        }
    }
}

impl AcqStatsAccumulator {
    /// Record one successful streaming cycle that started at `start`.
    pub fn record_cycle(
        &mut self,
        start: Instant,
        stream: Option<(f64, PlanCost)>,
        latest: Option<(f64, PlanCost)>,
    ) {
        if self.window_start.is_none() {
            self.window_start = Some(start);
        }
        if let Some(previous) = self.last_cycle_start {
            let period = start.saturating_duration_since(previous).as_secs_f64() * 1000.0;
            if period > 0.0 && period <= MAX_PERIOD_MS {
                self.periods_ms.push(period);
            }
        }
        self.last_cycle_start = Some(start);
        if let Some((ms, plan)) = stream {
            self.stream_ms_sum += ms;
            self.stream_count += 1;
            self.stream_plan = plan;
        }
        if let Some((ms, plan)) = latest {
            self.latest_ms_sum += ms;
            self.latest_count += 1;
            self.latest_plan = plan;
        }
    }

    pub fn record_error(&mut self, message: &str) {
        self.errors += 1;
        self.last_error = Some(message.to_owned());
        // A failed cycle breaks period continuity.
        self.last_cycle_start = None;
    }

    /// Forget timing continuity, e.g. after acquisition was paused.
    pub fn reset_timing(&mut self) {
        self.last_cycle_start = None;
    }

    /// Build a snapshot if the window is due and start a new window.
    pub fn take_if_due(&mut self, now: Instant, latest_target_hz: u32) -> Option<AcqStatsSnapshot> {
        let start = self.window_start?;
        let elapsed = now.saturating_duration_since(start);
        if elapsed < PUBLISH_INTERVAL {
            return None;
        }
        let secs = elapsed.as_secs_f64();
        let mut sorted = std::mem::take(&mut self.periods_ms);
        sorted.sort_by(f64::total_cmp);
        let (mean, p95, max) = if sorted.is_empty() {
            (0.0, 0.0, 0.0)
        } else {
            let mean = sorted.iter().sum::<f64>() / sorted.len() as f64;
            let rank = ((sorted.len() as f64 * 0.95).ceil() as usize).clamp(1, sorted.len());
            (mean, sorted[rank - 1], sorted[sorted.len() - 1])
        };
        let snapshot = AcqStatsSnapshot {
            valid: self.stream_count > 0 || self.latest_count > 0,
            cycles: self.stream_count,
            hz: if mean > 0.0 { 1000.0 / mean } else { 0.0 },
            period_mean_ms: mean,
            period_p95_ms: p95,
            period_max_ms: max,
            stream_read_ms: average(self.stream_ms_sum, self.stream_count),
            latest_read_ms: average(self.latest_ms_sum, self.latest_count),
            latest_hz: self.latest_count as f64 / secs,
            latest_target_hz,
            stream_plan: self.stream_plan,
            latest_plan: self.latest_plan,
            errors: self.errors,
            last_error: self.last_error.clone(),
            rec: None,
            hss: None,
        };
        sorted.clear();
        self.periods_ms = sorted;
        self.window_start = Some(now);
        self.stream_ms_sum = 0.0;
        self.stream_count = 0;
        self.latest_ms_sum = 0.0;
        self.latest_count = 0;
        Some(snapshot)
    }
}

fn average(sum: f64, count: u64) -> f64 {
    if count == 0 { 0.0 } else { sum / count as f64 }
}

/// Shared handle: UI sets the table poll rate, the worker publishes snapshots.
pub struct AcqMonitor {
    snapshot: Mutex<AcqStatsSnapshot>,
    latest_poll_hz: AtomicU32,
}

impl Default for AcqMonitor {
    fn default() -> Self {
        Self {
            snapshot: Mutex::new(AcqStatsSnapshot::default()),
            latest_poll_hz: AtomicU32::new(DEFAULT_LATEST_POLL_HZ),
        }
    }
}

impl AcqMonitor {
    pub fn publish(&self, snapshot: AcqStatsSnapshot) {
        if let Ok(mut guard) = self.snapshot.lock() {
            *guard = snapshot;
        }
    }

    pub fn snapshot(&self) -> AcqStatsSnapshot {
        self.snapshot
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// Mark the published statistics as stale (acquisition stopped).
    pub fn clear(&self) {
        if let Ok(mut guard) = self.snapshot.lock() {
            let errors = guard.errors;
            let last_error = guard.last_error.take();
            *guard = AcqStatsSnapshot {
                errors,
                last_error,
                ..AcqStatsSnapshot::default()
            };
        }
    }

    pub fn set_latest_poll_hz(&self, hz: u32) {
        self.latest_poll_hz
            .store(hz.clamp(1, MAX_LATEST_POLL_HZ), Ordering::Relaxed);
    }

    pub fn latest_poll_hz(&self) -> u32 {
        self.latest_poll_hz.load(Ordering::Relaxed)
    }

    pub fn latest_poll_interval(&self) -> Duration {
        Duration::from_secs_f64(1.0 / f64::from(self.latest_poll_hz().max(1)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(transfers: usize, words: usize) -> PlanCost {
        PlanCost {
            transfers,
            words,
            peripheral: 0,
        }
    }

    #[test]
    fn snapshot_reports_period_statistics() {
        let mut acc = AcqStatsAccumulator::default();
        let t0 = Instant::now();
        // 19 periods of 5 ms and one of 20 ms.
        let mut t = t0;
        for i in 0..21 {
            acc.record_cycle(t, Some((4.0, plan(2, 40))), None);
            t += Duration::from_millis(if i == 10 { 20 } else { 5 });
        }
        let snap = acc
            .take_if_due(t0 + Duration::from_millis(600), 30)
            .expect("window due");
        assert!(snap.valid);
        assert_eq!(snap.cycles, 21);
        assert!((snap.period_mean_ms - 5.75).abs() < 1e-6);
        assert!((snap.period_p95_ms - 5.0).abs() < 1e-6);
        assert!((snap.period_max_ms - 20.0).abs() < 1e-6);
        assert!((snap.stream_read_ms - 4.0).abs() < 1e-9);
        assert_eq!(snap.stream_plan, plan(2, 40));
    }

    #[test]
    fn window_is_not_published_early_and_resets_after_publish() {
        let mut acc = AcqStatsAccumulator::default();
        let t0 = Instant::now();
        acc.record_cycle(t0, Some((1.0, plan(1, 1))), Some((3.0, plan(3, 30))));
        assert!(
            acc.take_if_due(t0 + Duration::from_millis(100), 30)
                .is_none()
        );
        let snap = acc.take_if_due(t0 + Duration::from_secs(1), 30).unwrap();
        assert!((snap.latest_hz - 1.0).abs() < 1e-6);
        assert!((snap.latest_read_ms - 3.0).abs() < 1e-9);
        let next = acc.take_if_due(t0 + Duration::from_secs(2), 30).unwrap();
        assert!(!next.valid);
        assert_eq!(next.cycles, 0);
    }

    #[test]
    fn pauses_and_errors_do_not_count_as_periods() {
        let mut acc = AcqStatsAccumulator::default();
        let t0 = Instant::now();
        acc.record_cycle(t0, Some((1.0, plan(1, 1))), None);
        acc.record_cycle(t0 + Duration::from_secs(3), Some((1.0, plan(1, 1))), None);
        acc.record_error("读取失败");
        acc.record_cycle(
            t0 + Duration::from_millis(3500),
            Some((1.0, plan(1, 1))),
            None,
        );
        let snap = acc.take_if_due(t0 + Duration::from_secs(4), 30).unwrap();
        assert_eq!(snap.period_mean_ms, 0.0);
        assert_eq!(snap.errors, 1);
        assert_eq!(snap.last_error.as_deref(), Some("读取失败"));
    }

    #[test]
    fn monitor_clamps_poll_rate_and_keeps_errors_on_clear() {
        let monitor = AcqMonitor::default();
        monitor.set_latest_poll_hz(500);
        assert_eq!(monitor.latest_poll_hz(), MAX_LATEST_POLL_HZ);
        monitor.set_latest_poll_hz(0);
        assert_eq!(monitor.latest_poll_hz(), 1);
        monitor.publish(AcqStatsSnapshot {
            valid: true,
            hz: 100.0,
            errors: 2,
            ..Default::default()
        });
        monitor.clear();
        let snap = monitor.snapshot();
        assert!(!snap.valid);
        assert_eq!(snap.errors, 2);
    }

    #[test]
    fn latest_load_is_fraction_of_wall_time() {
        let snap = AcqStatsSnapshot {
            latest_read_ms: 3.0,
            latest_hz: 10.0,
            ..Default::default()
        };
        assert!((snap.latest_load() - 0.03).abs() < 1e-9);
    }
}
