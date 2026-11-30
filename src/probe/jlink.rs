//! SEGGER J-Link DLL backend, loaded at run time from the user's J-Link
//! installation (nothing is bundled or linked at build time).
//!
//! The DLL is not thread-safe: every call is made from the probe worker thread.

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::hss::HssBlock;
use super::mem::TargetMem;

/// Environment variable that overrides the DLL search.
pub const JLINK_DLL_ENV: &str = "MEMRW3_JLINK_DLL";
const TIF_SWD: i32 = 1;
const HSS_FLAG_TIMESTAMP_US: i32 = 1;

#[repr(C)]
struct HssDesc {
    addr: u32,
    num_bytes: u32,
    flags: u32, // SBZ
    dummy: u32, // SBZ
}

struct Dll {
    path: PathBuf,
    open: unsafe extern "C" fn() -> *const c_char,
    close: unsafe extern "C" fn(),
    exec: unsafe extern "C" fn(*const c_char, *mut c_char, i32) -> i32,
    select_sn: unsafe extern "C" fn(u32) -> i32,
    tif_select: unsafe extern "C" fn(i32) -> i32,
    set_speed: unsafe extern "C" fn(u32),
    connect: unsafe extern "C" fn() -> i32,
    read_mem: unsafe extern "C" fn(u32, u32, *mut c_void, u32) -> i32,
    write_mem: unsafe extern "C" fn(u32, u32, *const c_void, u32) -> i32,
    get_sn: unsafe extern "C" fn() -> i32,
    get_fw: unsafe extern "C" fn(*mut c_char, i32),
    hss_start: unsafe extern "C" fn(*const HssDesc, i32, i32, i32) -> i32,
    hss_stop: unsafe extern "C" fn() -> i32,
    hss_read: unsafe extern "C" fn(*mut c_void, u32) -> i32,
}

static DLL: OnceLock<Result<Dll, String>> = OnceLock::new();

fn dll() -> Result<&'static Dll, String> {
    DLL.get_or_init(load_dll).as_ref().map_err(Clone::clone)
}

/// Sort key of a SEGGER install folder such as `JLink_V976` or `JLink_V812a`.
pub fn jlink_version_key(name: &str) -> Option<(u32, String)> {
    let rest = name.strip_prefix("JLink_V")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let number = digits.parse().ok()?;
    Some((number, rest[digits.len()..].to_ascii_lowercase()))
}

/// Candidate DLL paths, best first.
fn dll_candidates() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(path) = std::env::var_os(JLINK_DLL_ENV) {
        paths.push(PathBuf::from(path));
    }
    for root in ["ProgramFiles", "ProgramW6432"] {
        let Some(root) = std::env::var_os(root) else {
            continue;
        };
        let segger = Path::new(&root).join("SEGGER");
        let mut found: Vec<((u32, String), PathBuf)> = std::fs::read_dir(&segger)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                let key = jlink_version_key(&name)
                    .or_else(|| (name == "JLink").then(|| (0, String::new())))?;
                Some((key, entry.path().join("JLink_x64.dll")))
            })
            .collect();
        found.sort_by(|a, b| b.0.cmp(&a.0));
        paths.extend(found.into_iter().map(|(_, path)| path));
    }
    paths.dedup();
    paths
}

#[cfg(windows)]
fn load_dll() -> Result<Dll, String> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
    }
    const LOAD_WITH_ALTERED_SEARCH_PATH: u32 = 0x8;

    let candidates = dll_candidates();
    let path = candidates
        .iter()
        .find(|path| path.is_file())
        .ok_or_else(|| {
            format!(
                "找不到 JLink_x64.dll：请安装 SEGGER J-Link 软件，或用环境变量 {JLINK_DLL_ENV} 指定 DLL 路径"
            )
        })?
        .clone();
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: `wide` is a NUL-terminated path; the module is never freed, so
    // every function pointer below stays valid for the process lifetime.
    let module = unsafe {
        LoadLibraryExW(
            wide.as_ptr(),
            std::ptr::null_mut(),
            LOAD_WITH_ALTERED_SEARCH_PATH,
        )
    };
    if module.is_null() {
        return Err(format!("加载 {} 失败", path.display()));
    }
    macro_rules! sym {
        ($name:literal) => {{
            // SAFETY: the symbol has the C signature declared in `Dll`
            // (SEGGER J-Link SDK); a missing export is reported, not called.
            let pointer = unsafe { GetProcAddress(module, concat!($name, "\0").as_ptr()) };
            if pointer.is_null() {
                return Err(format!(
                    "{} 缺少导出函数 {}，请更新 J-Link 软件",
                    path.display(),
                    $name
                ));
            }
            unsafe { std::mem::transmute::<*mut c_void, _>(pointer) }
        }};
    }
    Ok(Dll {
        open: sym!("JLINKARM_Open"),
        close: sym!("JLINKARM_Close"),
        exec: sym!("JLINKARM_ExecCommand"),
        select_sn: sym!("JLINKARM_EMU_SelectByUSBSN"),
        tif_select: sym!("JLINKARM_TIF_Select"),
        set_speed: sym!("JLINKARM_SetSpeed"),
        connect: sym!("JLINKARM_Connect"),
        read_mem: sym!("JLINKARM_ReadMemEx"),
        write_mem: sym!("JLINKARM_WriteMemEx"),
        get_sn: sym!("JLINKARM_GetSN"),
        get_fw: sym!("JLINKARM_GetFirmwareString"),
        hss_start: sym!("JLINK_HSS_Start"),
        hss_stop: sym!("JLINK_HSS_Stop"),
        hss_read: sym!("JLINK_HSS_Read"),
        path,
    })
}

