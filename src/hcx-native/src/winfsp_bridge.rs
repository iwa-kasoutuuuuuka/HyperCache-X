//! Zero-dependency dynamic WinFsp runtime loader foundation (Windows x64).
//! Probes `winfsp-x64.dll` via `LoadLibraryW` / `GetProcAddress` and retrieves `FspVersion`.

use std::ffi::c_void;

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
    fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *mut c_void;
}

#[cfg(windows)]
type FspVersionFn = unsafe extern "C" fn(p_version: *mut u32) -> i32;

/// Dynamically loads `winfsp-x64.dll` from `dll_path` (or default search path if empty)
/// and returns `(major, minor)` from `FspVersion`, or `None` if unavailable.
#[cfg(windows)]
pub fn probe_winfsp_version(dll_path: Option<&str>) -> Option<(u16, u16)> {
    let target = match dll_path {
        Some(p) if !p.is_empty() => p,
        _ => "winfsp-x64.dll",
    };
    let mut wide: Vec<u16> = target.encode_utf16().collect();
    wide.push(0);

    unsafe {
        let module = LoadLibraryW(wide.as_ptr());
        if module.is_null() {
            return None;
        }
        let proc = GetProcAddress(module, b"FspVersion\0".as_ptr());
        let result = if !proc.is_null() {
            let fsp_version: FspVersionFn = std::mem::transmute(proc);
            let mut ver: u32 = 0;
            let status = fsp_version(&mut ver as *mut u32);
            if status == 0 {
                // WinFsp encodes version as (Major << 16) | Minor
                Some(((ver >> 16) as u16, (ver & 0xFFFF) as u16))
            } else {
                None
            }
        } else {
            None
        };
        FreeLibrary(module);
        result
    }
}

#[cfg(not(windows))]
pub fn probe_winfsp_version(_dll_path: Option<&str>) -> Option<(u16, u16)> {
    None
}
