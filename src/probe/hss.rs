//! J-Link High-Speed Sampling (HSS): block planning, record decoding and the
//! probe-timestamp → host-time mapping. Pure logic, tested without a probe.
//!
//! One HSS record is a little-endian u32 µs timestamp followed by the bytes of
//! every block in start order, without padding.

/// Protocol string that selects the SEGGER DLL backend.
pub const PROTOCOL_JLINK_HSS: &str = "J-Link HSS";
/// Sampling periods offered in the UI, µs.
pub const HSS_PERIOD_CHOICES_US: [u32; 5] = [100, 200, 500, 1000, 2000];
pub const HSS_DEFAULT_PERIOD_US: u32 = 1000;
/// Merge gaps tried in order when the probe rejects the block count.
pub const HSS_GAP_LADDER: [u64; 5] = [0, 16, 64, 256, 1024];
/// Largest merged RAM block, bytes.
const HSS_MAX_BLOCK_BYTES: u64 = 1024;
const TIMESTAMP_BYTES: usize = 4;
const RAM_START: u64 = 0x1000_0000;
const RAM_END: u64 = 0x4000_0000;

fn in_ram(address: u64) -> bool {
    (RAM_START..RAM_END).contains(&address)
}

/// One curve variable to sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HssVar {
    pub mapping: usize, // VarSlotMapping 下标
    pub address: u64,
    pub size: u32, // 字节，按 1..=8 截取
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HssBlock {
    pub address: u64,
    pub bytes: u32,
}

/// Where one variable's bytes sit inside a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HssMember {
    pub mapping: usize,
    pub offset: usize, // 记录内字节偏移，含时间戳
    pub size: usize,   // 1..=8
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HssPlan {
    pub blocks: Vec<HssBlock>,
    pub members: Vec<HssMember>,
    pub record_len: usize, // 每条记录字节数，含时间戳
}

/// Group variables into HSS blocks. RAM variables closer than `max_gap`
/// bytes share a block; peripheral variables only share a block with an
/// identical or enclosing one, so no unrequested register is ever read.
pub fn plan_hss(vars: &[HssVar], max_gap: u64) -> HssPlan {
    let mut order: Vec<(u64, u64, usize)> = vars
        .iter()
        .filter(|var| var.size > 0)
        .map(|var| {
            let size = u64::from(var.size.min(8));
            (var.address, var.address + size, var.mapping)
        })
        .collect();
    order.sort_by_key(|&(start, end, mapping)| (start, std::cmp::Reverse(end), mapping));

    let mut ranges: Vec<(u64, u64)> = Vec::new();
    let mut placed: Vec<(usize, usize, u64, u64)> = Vec::new(); // (block, mapping, start, end)
    for (start, end, mapping) in order {
        let merged = ranges.last_mut().is_some_and(|(bstart, bend)| {
            let contained = start >= *bstart && end <= *bend;
            let ram_merge = in_ram(*bstart)
                && in_ram(start)
                && start <= bend.saturating_add(max_gap)
                && end.max(*bend) - *bstart <= HSS_MAX_BLOCK_BYTES;
            if contained || ram_merge {
                *bend = (*bend).max(end);
                true
            } else {
                false
            }
        });
        if !merged {
            ranges.push((start, end));
        }
        placed.push((ranges.len() - 1, mapping, start, end));
    }

    let mut payload_offsets = Vec::with_capacity(ranges.len());
    let mut offset = TIMESTAMP_BYTES;
    for &(start, end) in &ranges {
        payload_offsets.push(offset);
        offset += (end - start) as usize;
    }
    let mut members: Vec<HssMember> = placed
        .into_iter()
        .map(|(block, mapping, start, end)| HssMember {
            mapping,
            offset: payload_offsets[block] + (start - ranges[block].0) as usize,
            size: (end - start) as usize,
        })
        .collect();
    members.sort_by_key(|member| member.mapping);
    HssPlan {
        blocks: ranges
            .iter()
            .map(|&(start, end)| HssBlock {
                address: start,
                bytes: (end - start) as u32,
            })
            .collect(),
        members,
        record_len: offset,
    }
}

/// Little-endian value of one member, zero-extended to 8 bytes.
pub fn member_value(record: &[u8], member: &HssMember) -> [u8; 8] {
    let mut value = [0u8; 8];
    value[..member.size].copy_from_slice(&record[member.offset..member.offset + member.size]);
    value
}