#[cfg(not(windows))]
fn load_dll() -> Result<Dll, String> {
    let _ = dll_candidates;
    Err("J-Link 高速模式目前只支持 Windows".to_owned())
}

/// Device names to try for `Device = …`: as given, then without the
/// probe-rs package suffix (`STM32H723VGTx` → `STM32H723VG`).
pub fn device_candidates(chip: &str) -> Vec<String> {
    let mut names = vec![chip.to_owned()];
    let bytes = chip.as_bytes();
    if bytes.len() > 4
        && bytes[bytes.len() - 1] == b'x'
        && bytes[bytes.len() - 2].is_ascii_uppercase()
    {
        names.push(chip[..chip.len() - 2].to_owned());
    }
    names
}

/// Serial number from a probe id `"<identifier>,SN:<serial>"`; `None` means
/// "first J-Link". Ids of other probe types are rejected.
pub fn jlink_serial(selected: Option<&str>) -> Result<Option<u32>, String> {
    let Some(id) = selected else {
        return Ok(None);
    };
    let (identifier, serial) = id.split_once(",SN:").unwrap_or((id, ""));
    if !identifier.to_ascii_lowercase().contains("j-link") {
        return Err(format!("高速模式需要 J-Link，当前选择的是 {identifier}"));
    }
    match serial.trim().parse::<u32>() {
        Ok(sn) => Ok(Some(sn)),
        Err(_) => Ok(None),
    }
}

fn addr32(address: u64) -> Result<u32, String> {
    u32::try_from(address).map_err(|_| format!("地址 {address:#x} 超出 32 位"))
}

/// An open J-Link connected to the target.
pub struct JLink {
    dll: &'static Dll,
    hss_running: bool,
    pub info: String, // 探针序列号与固件，连接后显示
}

