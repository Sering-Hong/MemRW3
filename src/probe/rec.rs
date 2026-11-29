//! Firmware recorder ("固件记录") reader.
//!
//! The firmware module `memrw_rec.c` writes one fixed-size frame per control
//! period into a RAM ring and bumps a sequence counter after each complete
//! frame. The host only reads: it tracks its own read position, detects
//! overwritten or skipped frames from the sequence numbers, and maps the
//! firmware millisecond tick onto the host session time axis.
//!
//! Memory layout of the header symbol `g_memrw_rec` (little-endian words):
//!
//! | word | content |
//! | --- | --- |
//! | 0 | magic `MRRC` (0x4352524D) |
//! | 1 | version (low 16) · frame_size bytes (high 16) |
//! | 2 | n_ch (low 16) · capacity frames (high 16) |
//! | 3 | nominal period µs |
//! | 4 | seq: frames written so far |
//! | 5 | frames base address |
//! | 6 + 2i | channel i address |
//! | 7 + 2i | channel i type (bits 0..8) · size bytes (bits 8..16) |
//!
//! Each frame is `seq u32 | tick_ms u32 | value u32 × n_ch`; values hold the
//! variable's raw little-endian bytes in their low `size` bytes.

use probe_rs::{Core, MemoryInterface};

use crate::model::{RecState, RecStats};

/// Header symbol the firmware exports.
pub const REC_SYMBOL: &str = "g_memrw_rec";
pub const REC_MAGIC: u32 = 0x4352_524D;
pub const REC_VERSION: u16 = 1;
pub const REC_MAX_CH: usize = 16;
/// Header length in 32-bit words.
pub const REC_HEADER_WORDS: usize = 6 + 2 * REC_MAX_CH;
const SEQ_WORD: u64 = 4;
/// Frames this close to being overwritten are not read.
const OVERWRITE_MARGIN: u32 = 8;
/// Retry interval for a missing or invalid header, seconds.
const HEADER_RETRY_S: f64 = 1.0;
/// Clock offset correction window and per-window slew limit, seconds.
const CLOCK_WINDOW_S: f64 = 1.0;
const CLOCK_MAX_SLEW_S: f64 = 0.0005;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecChannel {
    pub address: u64,
    pub type_code: u8,
    pub size: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecHeader {
    pub frame_size: u32,
    pub capacity: u32,
    pub period_us: u32,
    pub seq: u32,
    pub frames_addr: u64,
    pub channels: Vec<RecChannel>,
}

impl RecHeader {
    /// Frame length in words.
    pub fn frame_words(&self) -> usize {
        (self.frame_size / 4) as usize
    }

    /// Validate and decode the header words read from the target.
    pub fn parse(words: &[u32]) -> Result<Self, String> {
        if words.len() < REC_HEADER_WORDS {
            return Err("头部长度不足".into());
        }
        if words[0] != REC_MAGIC {
            return Err(if words[0] == 0 {
                "未初始化（固件尚未调用 MemRW_Rec_Init 或记录未开启）".into()
            } else {
                format!("魔数不符：{:#010x}", words[0])
            });
        }
        let version = (words[1] & 0xFFFF) as u16;
        if version != REC_VERSION {
            return Err(format!(
                "版本 {version} 不受支持（本程序支持 {REC_VERSION}）"
            ));
        }
        let frame_size = words[1] >> 16;
        let n_ch = (words[2] & 0xFFFF) as usize;
        let capacity = words[2] >> 16;
        if n_ch == 0 || n_ch > REC_MAX_CH {
            return Err(format!("通道数 {n_ch} 无效（1–{REC_MAX_CH}）"));
        }
        if frame_size != 8 + 4 * n_ch as u32 {
            return Err(format!("帧长 {frame_size} 与通道数 {n_ch} 不符"));
        }
        if capacity < 2 * OVERWRITE_MARGIN || !capacity.is_power_of_two() {
            return Err(format!("缓冲帧数 {capacity} 无效（需为 2 的幂且 ≥ 16）"));
        }
        let mut channels = Vec::with_capacity(n_ch);
        for i in 0..n_ch {
            let address = u64::from(words[6 + 2 * i]);
            let meta = words[7 + 2 * i];
            let size = (meta >> 8) & 0xFF;
            if !matches!(size, 1 | 2 | 4) {
                return Err(format!("通道 {i} 宽度 {size} 无效"));
            }
            channels.push(RecChannel {
                address,
                type_code: (meta & 0xFF) as u8,
                size,
            });
        }
        Ok(Self {
            frame_size,
            capacity,
            period_us: words[3],
            seq: words[4],
            frames_addr: u64::from(words[5]),
            channels,
        })
    }
}

/// Which frames to read this cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FramePlan {
    pub start_seq: u32,
    pub count: u32,
    /// Frames already overwritten (lost) before this read.
    pub lost: u32,
}

