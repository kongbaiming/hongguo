//! Windows DPAPI 封装（当前用户作用域，禁止交互提示）。
//!
//! 同时服务于登录会话 `account-session.dpapi` 与账号设备上下文 `account-device.dpapi`。

/// DPAPI 加密（`CryptProtectData`，`CRYPTPROTECT_UI_FORBIDDEN`）。
pub(crate) fn protect(data: &[u8]) -> Option<Vec<u8>> {
    inner::run(data, false)
}

/// DPAPI 解密（`CryptUnprotectData`，`CRYPTPROTECT_UI_FORBIDDEN`）。
pub(crate) fn unprotect(data: &[u8]) -> Option<Vec<u8>> {
    inner::run(data, true)
}

#[cfg(windows)]
mod inner {
    use std::ffi::c_void;

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            data_in: *const DataBlob,
            description: *const u16,
            entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            data_in: *const DataBlob,
            description: *mut *mut u16,
            entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
    }

    pub(super) fn run(data: &[u8], decrypt: bool) -> Option<Vec<u8>> {
        if data.is_empty() || data.len() > u32::MAX as usize {
            return None;
        }
        let input = DataBlob { cb_data: data.len() as u32, pb_data: data.as_ptr() as *mut u8 };
        let mut output = DataBlob { cb_data: 0, pb_data: std::ptr::null_mut() };
        let ok = unsafe {
            if decrypt {
                CryptUnprotectData(
                    &input,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            } else {
                CryptProtectData(
                    &input,
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut output,
                )
            }
        };
        if ok == 0 || output.pb_data.is_null() {
            return None;
        }
        let result = unsafe {
            let slice = std::slice::from_raw_parts(output.pb_data, output.cb_data as usize);
            let out = slice.to_vec();
            LocalFree(output.pb_data as *mut c_void);
            out
        };
        Some(result)
    }
}

#[cfg(not(windows))]
mod inner {
    pub(super) fn run(_data: &[u8], _decrypt: bool) -> Option<Vec<u8>> {
        None
    }
}