/// Splits the raw HSS byte stream into records and unwraps timestamps.
#[derive(Debug)]
pub struct HssDecoder {
    record_len: usize,
    carry: Vec<u8>,
    last_raw: Option<u32>,
    high: u64,
}

impl HssDecoder {
    pub fn new(record_len: usize) -> Self {
        Self {
            record_len: record_len.max(TIMESTAMP_BYTES),
            carry: Vec::new(),
            last_raw: None,
            high: 0,
        }
    }

    /// Feed raw bytes; `on_record` gets (timestamp µs, whole record).
    /// An incomplete tail is kept for the next call.
    pub fn feed(&mut self, data: &[u8], mut on_record: impl FnMut(u64, &[u8])) {
        self.carry.extend_from_slice(data);
        let complete = self.carry.len() / self.record_len * self.record_len;
        for record in self.carry[..complete].chunks_exact(self.record_len) {
            let raw = u32::from_le_bytes(record[..4].try_into().expect("4 bytes"));
            if self.last_raw.is_some_and(|last| raw < last) {
                self.high += 1 << 32;
            }
            self.last_raw = Some(raw);
            on_record(self.high | u64::from(raw), record);
        }
        self.carry.drain(..complete);
    }

    #[cfg(test)]
    pub fn pending_bytes(&self) -> usize {
        self.carry.len()
    }
}

/// Gap and loss detection from consecutive timestamps.
#[derive(Debug, Default)]
pub struct HssCadence {
    period_us: Option<u64>, // 观测到的最小间隔
    last: Option<u64>,
    pub gaps: u64, // 间隔超过 1.5 周期的次数
    pub lost: u64, // 按间隔估算的丢点
    pub backwards: u64,
}

impl HssCadence {
    pub fn observe(&mut self, ts: u64) {
        if let Some(last) = self.last {
            if ts <= last {
                self.backwards += 1;
            } else {
                let dt = ts - last;
                let period = self.period_us.map_or(dt, |p| p.min(dt));
                self.period_us = Some(period);
                if dt * 2 > period * 3 {
                    self.gaps += 1;
                    self.lost += ((dt + period / 2) / period).saturating_sub(1);
                }
            }
        }
        self.last = Some(ts);
    }

    pub fn period_us(&self) -> Option<u64> {
        self.period_us
    }
}

/// Maps probe µs timestamps onto the host acquisition clock (seconds).
#[derive(Debug, Default)]
pub struct HssClock {
    anchor: Option<(u64, f64)>,
    last_now: f64,
}

impl HssClock {
    /// Larger disagreement than this re-anchors instead of slewing, s.
    const RESYNC_S: f64 = 0.5;
    /// Maximum correction per second of host time.
    const SLEW: f64 = 0.0005;

    /// Align the newest timestamp of a batch with the host time `now`.
    pub fn observe(&mut self, newest: u64, now: f64) {
        match self.anchor {
            None => self.anchor = Some((newest, now)),
            Some((ts0, host0)) => {
                let error = now - (host0 + (newest as f64 - ts0 as f64) / 1e6);
                if error.abs() > Self::RESYNC_S {
                    self.anchor = Some((newest, now));
                } else {
                    let limit = Self::SLEW * (now - self.last_now).max(0.0);
                    self.anchor = Some((ts0, host0 + error.clamp(-limit, limit)));
                }
            }
        }
        self.last_now = now;
    }

    pub fn time_of(&self, ts: u64) -> Option<f64> {
        self.anchor
            .map(|(ts0, host0)| host0 + (ts as f64 - ts0 as f64) / 1e6)
    }
}