/// Plan the next read from `last_seq` (next frame wanted) up to `seq`.
/// Returns `None` when the counter went backwards (firmware restarted).
pub fn plan_frames(last_seq: u32, seq: u32, capacity: u32) -> Option<FramePlan> {
    let pending = seq.wrapping_sub(last_seq);
    if pending > u32::MAX / 2 {
        return None;
    }
    let readable = capacity.saturating_sub(OVERWRITE_MARGIN);
    if pending <= readable {
        Some(FramePlan {
            start_seq: last_seq,
            count: pending,
            lost: 0,
        })
    } else {
        Some(FramePlan {
            start_seq: seq.wrapping_sub(readable),
            count: readable,
            lost: pending - readable,
        })
    }
}

/// Split `count` frames starting at `start_seq` into at most two contiguous
/// ring segments `(first_index, frames)`.
pub fn ring_segments(start_seq: u32, count: u32, capacity: u32) -> Vec<(u32, u32)> {
    if count == 0 {
        return Vec::new();
    }
    let index = start_seq & (capacity - 1);
    let first = count.min(capacity - index);
    let mut segments = vec![(index, first)];
    if count > first {
        segments.push((0, count - first));
    }
    segments
}

#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub seq: u32,
    pub tick_ms: u32,
    pub values: Vec<u32>,
}

/// Decode consecutive frames; stops at the first frame whose embedded
/// sequence number is not the expected one (overwritten while reading).
/// Returns the good frames and how many trailing frames were rejected.
pub fn decode_frames(words: &[u32], frame_words: usize, start_seq: u32) -> (Vec<Frame>, u32) {
    let total = (words.len() / frame_words.max(1)) as u32;
    let mut frames = Vec::with_capacity(total as usize);
    for (i, chunk) in words.chunks_exact(frame_words).enumerate() {
        let expected = start_seq.wrapping_add(i as u32);
        if chunk[0] != expected {
            return (frames, total - i as u32);
        }
        frames.push(Frame {
            seq: chunk[0],
            tick_ms: chunk[1],
            values: chunk[2..].to_vec(),
        });
    }
    (frames, 0)
}

/// Maps firmware ticks onto host session seconds.
///
/// Anchors the newest frame to the host time of the read, then slews the
/// offset by at most 0.5 ms per second towards the smallest observed latency
/// so the two clocks cannot drift apart over long sessions.
#[derive(Debug, Clone, Default)]
pub struct TickClock {
    anchor: Option<(f64, u32)>,
    correction: f64,
    window_start: f64,
    window_min_error: Option<f64>,
}

impl TickClock {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Host time of `tick` (requires an anchor).
    pub fn time_of(&self, tick: u32) -> f64 {
        let (host, base) = self.anchor.unwrap_or((0.0, tick));
        host + f64::from(tick.wrapping_sub(base) as i32) / 1000.0 + self.correction
    }

    /// Feed the newest tick seen at host time `now`.
    pub fn observe(&mut self, now: f64, newest_tick: u32) {
        if self.anchor.is_none() {
            self.anchor = Some((now, newest_tick));
            self.window_start = now;
            return;
        }
        let error = now - self.time_of(newest_tick);
        self.window_min_error = Some(self.window_min_error.map_or(error, |m| m.min(error)));
        if now - self.window_start >= CLOCK_WINDOW_S {
            if let Some(min_error) = self.window_min_error.take() {
                self.correction += min_error.clamp(-CLOCK_MAX_SLEW_S, CLOCK_MAX_SLEW_S);
            }
            self.window_start = now;
        }
    }
}

