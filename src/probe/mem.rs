//! Target memory access shared by the probe-rs core and the J-Link DLL backend.

use probe_rs::{Core, MemoryInterface};

pub trait TargetMem {
    /// Read consecutive 32-bit words starting at a word-aligned address.
    fn read_words(&mut self, address: u64, out: &mut [u32]) -> Result<(), String>;
    /// Read one 1/2/4/8-byte little-endian value.
    fn read_scalar(&mut self, address: u64, size: u32) -> Result<u64, String>;
    /// Write one 1/2/4/8-byte little-endian value.
    fn write_scalar(&mut self, address: u64, size: u32, value: u64) -> Result<(), String>;
}

impl TargetMem for Core<'_> {
    fn read_words(&mut self, address: u64, out: &mut [u32]) -> Result<(), String> {
        self.read_32(address, out)
            .map_err(|error| error.to_string())
    }

    fn read_scalar(&mut self, address: u64, size: u32) -> Result<u64, String> {
        match size {
            1 => self.read_word_8(address).map(u64::from),
            2 => self.read_word_16(address).map(u64::from),
            4 => self.read_word_32(address).map(u64::from),
            8 => self.read_word_64(address),
            _ => return Err(format!("不支持 {size} 字节读取")),
        }
        .map_err(|error| error.to_string())
    }

    fn write_scalar(&mut self, address: u64, size: u32, value: u64) -> Result<(), String> {
        match size {
            1 => self.write_word_8(address, value as u8),
            2 => self.write_word_16(address, value as u16),
            4 => self.write_word_32(address, value as u32),
            8 => self.write_word_64(address, value),
            _ => return Err(format!("不支持 {size} 字节写入")),
        }
        .map_err(|error| error.to_string())
    }
}
