use probe_rs::{Core, Session};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use super::hss::{
    HSS_DEFAULT_PERIOD_US, HSS_GAP_LADDER, HssCadence, HssClock, HssDecoder, HssPlan, HssVar,
    PROTOCOL_JLINK_HSS, hss_start_error, member_value, plan_hss,
};
use super::jlink::{JLink, jlink_serial};
use super::mem::TargetMem;
use super::rec::RecReader;
use crate::model::{
    AcqMonitor, AcqStatsAccumulator, HssStats, LatestValue, PlanCost, RegisterReadRequest,
    RingBuffer,
};

/// Shown when a debug-only function is used over the SEGGER DLL backend.
pub const HSS_DEBUG_UNAVAILABLE: &str =
    "J-Link 高速模式下不可用（断点/单步/调用栈/烧录/复位），请断开后把协议切回 SWD 或 JTAG 再连接";
/// Delay before retrying a failed HSS start.
const HSS_RETRY: std::time::Duration = std::time::Duration::from_secs(3);
/// Minimum acquisition cycle while HSS feeds the curves.
const HSS_MIN_CYCLE: std::time::Duration = std::time::Duration::from_millis(2);
const HSS_READ_BUFFER: usize = 64 * 1024;
/// Cortex-M CPUID register, read to check the J-Link link.
const CPUID_ADDRESS: u64 = 0xE000_ED00;

/// Running HSS stream and its statistics window.
struct HssRun {
    plan: HssPlan,
    decoder: HssDecoder,
    cadence: HssCadence,
    clock: HssClock,
    merge_gap: u64,
    curves: usize,
    window_records: u64,
    window_read_ms: f64,
    window_reads: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FirmwareImageKind {
    Elf,
    Hex,
    Bin,
    Uf2,
}

impl FirmwareImageKind {
    fn from_path(path: &Path) -> Result<Self, String> {
        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase)
            .ok_or_else(|| "无法识别固件格式：文件没有扩展名".to_owned())?;

        match extension.as_str() {
            "elf" | "axf" | "out" => Ok(Self::Elf),
            "hex" | "ihex" => Ok(Self::Hex),
            "bin" => Ok(Self::Bin),
            "uf2" => Ok(Self::Uf2),
            _ => Err(format!("不支持的固件格式: .{extension}")),
        }
    }
}

/// A single 32-bit aligned probe read slot.
/// Deduplicated: multiple variables may share the same address.
pub struct AcqSlot {
    pub address: u64,
    /// Read by a table/latest reader (polled at the table rate while streaming).
    pub needed_for_latest: bool,
    /// Read by a chart/stream reader (read on every streaming cycle).
    pub needed_for_stream: bool,
}

/// Maps one PooledVariable to its set of AcqSlots.
pub struct VarSlotMapping {
    /// Variable start address; used to match firmware recorder channels.
    pub address: u64,
    pub slot_indices: Vec<usize>,
    pub size: u32,
    /// Byte offset of the variable's address within the first 32-bit slot.
    pub byte_offset: usize,
    pub incoming: Arc<RingBuffer<(f64, [u8; 8])>>,
    pub latest: Arc<LatestValue>,
    pub stream_enabled: bool,
    pub latest_enabled: bool,
}

/// Probe state owned and constructed by `ProbeWorker` on its dedicated thread.
pub struct ProbeSession {
    /// Long-lived view used by the acquisition hot path.
    ///
    /// This field must be dropped before `session`; see `ensure_core` for the
    /// safety invariant behind the extended lifetime.
    cached_core: Option<Core<'static>>,
    session: Option<Box<Session>>,
    pub connected: bool,
    pub chip_name: String,
    pub protocol: String,
    pub speed_khz: u32,
    pub selected_probe_id: Option<String>,
    pub last_error: Option<String>,
    /// Deduplicated 32-bit aligned read slots.
    pub slots: Vec<AcqSlot>,
    /// Reused on every acquisition cycle; indexed by `VarSlotMapping::slot_indices`.
    pub slot_values: Vec<[u8; 4]>,
    /// Per-variable mapping: slots → lock-free ring buffer.
    pub var_mappings: Vec<VarSlotMapping>,
    pub timer: Instant,
    /// Shared with the UI: table poll rate in, statistics snapshots out.
    pub monitor: Arc<AcqMonitor>,
    stats: AcqStatsAccumulator,
    last_latest_poll: Option<Instant>,
    /// Firmware recorder reader; covers matching curve variables.
    pub rec: RecReader,
    /// `needed_for_stream` as configured, before recorder coverage.
    stream_configured: Vec<bool>,
    /// Whether the slot plan currently excludes recorder-covered curves.
    rec_coverage_on: bool,
    rec_window_start: Instant,
    /// SEGGER DLL backend; `Some` only in J-Link high-speed mode.
    jlink: Option<JLink>,
    /// Requested HSS sampling period, µs.
    pub hss_period_us: u32,
    hss: Option<HssRun>,
    hss_error: Option<String>,
    hss_retry_at: Option<Instant>,
    hss_buf: Vec<u8>,
}

impl Default for ProbeSession {
    fn default() -> Self {
        Self {
            cached_core: None,
            session: None,
            connected: false,
            chip_name: "STM32F407VG".into(),
            protocol: "SWD".into(),
            speed_khz: 10000,
            selected_probe_id: None,
            last_error: None,
            slots: Vec::new(),
            slot_values: Vec::new(),
            var_mappings: Vec::new(),
            timer: Instant::now(),
            monitor: Arc::new(AcqMonitor::default()),
            stats: AcqStatsAccumulator::default(),
            last_latest_poll: None,
            rec: RecReader::default(),
            stream_configured: Vec::new(),
            rec_coverage_on: false,
            rec_window_start: Instant::now(),
            jlink: None,
            hss_period_us: HSS_DEFAULT_PERIOD_US,
            hss: None,
            hss_error: None,
            hss_retry_at: None,
            hss_buf: Vec::new(),
        }
    }
}