/// Values decoded for one stream mapping in one cycle.
pub struct RecOutput {
    pub mapping: usize,
    pub samples: Vec<(f64, [u8; 8])>,
}

/// Worker-side reader state.
#[derive(Default)]
pub struct RecReader {
    base: Option<u64>,
    header: Option<RecHeader>,
    /// Channel index for each stream mapping, when covered.
    pub assignments: Vec<Option<usize>>,
    next_seq: Option<u32>,
    last_tick: Option<u32>,
    clock: TickClock,
    header_retry_at: f64,
    invalid_reason: Option<String>,
    buffer: Vec<u32>,
    // window counters
    frames: u64,
    lost_total: u64,
    restarts: u64,
    tick_gaps: u64,
    read_ms_sum: f64,
    reads: u64,
    backlog_peak: u32,
}

impl RecReader {
    /// Configure the header address from the loaded ELF (None = no recorder).
    pub fn configure(&mut self, base: Option<u64>) {
        let restarts = self.restarts;
        let lost_total = self.lost_total;
        *self = Self {
            base,
            restarts,
            lost_total,
            ..Self::default()
        };
    }

    pub fn is_configured(&self) -> bool {
        self.base.is_some()
    }

    pub fn is_active(&self) -> bool {
        self.header.is_some()
    }

    /// Forget the read position and clock, e.g. when streaming pauses.
    pub fn pause(&mut self) {
        self.next_seq = None;
        self.last_tick = None;
        self.clock.reset();
    }

    /// Re-read the header on the next cycle (e.g. after reflashing).
    pub fn invalidate(&mut self) {
        self.header = None;
        self.assignments.clear();
        self.pause();
        self.header_retry_at = 0.0;
    }

    /// Match channels to stream mappings by address and size.
    pub fn assign(&mut self, mappings: &[(u64, u32, bool)]) {
        let Some(header) = &self.header else {
            self.assignments.clear();
            return;
        };
        self.assignments = mappings
            .iter()
            .map(|&(address, size, stream)| {
                if !stream {
                    return None;
                }
                header
                    .channels
                    .iter()
                    .position(|ch| ch.address == address && ch.size == size)
            })
            .collect();
    }

    /// Load the header when missing. Returns true when a header was (re)loaded,
    /// in which case the caller must refresh assignments and slot coverage.
    pub fn ensure_header(&mut self, core: &mut Core, now: f64) -> Result<bool, String> {
        let Some(base) = self.base else {
            return Ok(false);
        };
        if self.header.is_some() || now < self.header_retry_at {
            return Ok(false);
        }
        self.header_retry_at = now + HEADER_RETRY_S;
        let mut words = vec![0u32; REC_HEADER_WORDS];
        core.read_32(base, &mut words)
            .map_err(|error| format!("读取固件记录头部失败: {error}"))?;
        match RecHeader::parse(&words) {
            Ok(header) => {
                self.header = Some(header);
                self.invalid_reason = None;
                self.pause();
                Ok(true)
            }
            Err(reason) => {
                self.invalid_reason = Some(reason);
                Ok(false)
            }
        }
    }