impl JLink {
    pub fn connect(serial: Option<u32>, chip: &str, speed_khz: u32) -> Result<Self, String> {
        let dll = dll()?;
        // SAFETY (all calls below): C functions of the SEGGER DLL with the
        // signatures in `Dll`; string arguments are NUL-terminated and output
        // buffers are sized as passed.
        if let Some(sn) = serial {
            if unsafe { (dll.select_sn)(sn) } < 0 {
                return Err(format!("找不到序列号 {sn} 的 J-Link"));
            }
        }
        let error = unsafe { (dll.open)() };
        if !error.is_null() {
            let text = unsafe { CStr::from_ptr(error) }
                .to_string_lossy()
                .into_owned();
            return Err(format!("打开 J-Link 失败: {text}"));
        }
        let mut link = Self {
            dll,
            hss_running: false,
            info: String::new(),
        };
        // Suppress dialogs; never update probe firmware from here.
        for command in [
            "SetBatchMode = 1",
            "DisableAutoUpdateFW",
            "SuppressInfoUpdateFW",
        ] {
            let _ = link.exec(command);
        }
        let mut device_errors = Vec::new();
        let mut device_ok = false;
        for name in device_candidates(chip) {
            match link.exec(&format!("Device = {name}")) {
                Ok(()) => {
                    device_ok = true;
                    break;
                }
                Err(error) => device_errors.push(format!("{name}: {error}")),
            }
        }
        if !device_ok {
            return Err(format!(
                "J-Link 不认识芯片型号（{}）",
                device_errors.join("；")
            ));
        }
        if unsafe { (dll.tif_select)(TIF_SWD) } != 0 {
            return Err("J-Link 选择 SWD 接口失败".to_owned());
        }
        unsafe { (dll.set_speed)(speed_khz.max(1)) };
        let code = unsafe { (dll.connect)() };
        if code < 0 {
            return Err(format!(
                "J-Link 连接目标失败（返回 {code}），检查供电、接线和芯片型号"
            ));
        }
        let mut firmware = [0 as c_char; 256];
        unsafe { (dll.get_fw)(firmware.as_mut_ptr(), firmware.len() as i32) };
        let firmware = unsafe { CStr::from_ptr(firmware.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        link.info = format!(
            "J-Link SN {} · {} · {}",
            unsafe { (dll.get_sn)() },
            firmware.trim(),
            dll.path.display()
        );
        Ok(link)
    }

    fn exec(&mut self, command: &str) -> Result<(), String> {
        let command = CString::new(command).map_err(|error| error.to_string())?;
        let mut out = [0 as c_char; 256];
        unsafe { (self.dll.exec)(command.as_ptr(), out.as_mut_ptr(), out.len() as i32) };
        let text = unsafe { CStr::from_ptr(out.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        if text.trim().is_empty() {
            Ok(())
        } else {
            Err(text.trim().to_owned())
        }
    }

    fn read_bytes(&mut self, address: u64, out: &mut [u8]) -> Result<(), String> {
        let address = addr32(address)?;
        let code =
            unsafe { (self.dll.read_mem)(address, out.len() as u32, out.as_mut_ptr().cast(), 0) };
        if code < 0 {
            Err(format!("读取 {address:#010x} 失败（J-Link 返回 {code}）"))
        } else {
            Ok(())
        }
    }

    /// Start sampling `blocks` every `period_us`; `Err` carries the DLL code.
    pub fn hss_start(&mut self, blocks: &[HssBlock], period_us: u32) -> Result<(), i32> {
        self.hss_stop();
        let mut descs = Vec::with_capacity(blocks.len());
        for block in blocks {
            descs.push(HssDesc {
                addr: u32::try_from(block.address).map_err(|_| -1)?,
                num_bytes: block.bytes,
                flags: 0,
                dummy: 0,
            });
        }
        let code = unsafe {
            (self.dll.hss_start)(
                descs.as_ptr(),
                descs.len() as i32,
                period_us as i32,
                HSS_FLAG_TIMESTAMP_US,
            )
        };
        if code < 0 {
            return Err(code);
        }
        self.hss_running = true;
        Ok(())
    }

    /// Bytes copied into `buf`; 0 when nothing is pending.
    pub fn hss_read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        let code = unsafe { (self.dll.hss_read)(buf.as_mut_ptr().cast(), buf.len() as u32) };
        usize::try_from(code)
            .map(|count| count.min(buf.len()))
            .map_err(|_| format!("HSS 读取失败（返回 {code}）"))
    }

    pub fn hss_stop(&mut self) {
        if self.hss_running {
            unsafe { (self.dll.hss_stop)() };
            self.hss_running = false;
        }
    }
}

impl Drop for JLink {
    fn drop(&mut self) {
        self.hss_stop();
        unsafe { (self.dll.close)() };
    }
}

impl TargetMem for JLink {
    fn read_words(&mut self, address: u64, out: &mut [u32]) -> Result<(), String> {
        let mut bytes = vec![0u8; out.len() * 4];
        self.read_bytes(address, &mut bytes)?;
        for (word, chunk) in out.iter_mut().zip(bytes.chunks_exact(4)) {
            *word = u32::from_le_bytes(chunk.try_into().expect("4 bytes"));
        }
        Ok(())
    }

    fn read_scalar(&mut self, address: u64, size: u32) -> Result<u64, String> {
        if ![1, 2, 4, 8].contains(&size) {
            return Err(format!("不支持 {size} 字节读取"));
        }
        let mut bytes = [0u8; 8];
        self.read_bytes(address, &mut bytes[..size as usize])?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn write_scalar(&mut self, address: u64, size: u32, value: u64) -> Result<(), String> {
        if ![1, 2, 4, 8].contains(&size) {
            return Err(format!("不支持 {size} 字节写入"));
        }
        let address32 = addr32(address)?;
        let bytes = value.to_le_bytes();
        let code = unsafe { (self.dll.write_mem)(address32, size, bytes.as_ptr().cast(), 0) };
        if code < 0 {
            Err(format!("写入 {address:#010x} 失败（J-Link 返回 {code}）"))
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Loads the installed DLL and resolves every export; never opens a probe.
    #[test]
    #[ignore = "needs SEGGER J-Link software installed"]
    fn loads_installed_dll_and_resolves_exports() {
        let dll = dll().expect("J-Link DLL");
        assert!(dll.path.is_file());
    }

    #[test]
    fn orders_install_folders_by_version() {
        assert_eq!(jlink_version_key("JLink_V976"), Some((976, String::new())));
        assert_eq!(jlink_version_key("JLink_V812a"), Some((812, "a".into())));
        assert!(jlink_version_key("JLink_V976") > jlink_version_key("JLink_V812a"));
        assert_eq!(jlink_version_key("Ozone"), None);
    }

    #[test]
    fn strips_probe_rs_package_suffix() {
        assert_eq!(
            device_candidates("STM32H723VGTx"),
            vec!["STM32H723VGTx", "STM32H723VG"]
        );
        assert_eq!(device_candidates("STM32F407IG"), vec!["STM32F407IG"]);
    }

    #[test]
    fn parses_selected_jlink_serial() {
        assert_eq!(jlink_serial(None), Ok(None));
        assert_eq!(
            jlink_serial(Some("J-Link,SN:000601012345")),
            Ok(Some(601012345))
        );
        assert_eq!(jlink_serial(Some("J-Link,SN:N/A")), Ok(None));
        assert!(jlink_serial(Some("CMSIS-DAP v2,SN:ABC")).is_err());
    }
}