impl ProbeSession {
    /// Session that publishes acquisition statistics through `monitor`.
    pub fn with_monitor(monitor: Arc<AcqMonitor>) -> Self {
        Self {
            monitor,
            ..Self::default()
        }
    }

    fn ensure_core(&mut self) -> Result<(), probe_rs::Error> {
        if self.cached_core.is_some() {
            return Ok(());
        }
        if self.jlink.is_some() {
            return Err(probe_rs::Error::Other(HSS_DEBUG_UNAVAILABLE.to_owned()));
        }

        let session = self
            .session
            .as_deref_mut()
            .ok_or_else(|| probe_rs::Error::Other("Probe 会话不可用，请重新连接".to_owned()))?;
        let core = session.core(0)?;

        // SAFETY: `session` lives in a private `Box`, so its address does not
        // change when `ProbeSession` moves. Every path that replaces, drops, or
        // exclusively borrows the Session clears `cached_core` first, and the
        // field order drops `cached_core` before `session`. All core access is
        // routed through this single cached handle, so no competing Core or
        // mutable Session borrow exists while it is present.
        self.cached_core = Some(unsafe { std::mem::transmute::<Core<'_>, Core<'static>>(core) });
        Ok(())
    }

    pub(crate) fn core_mut(&mut self) -> Result<&mut Core<'static>, probe_rs::Error> {
        self.ensure_core()?;
        Ok(self.cached_core.as_mut().expect("core was initialized"))
    }

    fn invalidate_core(&mut self) {
        self.cached_core = None;
    }

    pub fn breakpoint_capacity(&mut self) -> Result<u32, probe_rs::Error> {
        self.core_mut()?.available_breakpoint_units()
    }

    pub fn set_hw_breakpoint(&mut self, address: u64) -> Result<(), probe_rs::Error> {
        self.core_mut()?.set_hw_breakpoint(address)
    }

    pub fn clear_hw_breakpoint(&mut self, address: u64) -> Result<(), probe_rs::Error> {
        self.core_mut()?.clear_hw_breakpoint(address)
    }

    pub fn connect(&mut self) -> bool {
        self.invalidate_core();
        self.rec.invalidate();
        self.session = None;
        self.close_jlink();
        self.connected = false;
        self.last_error = None;
        if self.protocol == PROTOCOL_JLINK_HSS {
            return self.connect_jlink();
        }
        let protocol = match self.protocol.as_str() {
            "SWD" => Some(probe_rs::probe::WireProtocol::Swd),
            "JTAG" => Some(probe_rs::probe::WireProtocol::Jtag),
            _ => None,
        };

        // 1. 枚举当前所有连入的调试器
        let lister = probe_rs::probe::list::Lister::new();
        let probes = lister.list_all();

        if probes.is_empty() {
            self.last_error = Some("连接失败: 未检测到任何调试器".to_string());
            return false;
        }

        let target_probe_info = if let Some(target_id) = &self.selected_probe_id {
            match probes.into_iter().find(|p| {
                format!(
                    "{},SN:{}",
                    p.identifier,
                    p.serial_number.as_deref().unwrap_or("N/A")
                ) == *target_id
            }) {
                Some(probe) => Some(probe),
                None => {
                    self.last_error =
                        Some("连接失败: 找不到指定的调试器（可能已被拔出）".to_string());
                    return false;
                }
            }
        } else {
            None
        };

        if let Some(probe_info) = target_probe_info {
            match probe_info.open() {
                Ok(mut probe) => {
                    // 4. 先在 probe 层级设置协议和速率，然后再 Attach
                    if let Some(proto) = protocol {
                        if let Err(e) = probe.select_protocol(proto) {
                            self.last_error = Some(format!("协议设置失败: {e}"));
                            return false;
                        }
                    }

                    if let Err(e) = probe.set_speed(self.speed_khz) {
                        self.last_error = Some(format!("速率设置失败: {e}"));
                        return false;
                    }

                    // 5. 将配置好的 Probe Attach 到指定芯片
                    match probe.attach(self.chip_name.clone(), Default::default()) {
                        Ok(session) => {
                            self.session = Some(Box::new(session));
                            self.connected = true;
                            true
                        }
                        Err(e) => {
                            self.last_error = Some(format!("连接芯片失败: {e}"));
                            false
                        }
                    }
                }
                Err(e) => {
                    self.last_error = Some(format!("打开调试器失败: {e}, 请多次尝试或检查连接"));
                    false
                }
            }
        } else {
            let config = probe_rs::SessionConfig {
                speed: Some(self.speed_khz),
                protocol,
                ..Default::default()
            };
            match Session::auto_attach(&self.chip_name, config) {
                Ok(session) => {
                    self.session = Some(Box::new(session));
                    self.connected = true;
                    true
                }
                Err(e) => {
                    self.last_error = Some(format!("连接失败: {e}, 请多次尝试或检查连接"));
                    false
                }
            }
        }
    }

    pub fn disconnect(&mut self) {
        self.invalidate_core();
        self.session = None;
        self.close_jlink();
        self.connected = false;
    }

    fn connect_jlink(&mut self) -> bool {
        let result = jlink_serial(self.selected_probe_id.as_deref())
            .and_then(|serial| JLink::connect(serial, &self.chip_name, self.speed_khz));
        match result {
            Ok(link) => {
                self.jlink = Some(link);
                self.connected = true;
                true
            }
            Err(error) => {
                self.last_error = Some(format!("连接失败: {error}"));
                false
            }
        }
    }

    fn close_jlink(&mut self) {
        self.stop_hss();
        self.hss_error = None;
        self.hss_retry_at = None;
        self.jlink = None;
    }

    /// Stop the HSS stream; it restarts with a fresh time base on the next cycle.
    pub fn stop_hss(&mut self) {
        if let Some(link) = self.jlink.as_mut() {
            link.hss_stop();
        }
        self.hss = None;
    }

    /// Target memory through whichever backend is connected.
    fn mem(&mut self) -> Result<&mut dyn TargetMem, String> {
        if self.jlink.is_some() {
            return Ok(self.jlink.as_mut().expect("checked above"));
        }
        self.core_mut()
            .map(|core| core as &mut dyn TargetMem)
            .map_err(|error| format!("获取核心失败: {error}"))
    }

    pub fn reset_target_result(&mut self) -> Result<(), probe_rs::Error> {
        self.last_error = None;
        match self.core_mut().and_then(|core| core.reset()) {
            Ok(_) => Ok(()),
            Err(e) => {
                self.last_error = Some(format!("复位失败: {e}"));
                Err(e)
            }
        }
    }

    pub fn flash_firmware(&mut self, path: &Path) -> Result<(), String> {
        if !self.connected {
            return Err("请先连接目标设备".to_owned());
        }

        if self.jlink.is_some() {
            return Err(HSS_DEBUG_UNAVAILABLE.to_owned());
        }
        let image_kind = FirmwareImageKind::from_path(path)?;
        self.last_error = None;
        self.invalidate_core();
        self.rec.invalidate();

        let result: Result<(), String> = (|| {
            let session = self
                .session
                .as_deref_mut()
                .ok_or_else(|| "Probe 会话不可用，请重新连接".to_owned())?;
            let format = match image_kind {
                FirmwareImageKind::Elf => probe_rs::flashing::Format::Elf(Default::default()),
                FirmwareImageKind::Hex => probe_rs::flashing::Format::Hex,
                FirmwareImageKind::Uf2 => probe_rs::flashing::Format::Uf2,
                FirmwareImageKind::Bin => {
                    let base_address = session
                        .target()
                        .memory_map
                        .iter()
                        .filter_map(|region| region.as_nvm_region())
                        .find(|region| region.is_boot_memory() && !region.is_alias)
                        .or_else(|| {
                            session
                                .target()
                                .memory_map
                                .iter()
                                .filter_map(|region| region.as_nvm_region())
                                .find(|region| !region.is_alias)
                        })
                        .map(|region| region.range.start)
                        .ok_or_else(|| {
                            "目标芯片没有可用的 NVM 区域，无法确定 BIN 基址".to_owned()
                        })?;
                    probe_rs::flashing::Format::Bin(probe_rs::flashing::BinOptions {
                        base_address: Some(base_address),
                        skip: 0,
                    })
                }
            };

            let mut options = probe_rs::flashing::DownloadOptions::default();
            options.verify = true;
            probe_rs::flashing::download_file_with_options(session, path, format, options)
                .map_err(|error| format!("烧录失败: {error}"))?;

            session
                .core(0)
                .and_then(|mut core| core.reset())
                .map_err(|error| format!("固件已写入，但复位目标失败: {error}"))?;
            Ok(())
        })();

        if let Err(error) = &result {
            self.last_error = Some(error.clone());
        }
        result
    }

    /// Install a new read plan and the recorder header address (if the ELF has one).
    pub fn configure_slots(
        &mut self,
        slots: Vec<AcqSlot>,
        mappings: Vec<VarSlotMapping>,
        rec_base: Option<u64>,
    ) {
        self.slots = slots;
        self.slot_values.resize(self.slots.len(), [0; 4]);
        self.var_mappings = mappings;
        self.stream_configured = self
            .slots
            .iter()
            .map(|slot| slot.needed_for_stream)
            .collect();
        self.rec_coverage_on = false;
        self.rec.configure(rec_base);
        // The curve set changed: replan HSS on the next cycle.
        self.stop_hss();
        self.hss_retry_at = None;
    }

    /// Stop polling slots that are only needed by recorder-covered curves.
    fn apply_rec_coverage(&mut self) {
        let mappings: Vec<(u64, u32, bool)> = self
            .var_mappings
            .iter()
            .map(|mapping| (mapping.address, mapping.size, mapping.stream_enabled))
            .collect();
        self.rec.assign(&mappings);
        let mut polled = vec![false; self.slots.len()];
        for (index, mapping) in self.var_mappings.iter().enumerate() {
            if mapping.stream_enabled && !self.rec_covers(index) {
                for &slot in &mapping.slot_indices {
                    polled[slot] = true;
                }
            }
        }
        for (index, slot) in self.slots.iter_mut().enumerate() {
            let configured = self.stream_configured.get(index).copied().unwrap_or(false);
            slot.needed_for_stream = configured && polled[index];
        }
        self.rec_coverage_on = self.rec.is_active();
    }

    fn rec_covers(&self, mapping: usize) -> bool {
        self.rec
            .assignments
            .get(mapping)
            .copied()
            .flatten()
            .is_some()
    }

    /// Calculate the set of 32-bit aligned addresses covering [address, address+size).
    /// Size is capped at 8 (max ProbeSession::val capacity).
    pub fn slot_addresses(address: u64, size: u32) -> Vec<u64> {
        let end = address.saturating_add((size as u64).min(8));
        let start = address & !3;
        let mut addrs = Vec::new();
        let mut a = start;
        while a < end {
            addrs.push(a);
            a = a.wrapping_add(4);
        }
        addrs
    }

    /// Two-phase acquisition:
    /// 1. Read all 32-bit slots into the reusable `slot_values` array, merging
    ///    nearby RAM slots into block reads (see [`plan_read_blocks`])
    /// 2. Assemble per-variable values from slots → push to the ring buffer
    pub fn acquire_from_slots(&mut self) -> Result<(), String> {
        self.acquire_from_slots_mode(true)
    }

    pub fn acquire_latest_from_slots(&mut self) -> Result<(), String> {
        self.acquire_from_slots_mode(false)
    }

    fn acquire_from_slots_mode(&mut self, publish_stream: bool) -> Result<(), String> {
        if !self.connected || self.slots.is_empty() {
            return Ok(());
        }
        if self.jlink.is_some() {
            return self.acquire_jlink(publish_stream);
        }
        let started = Instant::now();
        let ts = self.timer.elapsed().as_secs_f64();
        if let Err(error) = self.ensure_core() {
            let message = format!("获取核心失败: {error}");
            self.last_error = Some(message.clone());
            return Err(message);
        }

        if publish_stream && self.rec.is_configured() {
            let core = self.cached_core.as_mut().expect("core was initialized");
            match self.rec.ensure_header(core, ts) {
                Ok(true) => self.apply_rec_coverage(),
                Ok(false) => {}
                Err(message) => return Err(self.fail_cycle(message)),
            }
        }
        if self.rec_coverage_on != self.rec.is_active() {
            // Recorder lost (restart, reconnect): poll the curves again.
            self.apply_rec_coverage();
        }
        let rec_on = publish_stream && self.rec.is_active();

        // Curves are read every cycle; table-only slots are polled at the table
        // rate so a large table no longer slows the curves down. Curves covered
        // by the firmware recorder are not polled at all.
        let has_stream_poll =
            publish_stream && self.slots.iter().any(|slot| slot.needed_for_stream);
        let has_stream = has_stream_poll || rec_on;
        let latest_due = !has_stream
            || self.last_latest_poll.is_none_or(|last| {
                started.saturating_duration_since(last) >= self.monitor.latest_poll_interval()
            });
        let stream_blocks = if has_stream_poll {
            plan_read_blocks(&self.slots, |slot| slot.needed_for_stream)
        } else {
            Vec::new()
        };
        let latest_blocks = if latest_due {
            plan_read_blocks(&self.slots, |slot| {
                if has_stream {
                    slot.needed_for_latest && !slot.needed_for_stream
                } else {
                    publish_stream || slot.needed_for_latest
                }
            })
        } else {
            Vec::new()
        };

        let core = self.cached_core.as_mut().expect("core was initialized");
        self.slot_values.resize(self.slots.len(), [0; 4]);
        let read = timed_read(core, &self.slots, &mut self.slot_values, &stream_blocks).and_then(
            |stream_ms| {
                timed_read(core, &self.slots, &mut self.slot_values, &latest_blocks)
                    .map(|latest_ms| (stream_ms, latest_ms))
            },
        );
        let (stream_ms, latest_ms) = match read {
            Ok(times) => times,
            Err(message) => {
                self.invalidate_core();
                self.last_error = Some(message.clone());
                if publish_stream {
                    self.stats.record_error(&message);
                }
                return Err(message);
            }
        };
        if latest_due {
            self.last_latest_poll = Some(started);
        }

        if rec_on {
            let now = self.timer.elapsed().as_secs_f64();
            let core = self.cached_core.as_mut().expect("core was initialized");
            match self.rec.poll(core, now) {
                Ok(outputs) => {
                    for output in outputs {
                        let mapping = &self.var_mappings[output.mapping];
                        if mapping.latest_enabled {
                            if let Some(&(_, last)) = output.samples.last() {
                                mapping.latest.store(last);
                            }
                        }
                        for sample in output.samples {
                            mapping.incoming.push(sample);
                        }
                    }
                }
                Err(message) => return Err(self.fail_cycle(message)),
            }
        }

        for (index, mapping) in self.var_mappings.iter().enumerate() {
            let push_stream = publish_stream && mapping.stream_enabled && !self.rec_covers(index);
            // Its slots were read this cycle either as stream slots or in the poll.
            let store_latest = mapping.latest_enabled && (latest_due || push_stream);
            if !(push_stream || store_latest) {
                continue;
            }
            let val = assemble_value(mapping, &self.slot_values);
            if push_stream {
                mapping.incoming.push((ts, val));
            }
            if store_latest {
                mapping.latest.store(val);
            }
        }

        if publish_stream {
            self.stats.record_cycle(
                started,
                has_stream.then(|| (stream_ms, plan_cost(&stream_blocks))),
                latest_due.then(|| (latest_ms, plan_cost(&latest_blocks))),
            );
            let target_hz = self.monitor.latest_poll_hz();
            let now = Instant::now();
            if let Some(mut snapshot) = self.stats.take_if_due(now, target_hz) {
                if self.rec.is_configured() {
                    let window_s = now
                        .saturating_duration_since(self.rec_window_start)
                        .as_secs_f64();
                    let matched = self
                        .var_mappings
                        .iter()
                        .enumerate()
                        .filter(|(index, _)| self.rec_covers(*index))
                        .map(|(_, mapping)| mapping.address)
                        .collect();
                    snapshot.rec = Some(self.rec.take_stats(window_s, matched));
                }
                self.rec_window_start = now;
                self.monitor.publish(snapshot);
            }
        }
        Ok(())
    }

    /// J-Link high-speed mode: curves come from HSS (probe-timed samples), the
    /// table is polled with `ReadMemEx`. Without HSS the curves fall back to polling.
    fn acquire_jlink(&mut self, publish_stream: bool) -> Result<(), String> {
        let started = Instant::now();
        let hss_on = publish_stream && self.ensure_hss(started);
        let mut hss_ms = 0.0;
        if hss_on {
            match self.poll_hss() {
                Ok(ms) => hss_ms = ms,
                Err(message) => {
                    self.stop_hss();
                    self.hss_error = Some(message.clone());
                    self.hss_retry_at = Some(started + HSS_RETRY);
                    self.last_error = Some(message.clone());
                    self.stats.record_error(&message);
                    return Err(message);
                }
            }
        }

        let poll_stream = publish_stream && !hss_on;
        let has_stream_poll = poll_stream && self.slots.iter().any(|slot| slot.needed_for_stream);
        let has_stream = has_stream_poll || hss_on;
        let latest_due = !has_stream
            || self.last_latest_poll.is_none_or(|last| {
                started.saturating_duration_since(last) >= self.monitor.latest_poll_interval()
            });
        let stream_blocks = if has_stream_poll {
            plan_read_blocks(&self.slots, |slot| slot.needed_for_stream)
        } else {
            Vec::new()
        };
        let latest_blocks = if !latest_due {
            Vec::new()
        } else if hss_on {
            // HSS-covered curves get their table value from the stream.
            let mut wanted = vec![false; self.slots.len()];
            for mapping in &self.var_mappings {
                if mapping.latest_enabled && !mapping.stream_enabled {
                    for &slot in &mapping.slot_indices {
                        wanted[slot] = true;
                    }
                }
            }
            plan_read_blocks_where(&self.slots, |index, _| wanted[index])
        } else {
            plan_read_blocks(&self.slots, |slot| {
                if has_stream {
                    slot.needed_for_latest && !slot.needed_for_stream
                } else {
                    publish_stream || slot.needed_for_latest
                }
            })
        };

        let link = self.jlink.as_mut().expect("J-Link mode");
        self.slot_values.resize(self.slots.len(), [0; 4]);
        let read = timed_read(link, &self.slots, &mut self.slot_values, &stream_blocks).and_then(
            |stream_ms| {
                timed_read(link, &self.slots, &mut self.slot_values, &latest_blocks)
                    .map(|latest_ms| (stream_ms, latest_ms))
            },
        );
        let (stream_ms, latest_ms) = match read {
            Ok(times) => times,
            Err(message) => {
                self.last_error = Some(message.clone());
                if publish_stream {
                    self.stats.record_error(&message);
                }
                return Err(message);
            }
        };
        if latest_due {
            self.last_latest_poll = Some(started);
        }
        let ts = self.timer.elapsed().as_secs_f64();
        for mapping in &self.var_mappings {
            if hss_on && mapping.stream_enabled {
                continue;
            }
            let push_stream = poll_stream && mapping.stream_enabled;
            let store_latest = mapping.latest_enabled && (latest_due || push_stream);
            if !(push_stream || store_latest) {
                continue;
            }
            let val = assemble_value(mapping, &self.slot_values);
            if push_stream {
                mapping.incoming.push((ts, val));
            }
            if store_latest {
                mapping.latest.store(val);
            }
        }

        if publish_stream {
            let stream = if hss_on {
                Some((hss_ms, PlanCost::default()))
            } else {
                has_stream.then(|| (stream_ms, plan_cost(&stream_blocks)))
            };
            self.stats.record_cycle(
                started,
                stream,
                latest_due.then(|| (latest_ms, plan_cost(&latest_blocks))),
            );
            let target_hz = self.monitor.latest_poll_hz();
            let now = Instant::now();
            if let Some(mut snapshot) = self.stats.take_if_due(now, target_hz) {
                let window_s = now
                    .saturating_duration_since(self.rec_window_start)
                    .as_secs_f64();
                snapshot.hss = Some(self.take_hss_stats(window_s));
                self.rec_window_start = now;
                self.monitor.publish(snapshot);
            }
        }
        if hss_on {
            // HSS buffers in the probe; no need to spin the USB link.
            let spent = started.elapsed();
            if spent < HSS_MIN_CYCLE {
                std::thread::sleep(HSS_MIN_CYCLE - spent);
            }
        }
        Ok(())
    }

    /// Start HSS for the current curves if it is not running; false = poll instead.
    fn ensure_hss(&mut self, now: Instant) -> bool {
        if self.hss.is_some() {
            return true;
        }
        if self.hss_retry_at.is_some_and(|at| now < at) {
            return false;
        }
        let vars: Vec<HssVar> = self
            .var_mappings
            .iter()
            .enumerate()
            .filter(|(_, mapping)| mapping.stream_enabled && mapping.size > 0)
            .map(|(index, mapping)| HssVar {
                mapping: index,
                address: mapping.address,
                size: mapping.size,
            })
            .collect();
        if vars.is_empty() {
            return false;
        }
        let Some(link) = self.jlink.as_mut() else {
            return false;
        };
        let mut error = String::new();
        let mut tried_blocks = usize::MAX;
        for gap in HSS_GAP_LADDER {
            let plan = plan_hss(&vars, gap);
            if plan.blocks.len() >= tried_blocks {
                continue;
            }
            tried_blocks = plan.blocks.len();
            match link.hss_start(&plan.blocks, self.hss_period_us) {
                Ok(()) => {
                    self.hss = Some(HssRun {
                        decoder: HssDecoder::new(plan.record_len),
                        plan,
                        cadence: HssCadence::default(),
                        clock: HssClock::default(),
                        merge_gap: gap,
                        curves: vars.len(),
                        window_records: 0,
                        window_read_ms: 0.0,
                        window_reads: 0,
                    });
                    self.hss_error = None;
                    self.hss_retry_at = None;
                    return true;
                }
                Err(-3) => {
                    error = format!(
                        "{}（已合并到 {} 块）。减少曲线，或把常看的变量放进同一个结构体",
                        hss_start_error(-3),
                        tried_blocks
                    );
                }
                Err(code) => {
                    error = hss_start_error(code);
                    break;
                }
            }
        }
        self.hss_error = Some(format!("HSS 未启动：{error}；曲线暂用轮询，3 s 后重试"));
        self.hss_retry_at = Some(now + HSS_RETRY);
        false
    }

    /// Drain the probe's HSS buffer into the curves; returns the time spent, ms.
    fn poll_hss(&mut self) -> Result<f64, String> {
        let started = Instant::now();
        let (Some(link), Some(run)) = (self.jlink.as_mut(), self.hss.as_mut()) else {
            return Ok(0.0);
        };
        self.hss_buf.resize(HSS_READ_BUFFER, 0);
        let record_len = run.plan.record_len;
        let mut stamps: Vec<u64> = Vec::new();
        let mut records: Vec<u8> = Vec::new();
        for _ in 0..16 {
            let count = link.hss_read(&mut self.hss_buf)?;
            if count == 0 {
                break;
            }
            run.decoder.feed(&self.hss_buf[..count], |ts, record| {
                stamps.push(ts);
                records.extend_from_slice(record);
            });
            if count < self.hss_buf.len() {
                break;
            }
        }
        run.window_reads += 1;
        let Some(&newest) = stamps.last() else {
            run.window_read_ms += started.elapsed().as_secs_f64() * 1000.0;
            return Ok(started.elapsed().as_secs_f64() * 1000.0);
        };
        for &ts in &stamps {
            run.cadence.observe(ts);
        }
        let now = self.timer.elapsed().as_secs_f64();
        run.clock.observe(newest, now);
        for (ts, record) in stamps.iter().zip(records.chunks_exact(record_len)) {
            let t = run.clock.time_of(*ts).unwrap_or(now);
            for member in &run.plan.members {
                self.var_mappings[member.mapping]
                    .incoming
                    .push((t, member_value(record, member)));
            }
        }
        if let Some(last) = records.chunks_exact(record_len).last() {
            for member in &run.plan.members {
                let mapping = &self.var_mappings[member.mapping];
                if mapping.latest_enabled {
                    mapping.latest.store(member_value(last, member));
                }
            }
        }
        run.window_records += stamps.len() as u64;
        let ms = started.elapsed().as_secs_f64() * 1000.0;
        run.window_read_ms += ms;
        Ok(ms)
    }

    fn take_hss_stats(&mut self, window_s: f64) -> HssStats {
        let mut stats = HssStats {
            period_us: self.hss_period_us,
            error: self.hss_error.clone(),
            ..Default::default()
        };
        if let Some(run) = self.hss.as_mut() {
            stats.active = true;
            stats.records_hz = if window_s > 0.0 {
                run.window_records as f64 / window_s
            } else {
                0.0
            };
            stats.measured_period_us = run.cadence.period_us().unwrap_or(0) as f64;
            stats.curves = run.curves;
            stats.blocks = run.plan.blocks.len();
            stats.record_bytes = run.plan.record_len;
            stats.merge_gap = run.merge_gap;
            stats.lost_total = run.cadence.lost;
            stats.gaps_total = run.cadence.gaps;
            stats.backwards = run.cadence.backwards;
            stats.read_ms = if run.window_reads > 0 {
                run.window_read_ms / run.window_reads as f64
            } else {
                0.0
            };
            run.window_records = 0;
            run.window_read_ms = 0.0;
            run.window_reads = 0;
        }
        stats
    }

    /// Called when streaming pauses so the gap is not counted as a period.
    /// Record a failed cycle and drop the cached core; returns the message.
    fn fail_cycle(&mut self, message: String) -> String {
        self.invalidate_core();
        self.last_error = Some(message.clone());
        self.stats.record_error(&message);
        message
    }

    pub fn pause_statistics(&mut self) {
        self.rec.pause();
        self.stop_hss();
        self.stats.reset_timing();
        self.monitor.clear();
    }

    /// Perform a read-only core status request to verify that the physical link is alive.
    pub fn check_link(&mut self) -> Result<(), String> {
        if !self.connected {
            return Err("Probe 未连接".to_owned());
        }
        if let Some(link) = self.jlink.as_mut() {
            return link
                .read_scalar(CPUID_ADDRESS, 4)
                .map(|_| ())
                .map_err(|error| format!("J-Link 链路检测失败: {error}"));
        }
        self.core_mut()
            .map_err(|error| format!("获取核心失败: {error}"))?
            .status()
            .map(|_| ())
            .map_err(|error| format!("Probe 链路检测失败: {error}"))
    }

    pub fn write_value_result(
        &mut self,
        addr: u64,
        size: u32,
        value: u64,
    ) -> Result<(), probe_rs::Error> {
        self.mem()
            .and_then(|mem| mem.write_scalar(addr, size, value))
            .map_err(probe_rs::Error::Other)
    }

    pub fn guarded_ai_write(
        &mut self,
        spec: &crate::ai_write::WriteSpec,
    ) -> crate::ai_write::WriteOutcome {
        use crate::ai_write::{Access, WriteOutcome, guarded_io};
        use std::sync::atomic::Ordering;
        if !self.connected
            || !spec.gate.load(Ordering::Acquire)
            || std::time::Instant::now() >= spec.expires_at
        {
            return WriteOutcome::rejected("target disconnected or write permission revoked");
        }
        let mem = match self.mem() {
            Ok(mem) => mem,
            Err(error) => return WriteOutcome::rejected(error),
        };
        guarded_io(
            spec.size,
            spec.expected,
            spec.value,
            &spec.gate,
            spec.expires_at,
            |action| match action {
                Access::Read => mem.read_scalar(spec.address, spec.size),
                Access::Write(value) => {
                    mem.write_scalar(spec.address, spec.size, value).map(|()| 0)
                }
            },
        )
    }

    /// Read a group of SVD registers while holding one probe core handle.
    /// Individual failures are returned without cancelling the remaining reads.
    pub fn read_registers(
        &mut self,
        requests: &[RegisterReadRequest],
    ) -> Vec<(u64, Result<u64, String>)> {
        let mem = match self.mem() {
            Ok(mem) => mem,
            Err(error) => {
                return requests
                    .iter()
                    .map(|request| (request.id, Err(error.clone())))
                    .collect();
            }
        };

        requests
            .iter()
            .map(|request| {
                let result = match request.size_bytes {
                    size @ (1 | 2 | 4 | 8) => mem.read_scalar(request.address, u32::from(size)),
                    size => {
                        return (request.id, Err(format!("不支持 {size} 字节寄存器读取")));
                    }
                };
                (
                    request.id,
                    result.map_err(|error| format!("读取 0x{:08X} 失败: {error}", request.address)),
                )
            })
            .collect()
    }
}