    /// Read new frames and decode them for the covered mappings.
    pub fn poll(&mut self, core: &mut Core, now: f64) -> Result<Vec<RecOutput>, String> {
        let Some(header) = self.header.clone() else {
            return Ok(Vec::new());
        };
        let started = std::time::Instant::now();
        let base = self.base.unwrap_or_default();
        let seq = core
            .read_word_32(base + SEQ_WORD * 4)
            .map_err(|error| format!("读取固件记录序号失败: {error}"))?;
        let Some(next_seq) = self.next_seq else {
            // Start from "now": older frames have no matching host time.
            self.next_seq = Some(seq);
            self.finish_read(started);
            return Ok(Vec::new());
        };
        let Some(plan) = plan_frames(next_seq, seq, header.capacity) else {
            self.restarts += 1;
            self.invalidate();
            self.finish_read(started);
            return Ok(Vec::new());
        };
        self.lost_total += u64::from(plan.lost);
        self.backlog_peak = self.backlog_peak.max(seq.wrapping_sub(next_seq));

        let frame_words = header.frame_words();
        self.buffer.clear();
        for (index, frames) in ring_segments(plan.start_seq, plan.count, header.capacity) {
            let start = self.buffer.len();
            self.buffer.resize(start + frames as usize * frame_words, 0);
            let address = header.frames_addr + u64::from(index) * u64::from(header.frame_size);
            core.read_32(address, &mut self.buffer[start..])
                .map_err(|error| format!("读取固件记录帧失败: {error}"))?;
        }
        let (frames, rejected) = decode_frames(&self.buffer, frame_words, plan.start_seq);
        self.lost_total += u64::from(rejected);
        // Rejected frames were overwritten during the read: skip past them.
        self.next_seq = Some(plan.start_seq.wrapping_add(plan.count));
        self.frames += frames.len() as u64;
        self.finish_read(started);

        let Some(newest) = frames.last() else {
            return Ok(Vec::new());
        };
        self.clock.observe(now, newest.tick_ms);
        let expected_step = (header.period_us / 1000).max(1);
        for frame in &frames {
            if let Some(previous) = self.last_tick {
                if frame.tick_ms.wrapping_sub(previous) > expected_step * 2 {
                    self.tick_gaps += 1;
                }
            }
            self.last_tick = Some(frame.tick_ms);
        }

        let mut outputs = Vec::new();
        for (mapping, assignment) in self.assignments.iter().enumerate() {
            let Some(channel) = *assignment else {
                continue;
            };
            let size = header.channels[channel].size as usize;
            let samples = frames
                .iter()
                .map(|frame| {
                    let mut value = [0u8; 8];
                    value[..size].copy_from_slice(&frame.values[channel].to_le_bytes()[..size]);
                    (self.clock.time_of(frame.tick_ms), value)
                })
                .collect();
            outputs.push(RecOutput { mapping, samples });
        }
        Ok(outputs)
    }

    fn finish_read(&mut self, started: std::time::Instant) {
        self.read_ms_sum += started.elapsed().as_secs_f64() * 1000.0;
        self.reads += 1;
    }