/// Text for a negative `JLINK_HSS_Start` result.
pub fn hss_start_error(code: i32) -> String {
    match code {
        -2 => "探针缓冲区分配失败".to_owned(),
        -3 => "曲线变量太多，探针拒绝".to_owned(),
        -4 => "该目标/探针不支持 HSS".to_owned(),
        code => format!("启动失败（返回 {code}）"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn var(mapping: usize, address: u64, size: u32) -> HssVar {
        HssVar {
            mapping,
            address,
            size,
        }
    }

    #[test]
    fn exact_plan_keeps_each_variable_separate() {
        let plan = plan_hss(&[var(0, 0x2000_0010, 4), var(1, 0x2000_0000, 2)], 0);
        assert_eq!(
            plan.blocks,
            vec![
                HssBlock {
                    address: 0x2000_0000,
                    bytes: 2
                },
                HssBlock {
                    address: 0x2000_0010,
                    bytes: 4
                }
            ]
        );
        assert_eq!(plan.record_len, 4 + 2 + 4);
        assert_eq!(
            plan.members[0],
            HssMember {
                mapping: 0,
                offset: 6,
                size: 4
            }
        );
        assert_eq!(
            plan.members[1],
            HssMember {
                mapping: 1,
                offset: 4,
                size: 2
            }
        );
    }

    #[test]
    fn adjacent_and_gap_merging() {
        let vars = [
            var(0, 0x2000_0000, 4),
            var(1, 0x2000_0004, 4),
            var(2, 0x2000_0020, 2),
        ];
        assert_eq!(plan_hss(&vars, 0).blocks.len(), 2);
        let merged = plan_hss(&vars, 32);
        assert_eq!(merged.blocks.len(), 1);
        assert_eq!(merged.blocks[0].bytes, 0x22);
        assert_eq!(merged.members[2].offset, 4 + 0x20);
    }

    #[test]
    fn peripherals_are_never_bridged_but_duplicates_share() {
        let vars = [
            var(0, 0x4001_0000, 4),
            var(1, 0x4001_0004, 4),
            var(2, 0x4001_0000, 2),
        ];
        let plan = plan_hss(&vars, 1024);
        assert_eq!(plan.blocks.len(), 2);
        assert_eq!(plan.members[2].offset, plan.members[0].offset);
    }

    #[test]
    fn overlapping_and_oversize_variables() {
        let plan = plan_hss(&[var(0, 0x2000_0000, 8), var(1, 0x2000_0004, 16)], 0);
        assert_eq!(
            plan.blocks,
            vec![HssBlock {
                address: 0x2000_0000,
                bytes: 12
            }]
        );
        assert_eq!(
            plan.members[1],
            HssMember {
                mapping: 1,
                offset: 8,
                size: 8
            }
        );
        let capped = plan_hss(&[var(0, 0x2000_0000, 4), var(1, 0x2000_0800, 4)], 4096);
        assert_eq!(capped.blocks.len(), 2, "blocks stay under the size cap");
    }

    #[test]
    fn decoder_handles_split_records_and_wrap() {
        let mut stream = Vec::new();
        for (ts, value) in [(0xFFFF_FF00u32, 1u16), (0x0000_0100, 2), (0x0000_0200, 3)] {
            stream.extend_from_slice(&ts.to_le_bytes());
            stream.extend_from_slice(&value.to_le_bytes());
        }
        let mut decoder = HssDecoder::new(6);
        let mut out = Vec::new();
        decoder.feed(&stream[..8], |ts, rec| out.push((ts, rec[4])));
        assert_eq!(out.len(), 1);
        assert_eq!(decoder.pending_bytes(), 2);
        decoder.feed(&stream[8..], |ts, rec| out.push((ts, rec[4])));
        assert_eq!(
            out,
            vec![(0xFFFF_FF00, 1), (0x1_0000_0100, 2), (0x1_0000_0200, 3)]
        );
        let member = HssMember {
            mapping: 0,
            offset: 4,
            size: 2,
        };
        assert_eq!(
            member_value(&stream[12..18], &member),
            [3, 0, 0, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn cadence_counts_gaps_and_lost_samples() {
        let mut cadence = HssCadence::default();
        for ts in [0, 1000, 2000, 5000, 6000, 6000] {
            cadence.observe(ts);
        }
        assert_eq!(cadence.period_us(), Some(1000));
        assert_eq!(cadence.gaps, 1);
        assert_eq!(cadence.lost, 2);
        assert_eq!(cadence.backwards, 1);
    }

    #[test]
    fn clock_anchors_slews_and_resyncs() {
        let mut clock = HssClock::default();
        assert_eq!(clock.time_of(0), None);
        clock.observe(1_000_000, 10.0);
        assert!((clock.time_of(500_000).unwrap() - 9.5).abs() < 1e-9);
        // Host is 10 ms ahead after 1.01 s: corrected by at most 0.5 ms/s.
        clock.observe(2_000_000, 11.010);
        assert!((clock.time_of(2_000_000).unwrap() - 11.000505).abs() < 1e-9);
        clock.observe(3_000_000, 20.0);
        assert!((clock.time_of(3_000_000).unwrap() - 20.0).abs() < 1e-9);
    }
}