/// Only slots inside the Cortex-M code/SRAM regions (0x1000_0000..0x4000_0000) are
/// merged. Peripheral and system space is never read speculatively, because reading
/// a register in a gap can have side effects (e.g. clearing a UART status flag).
const BLOCK_RAM_START: u64 = 0x1000_0000;
const BLOCK_RAM_END: u64 = 0x4000_0000;
/// Largest unrequested gap (bytes) bridged inside one block. Small enough never to
/// cross holes between separate RAM banks (e.g. H7 DTCM → AXI SRAM).
const BLOCK_MAX_GAP_BYTES: u64 = 64;
/// Upper bound of one block read (words); keeps each transfer short.
const BLOCK_MAX_WORDS: usize = 256;

/// One contiguous 32-bit block read covering one or more acquisition slots.
#[derive(Debug, PartialEq, Eq)]
pub struct ReadBlock {
    pub start: u64,
    pub words: usize,
    /// (slot index, word offset inside the block)
    pub members: Vec<(usize, usize)>,
}

fn block_mergeable(address: u64) -> bool {
    (BLOCK_RAM_START..BLOCK_RAM_END).contains(&address)
}

/// Group the selected slots into block reads.
///
/// Slots outside RAM, or separated by more than [`BLOCK_MAX_GAP_BYTES`], stay as
/// single-word blocks, which is exactly the previous per-word behaviour.
pub fn plan_read_blocks(slots: &[AcqSlot], select: impl Fn(&AcqSlot) -> bool) -> Vec<ReadBlock> {
    plan_read_blocks_where(slots, |_, slot| select(slot))
}