    /// Build window statistics over `window_s` seconds and start a new window.
    pub fn take_stats(&mut self, window_s: f64, matched: Vec<u64>) -> RecStats {
        let state = match (&self.base, &self.header, &self.invalid_reason) {
            (None, _, _) => RecState::Absent,
            (Some(_), Some(_), _) => RecState::Active,
            (Some(_), None, Some(reason)) => RecState::Invalid(reason.clone()),
            (Some(_), None, None) => RecState::Invalid("等待读取头部".into()),
        };
        let header = self.header.as_ref();
        let channels = header.map_or(0, |h| h.channels.len());
        let assigned: std::collections::HashSet<usize> =
            self.assignments.iter().flatten().copied().collect();
        let stats = RecStats {
            state,
            channels,
            unmatched: channels.saturating_sub(assigned.len()),
            matched,
            period_us: header.map_or(0, |h| h.period_us),
            frames_hz: if window_s > 0.0 {
                self.frames as f64 / window_s
            } else {
                0.0
            },
            lost_total: self.lost_total,
            restarts: self.restarts,
            read_ms: if self.reads > 0 {
                self.read_ms_sum / self.reads as f64
            } else {
                0.0
            },
            backlog_peak: self.backlog_peak,
            capacity: header.map_or(0, |h| h.capacity),
            tick_gaps: self.tick_gaps,
        };
        self.frames = 0;
        self.read_ms_sum = 0.0;
        self.reads = 0;
        self.backlog_peak = 0;
        stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header_words(n_ch: usize, capacity: u32) -> Vec<u32> {
        let mut w = vec![0u32; REC_HEADER_WORDS];
        w[0] = REC_MAGIC;
        w[1] = u32::from(REC_VERSION) | ((8 + 4 * n_ch as u32) << 16);
        w[2] = n_ch as u32 | (capacity << 16);
        w[3] = 1000;
        w[4] = 77;
        w[5] = 0x2000_1000;
        for i in 0..n_ch {
            w[6 + 2 * i] = 0x2000_0000 + 4 * i as u32;
            w[7 + 2 * i] = 7 | (4 << 8);
        }
        w
    }

    #[test]
    fn parses_valid_header() {
        let h = RecHeader::parse(&header_words(3, 256)).unwrap();
        assert_eq!(h.frame_size, 20);
        assert_eq!(h.frame_words(), 5);
        assert_eq!(h.capacity, 256);
        assert_eq!(h.seq, 77);
        assert_eq!(h.frames_addr, 0x2000_1000);
        assert_eq!(h.channels.len(), 3);
        assert_eq!(h.channels[2].address, 0x2000_0008);
        assert_eq!(h.channels[2].size, 4);
    }

    #[test]
    fn rejects_bad_headers_with_reasons() {
        let mut w = header_words(2, 256);
        w[0] = 0;
        assert!(RecHeader::parse(&w).unwrap_err().contains("未初始化"));
        let mut w = header_words(2, 256);
        w[1] = u32::from(REC_VERSION) | (99 << 16);
        assert!(RecHeader::parse(&w).unwrap_err().contains("帧长"));
        let w = header_words(2, 100);
        assert!(RecHeader::parse(&w).unwrap_err().contains("缓冲帧数"));
        let mut w = header_words(2, 256);
        w[7] = 7 | (3 << 8);
        assert!(RecHeader::parse(&w).unwrap_err().contains("宽度"));
        let mut w = header_words(2, 256);
        w[1] = 9 | (16 << 16);
        assert!(RecHeader::parse(&w).unwrap_err().contains("版本"));
    }

    #[test]
    fn plans_normal_overrun_and_restart() {
        assert_eq!(
            plan_frames(10, 15, 256),
            Some(FramePlan {
                start_seq: 10,
                count: 5,
                lost: 0
            })
        );
        assert_eq!(
            plan_frames(0, 300, 256),
            Some(FramePlan {
                start_seq: 52,
                count: 248,
                lost: 52
            })
        );
        // Counter wrap is continuous, not a restart.
        assert_eq!(
            plan_frames(u32::MAX - 1, 3, 256),
            Some(FramePlan {
                start_seq: u32::MAX - 1,
                count: 5,
                lost: 0
            })
        );
        assert_eq!(plan_frames(500, 20, 256), None);
    }

    #[test]
    fn splits_ring_segments_at_wrap() {
        assert_eq!(ring_segments(10, 5, 256), vec![(10, 5)]);
        assert_eq!(ring_segments(254, 5, 256), vec![(254, 2), (0, 3)]);
        assert_eq!(ring_segments(256 + 3, 2, 256), vec![(3, 2)]);
        assert!(ring_segments(7, 0, 256).is_empty());
    }

    #[test]
    fn decodes_frames_and_stops_at_overwritten_one() {
        let words = vec![5, 100, 11, 6, 101, 12, 99, 102, 13];
        let (frames, rejected) = decode_frames(&words, 3, 5);
        assert_eq!(frames.len(), 2);
        assert_eq!(
            frames[1],
            Frame {
                seq: 6,
                tick_ms: 101,
                values: vec![12]
            }
        );
        assert_eq!(rejected, 1);
    }

    #[test]
    fn clock_maps_ticks_and_slews_slowly() {
        let mut clock = TickClock::default();
        clock.observe(10.0, 5000);
        assert!((clock.time_of(5000) - 10.0).abs() < 1e-9);
        assert!((clock.time_of(5250) - 10.25).abs() < 1e-9);
        // Tick wrap keeps ordering.
        let mut wrap = TickClock::default();
        wrap.observe(1.0, u32::MAX);
        assert!((wrap.time_of(1) - 1.002).abs() < 1e-9);
        // Host runs 10 ms ahead: correction moves at most 0.5 ms per window.
        clock.observe(10.6, 5590);
        clock.observe(11.01, 6000);
        assert!((clock.time_of(6000) - 11.0005).abs() < 1e-9);
    }

    #[test]
    fn assigns_channels_by_address_and_size() {
        let mut reader = RecReader::default();
        reader.configure(Some(0x2000_0000));
        reader.header = Some(RecHeader::parse(&header_words(2, 256)).unwrap());
        reader.assign(&[
            (0x2000_0004, 4, true),
            (0x2000_0000, 2, true),
            (0x2000_0000, 4, false),
            (0x2000_0000, 4, true),
        ]);
        assert_eq!(reader.assignments, vec![Some(1), None, None, Some(0)]);
        let stats = reader.take_stats(1.0, vec![]);
        assert_eq!(stats.state, RecState::Active);
        assert_eq!(stats.unmatched, 0);
    }
}