/// [`plan_read_blocks`] with the slot index available to the selector.
pub fn plan_read_blocks_where(
    slots: &[AcqSlot],
    select: impl Fn(usize, &AcqSlot) -> bool,
) -> Vec<ReadBlock> {
    let mut order: Vec<usize> = (0..slots.len()).filter(|&i| select(i, &slots[i])).collect();
    order.sort_by_key(|&i| slots[i].address);

    let mut blocks: Vec<ReadBlock> = Vec::new();
    for index in order {
        let address = slots[index].address;
        if let Some(last) = blocks.last_mut() {
            let end = last.start + 4 * last.words as u64;
            let words_needed = ((address - last.start) / 4) as usize + 1;
            if block_mergeable(last.start)
                && block_mergeable(address)
                && address >= end
                && address - end <= BLOCK_MAX_GAP_BYTES
                && words_needed <= BLOCK_MAX_WORDS
            {
                last.words = words_needed;
                last.members.push((index, words_needed - 1));
                continue;
            }
        }
        blocks.push(ReadBlock {
            start: address,
            words: 1,
            members: vec![(index, 0)],
        });
    }
    blocks
}

/// Probe transfer cost of a read plan.
pub fn plan_cost(blocks: &[ReadBlock]) -> PlanCost {
    PlanCost {
        transfers: blocks.len(),
        words: blocks.iter().map(|block| block.words).sum(),
        peripheral: blocks
            .iter()
            .filter(|block| !block_mergeable(block.start))
            .count(),
    }
}

/// Read `blocks` into `slot_values`; returns the elapsed time in ms.
fn timed_read(
    core: &mut dyn TargetMem,
    slots: &[AcqSlot],
    slot_values: &mut [[u8; 4]],
    blocks: &[ReadBlock],
) -> Result<f64, String> {
    let started = Instant::now();
    let mut buf: Vec<u32> = Vec::new();
    for block in blocks {
        if block.words > 1 {
            buf.clear();
            buf.resize(block.words, 0);
            if core.read_words(block.start, &mut buf).is_ok() {
                for &(slot_index, word) in &block.members {
                    slot_values[slot_index] = buf[word].to_le_bytes();
                }
                continue;
            }
            // Block read failed: fall back to the original per-word reads so
            // the error (if any) is reported for a concrete address.
        }
        for &(slot_index, _) in &block.members {
            let address = slots[slot_index].address;
            match core.read_scalar(address, 4) {
                Ok(v) => slot_values[slot_index] = (v as u32).to_le_bytes(),
                Err(e) => return Err(format!("读取 {address:#010x} 失败: {e}")),
            }
        }
    }
    Ok(started.elapsed().as_secs_f64() * 1000.0)
}

/// Assemble one variable's little-endian bytes from its 32-bit slots.
fn assemble_value(mapping: &VarSlotMapping, slot_values: &[[u8; 4]]) -> [u8; 8] {
    let mut val = [0u8; 8];
    let mut pos: usize = 0;
    let size = (mapping.size as usize).min(8);
    for (i, &slot_index) in mapping.slot_indices.iter().enumerate() {
        let sv = &slot_values[slot_index];
        let start = if i == 0 {
            mapping.byte_offset.min(3)
        } else {
            0
        };
        let copy_len = (4 - start).min(size - pos);
        val[pos..pos + copy_len].copy_from_slice(&sv[start..start + copy_len]);
        pos += copy_len;
        if pos >= size {
            break;
        }
    }
    val
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{
        AcqSlot, FirmwareImageKind, ReadBlock, VarSlotMapping, assemble_value, plan_cost,
        plan_read_blocks,
    };
    use crate::model::{LatestValue, PlanCost, RingBuffer};
    use std::sync::Arc;

    fn slots(addrs: &[(u64, bool)]) -> Vec<AcqSlot> {
        addrs
            .iter()
            .map(|&(address, needed_for_latest)| AcqSlot {
                address,
                needed_for_latest,
                needed_for_stream: !needed_for_latest,
            })
            .collect()
    }

    #[test]
    fn merges_nearby_ram_slots_in_address_order() {
        let s = slots(&[
            (0x2000_0010, true),
            (0x2000_0000, true),
            (0x2000_0004, true),
        ]);
        assert_eq!(
            plan_read_blocks(&s, |_| true),
            vec![ReadBlock {
                start: 0x2000_0000,
                words: 5,
                members: vec![(1, 0), (2, 1), (0, 4)],
            }]
        );
    }

    #[test]
    fn splits_when_gap_exceeds_limit() {
        // 0x2000_0004 end → 0x2000_0048 start: gap 68 bytes > 64
        let s = slots(&[(0x2000_0000, true), (0x2000_0048, true)]);
        let blocks = plan_read_blocks(&s, |_| true);
        assert_eq!(blocks.len(), 2);
        // gap of exactly 64 bytes is still bridged
        let s = slots(&[(0x2000_0000, true), (0x2000_0044, true)]);
        let blocks = plan_read_blocks(&s, |_| true);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].words, 18);
    }

    #[test]
    fn never_merges_peripheral_addresses() {
        let s = slots(&[
            (0x4001_1000, true),
            (0x4001_1004, true),
            (0x2000_0000, true),
        ]);
        let blocks = plan_read_blocks(&s, |_| true);
        assert_eq!(blocks.len(), 3);
        assert!(blocks.iter().all(|b| b.words == 1));
    }

    #[test]
    fn caps_block_length() {
        let s: Vec<AcqSlot> = (0..300u64)
            .map(|i| AcqSlot {
                address: 0x2000_0000 + 4 * i,
                needed_for_latest: true,
                needed_for_stream: false,
            })
            .collect();
        let blocks = plan_read_blocks(&s, |_| true);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].words, 256);
        assert_eq!(blocks[1].words, 44);
        let covered: usize = blocks.iter().map(|b| b.members.len()).sum();
        assert_eq!(covered, 300);
    }

    #[test]
    fn latest_mode_reads_only_needed_slots() {
        let s = slots(&[(0x2000_0000, false), (0x2000_0004, true)]);
        assert_eq!(
            plan_read_blocks(&s, |slot| slot.needed_for_latest),
            vec![ReadBlock {
                start: 0x2000_0004,
                words: 1,
                members: vec![(1, 0)],
            }]
        );
    }

    #[test]
    fn stream_and_table_slots_are_planned_separately() {
        let s = vec![
            AcqSlot {
                address: 0x2000_0000,
                needed_for_latest: false,
                needed_for_stream: true,
            },
            AcqSlot {
                address: 0x2000_0004,
                needed_for_latest: true,
                needed_for_stream: false,
            },
            AcqSlot {
                address: 0x2000_0008,
                needed_for_latest: true,
                needed_for_stream: true,
            },
        ];
        let stream = plan_read_blocks(&s, |slot| slot.needed_for_stream);
        let table = plan_read_blocks(&s, |slot| slot.needed_for_latest && !slot.needed_for_stream);
        assert_eq!(stream.len(), 1);
        assert_eq!(stream[0].members, vec![(0, 0), (2, 2)]);
        assert_eq!(table.len(), 1);
        assert_eq!(table[0].members, vec![(1, 0)]);
    }

    #[test]
    fn plan_cost_counts_transfers_words_and_peripherals() {
        let s = slots(&[
            (0x2000_0000, true),
            (0x2000_0008, true),
            (0x4001_1000, true),
        ]);
        let blocks = plan_read_blocks(&s, |_| true);
        assert_eq!(
            plan_cost(&blocks),
            PlanCost {
                transfers: 2,
                words: 4,
                peripheral: 1,
            }
        );
    }

    #[test]
    fn assembles_unaligned_values_across_slots() {
        let mapping = VarSlotMapping {
            address: 0x2000_0002,
            slot_indices: vec![0, 1],
            size: 4,
            byte_offset: 2,
            incoming: Arc::new(RingBuffer::with_capacity(1)),
            latest: Arc::new(LatestValue::default()),
            stream_enabled: true,
            latest_enabled: false,
        };
        let values = [[0x10, 0x11, 0x12, 0x13], [0x20, 0x21, 0x22, 0x23]];
        assert_eq!(
            assemble_value(&mapping, &values),
            [0x12, 0x13, 0x20, 0x21, 0, 0, 0, 0]
        );
    }

    #[test]
    fn detects_supported_firmware_formats_case_insensitively() {
        assert_eq!(
            FirmwareImageKind::from_path(Path::new("firmware.ELF")),
            Ok(FirmwareImageKind::Elf)
        );
        assert_eq!(
            FirmwareImageKind::from_path(Path::new("firmware.axf")),
            Ok(FirmwareImageKind::Elf)
        );
        assert_eq!(
            FirmwareImageKind::from_path(Path::new("firmware.hex")),
            Ok(FirmwareImageKind::Hex)
        );
        assert_eq!(
            FirmwareImageKind::from_path(Path::new("firmware.bin")),
            Ok(FirmwareImageKind::Bin)
        );
        assert_eq!(
            FirmwareImageKind::from_path(Path::new("firmware.uf2")),
            Ok(FirmwareImageKind::Uf2)
        );
        assert!(FirmwareImageKind::from_path(Path::new("firmware.txt")).is_err());
    }
}
