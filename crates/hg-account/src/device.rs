//! 账号设备初始化（对照旧 `phone_account_device.py`）。
//!
//! 一次性注册流程：
//! - 已有 `account-device.dpapi` 时直接复用；
//! - 仅在用户显式触发登录动作且尚无设备上下文时发起一次
//!   `device_register` 请求，响应经 TTEncrypt 解密/JSON 解析得到 `device_id`/`iid`；
//! - 通过独占锁、`.attempt.json` 持久标记与 `.registration.pending` 防止超时/崩溃后的重复注册；
//! - 设备状态使用 Windows DPAPI 加密保存，明文不落盘、日志不输出设备标识或 token。

use crate::sign;
use crate::tt_encrypt;
use crate::net::{self, BodyError};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use rand::rngs::OsRng;
use rand::RngCore;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DEVICE_FILE: &str = "account-device.dpapi";
pub const REGISTER_URL: &str = "https://log.snssdk.com/service/2/device_register/";
pub const MAX_RESPONSE: usize = 2 * 1024 * 1024;
pub const VERSION_CODE: u64 = 73932;
pub const VERSION_NAME: &str = "7.3.9.32";
pub const USER_AGENT: &str = "com.phoenix.read/73932 (Linux; U; Android 14; zh_CN; Xiaomi 14; Build/UKQ1.230804.001; Cronet/TTNetVersion:8d40f833 QuicVersion:462f352c 2026-08-31)";
const MAX_STORED: u64 = 128 * 1024;
const COOKIE_NAMES: [&str; 4] = ["odin_tt", "ttreq", "store-region", "store-region-src"];

/// 固定错误的设备注册错误（不含任何凭据/响应内容）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceError {
    code: &'static str,
}

impl DeviceError {
    pub(crate) fn new(code: &'static str) -> Self {
        Self { code }
    }

    /// 旧协议错误码（用于测试与日志，不含凭据）。
    pub fn code(&self) -> &'static str {
        self.code
    }

    /// 面向用户的中文提示（固定文案）。
    pub fn message(&self) -> &'static str {
        match self.code {
            "registration-preflight-failed" => {
                "本机账号组件或加密准备失败，尚未发起设备注册或短信请求。请检查本机环境后再获取验证码，无需删除用户数据。"
            }
            "previous-registration-needs-review" => {
                "此前的设备注册结果需要核对，本次未重复注册，也未发送验证码。请稍后重试。"
            }
            "registration-retry-cooldown" => {
                "设备准备尚未成功，请稍等一分钟后重新获取验证码。本次未发送短信。"
            }
            "registration-in-progress" => "设备正在准备，请稍候再试。本次未重复注册或发送短信。",
            "registration-http-rejected" | "device-not-issued" | "invalid-registration-response"
            | "response-too-large" => "设备注册未返回有效结果，未发送验证码，请勿连续重试。",
            "registration-incomplete" => "设备注册尚未完成或结果尚未确认，未发送验证码，请勿连续重试。",
            "stored-device-invalid" => "本机账号设备资料不可用，请稍后重试。",
            "device-state-protection-failed" => "设备资料加密保存失败，未发送验证码，请稍后重试。",
            _ => "账号设备准备未完成，未发送验证码，请勿连续重试。",
        }
    }
}

impl std::fmt::Display for DeviceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for DeviceError {}

fn err(code: &'static str) -> DeviceError {
    DeviceError::new(code)
}

/// 注册初始化结果（与旧协议字段一致）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InitOutcome {
    pub initialized: bool,
    pub reused: bool,
    pub authenticated: bool,
}

/// 注册时使用的随机量（生产环境随机生成；测试可注入固定值）。
#[derive(Clone)]
pub struct RegistrationRandom {
    pub cdid: String,
    pub clientudid: String,
    pub openudid: String,
    pub req_id: String,
    pub key_seed: [u8; 32],
}

impl RegistrationRandom {
    pub fn random() -> Self {
        let mut openudid_bytes = [0u8; 8];
        let mut key_seed = [0u8; 32];
        let mut rng = OsRng;
        rng.fill_bytes(&mut openudid_bytes);
        rng.fill_bytes(&mut key_seed);
        Self {
            cdid: uuid::Uuid::new_v4().to_string(),
            clientudid: uuid::Uuid::new_v4().to_string(),
            openudid: hex::encode(openudid_bytes),
            req_id: uuid::Uuid::new_v4().to_string(),
            key_seed,
        }
    }
}

/// 一次已准备好的设备注册请求。
pub(crate) struct PreparedRegistration {
    pub url: String,
    pub body: Vec<u8>,
    pub headers: BTreeMap<String, String>,
    pub params: BTreeMap<String, String>,
}

fn now_parts() -> (f64, u64) {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs_f64(), d.as_millis() as u64),
        Err(_) => (0.0, 0),
    }
}

fn py_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|v| v != 0.0).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn truthy_or<'a>(first: Option<&'a Value>, second: Option<&'a Value>) -> Option<&'a Value> {
    if py_truthy(first) {
        first
    } else if py_truthy(second) {
        second
    } else {
        first.or(second)
    }
}

/// 设备/账号标识规则：字符串或整数（非 bool），纯 ASCII 数字 5..=30 位且大于 0。
pub(crate) fn valid_id(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => {
            let b = s.as_bytes();
            if (5..=30).contains(&b.len()) && b.iter().all(|c| c.is_ascii_digit()) && b.iter().any(|c| *c != b'0') {
                Some(s.clone())
            } else {
                None
            }
        }
        Value::Number(n) => {
            if n.is_f64() {
                return None;
            }
            let positive = if let Some(u) = n.as_u64() {
                u > 0
            } else if let Some(i) = n.as_i64() {
                i > 0
            } else {
                return None;
            };
            if !positive {
                return None;
            }
            let s = n.to_string();
            let b = s.as_bytes();
            if (5..=30).contains(&b.len()) && b.iter().all(|c| c.is_ascii_digit()) {
                Some(s)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// 构造设备注册请求（时间单位与身份字段保持一致）。
pub(crate) fn prepare_registration_with(
    now_ms: u64,
    rnd: &RegistrationRandom,
) -> Result<PreparedRegistration, DeviceError> {
    let ms = now_ms;
    let seconds = ms / 1000;
    if seconds > u32::MAX as u64 {
        return Err(err("registration-preflight-failed"));
    }
    let mut params: BTreeMap<String, String> = BTreeMap::new();
    let mut insert = |k: &str, v: &str| {
        params.insert(k.to_string(), v.to_string());
    };
    insert("aid", "8662");
    insert("app_name", "novelread");
    insert("channel", "xiaomi_8662_64");
    insert("version_code", &VERSION_CODE.to_string());
    insert("version_name", VERSION_NAME);
    insert("manifest_version_code", &VERSION_CODE.to_string());
    insert("update_version_code", &VERSION_CODE.to_string());
    insert("device_platform", "android");
    insert("os", "android");
    insert("ssmix", "a");
    insert("device_type", "23127PN0CC");
    insert("device_brand", "xiaomi");
    insert("os_api", "34");
    insert("os_version", "14");
    insert("resolution", "1200*2670");
    insert("dpi", "460");
    insert("ac", "wifi");
    insert("language", "zh");
    insert("openudid", &rnd.openudid);
    insert("cdid", &rnd.cdid);
    insert("tt_data", "a");
    insert("_rticket", &ms.to_string());
    insert("ts", &seconds.to_string());
    insert("package", "com.phoenix.read");
    insert("first_launch_timestamp", &seconds.to_string());
    insert("last_deeplink_update_version_code", "0");
    insert("cpu_support64", "true");
    insert("host_abi", "arm64-v8a");
    insert("is_guest_mode", "0");
    insert("app_type", "normal");
    insert("minor_status", "0");
    insert("appTheme", "light");
    insert("is_preinstall", "0");
    insert("need_personal_recommend", "1");
    insert("is_android_pad", "0");
    insert("is_android_fold", "0");
    insert("md", "0");
    insert("cronet_version", "8d40f833_2026-03-03");
    insert("ttnet_version", "4.2.243.31-douyin");
    insert("use_store_region_cookie", "1");

    let header = json!({
        "access": "wifi",
        "aid": 8662,
        "app_version": VERSION_NAME,
        "app_version_minor": "",
        "apk_first_install_time": ms,
        "cdid": rnd.cdid,
        "channel": "xiaomi_8662_64",
        "clientudid": rnd.clientudid,
        "cpu_abi": "arm64-v8a",
        "density_dpi": 460,
        "device_brand": "xiaomi",
        "device_category": "phone",
        "device_manufacturer": "Xiaomi",
        "device_model": "Xiaomi 14",
        "device_platform": "android",
        "display_density": "xxhdpi",
        "display_name": "红果短剧",
        "git_hash": "fe95b95",
        "guest_mode": 0,
        "ipv6_list": [],
        "is_system_app": 0,
        "language": "zh",
        "manifest_version_code": VERSION_CODE,
        "not_request_sender": 0,
        "oaid_may_support": true,
        "openudid": rnd.openudid,
        "os": "Android",
        "os_api": 34,
        "os_version": "14",
        "package": "com.phoenix.read",
        "region": "CN",
        "release_build": "UKQ1.230804.001_1701234567",
        "req_id": rnd.req_id,
        "resolution": "2670x1200",
        "rom": "hyperos",
        "rom_version": "OS1.0.32.0.UNCCNXM",
        "sdk_flavor": "china",
        "sdk_target_version": 29,
        "sdk_version": "3.7.3-rc.116-douyin",
        "sig_hash": "aea615ab910015038f73c47e45d21466",
        "sim_serial_number": [],
        "timezone": 8,
        "tz_name": "Asia/Shanghai",
        "tz_offset": 28800,
        "update_version_code": VERSION_CODE,
        "version_code": VERSION_CODE,
        "custom": {
            "is_android_fold": 0,
            "filter_warn": 0,
            "is_android_pad": 0,
            "client_ipv4": "0.0.0.0",
            "web_ua": "Mozilla/5.0 (Linux; Android 14; Xiaomi 14 Build/UKQ1.230804.001; wv) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/120.0.0.0 Mobile Safari/537.36",
        },
    });
    let payload = json!({
        "magic_tag": "ss_app_log",
        "header": header,
        "_gen_time": ms,
    });
    let payload_bytes = serde_json::to_vec(&payload).map_err(|_| err("registration-preflight-failed"))?;
    let body = tt_encrypt::encrypt_with_key_seed(&payload_bytes, &rnd.key_seed)
        .map_err(|_| err("registration-preflight-failed"))?;
    let stub = {
        let mut s = hex::encode(sign::md5_bytes(&body));
        s.make_ascii_uppercase();
        s
    };
    let mut headers = BTreeMap::new();
    let mut h = |k: &str, v: &str| {
        headers.insert(k.to_string(), v.to_string());
    };
    h("Content-Type", "application/octet-stream;tt-data=a");
    h("Content-Encoding", "gzip");
    h("Accept-Encoding", "gzip");
    h("User-Agent", USER_AGENT);
    h("Accept", "application/json; charset=utf-8,application/x-protobuf");
    h("X-SS-STUB", &stub);
    h("X-SS-DP", "8662");
    h("X-SS-REQ-TICKET", &ms.to_string());
    h("X-Khronos", &seconds.to_string());
    h("X-Argus", &B64.encode((seconds as u32).to_le_bytes()));
    h("X-TT-Request-Tag", "t=0;n=1");
    h("Log-Encode-Type", "gzip");
    h("Passport-SDK-Version", "60755");
    h("Passport-SDK-Settings", "device_transfer_s_0,device_transfer_ab_1");
    h("Sdk-Version", "2");
    h("lc", "102");
    h("X-TT-Store-Region", "cn");
    h("X-TT-Store-Region-Src", "did");
    h("X-VC-Bdturing-SDK-Version", "4.0.3.cn");
    let url = format!("{REGISTER_URL}?{}", sign::urlencode_sorted(&params));
    Ok(PreparedRegistration { url, body, headers, params })
}

/// 解析设备注册响应（支持 TTEncrypt 密文或明文 JSON）。
pub(crate) fn parse_identity(payload: &[u8]) -> Result<Identity, DeviceError> {
    if payload.len() > MAX_RESPONSE {
        return Err(err("response-too-large"));
    }
    let decoded: Vec<u8> = if payload.starts_with(&tt_encrypt::TT_PREFIX) {
        tt_encrypt::decrypt(payload).map_err(|_| err("invalid-registration-response"))?
    } else {
        payload.to_vec()
    };
    let value: Value = serde_json::from_slice(&decoded).map_err(|_| err("invalid-registration-response"))?;
    let Value::Object(map) = value else {
        return Err(err("invalid-registration-response"));
    };
    let device = truthy_or(map.get("device_id_str"), map.get("device_id"));
    let install = truthy_or(map.get("install_id_str"), map.get("install_id"));
    let device_id = device.and_then(valid_id).ok_or_else(|| err("device-not-issued"))?;
    let iid = install.and_then(valid_id).ok_or_else(|| err("device-not-issued"))?;
    let token = match map.get("device_token") {
        None => String::new(),
        Some(Value::String(s)) => {
            if s.chars().count() > 8192 {
                return Err(err("invalid-registration-response"));
            }
            s.clone()
        }
        Some(_) => return Err(err("invalid-registration-response")),
    };
    Ok(Identity { device_id, iid, device_token: token })
}

/// 注册响应中解析出的设备身份。
pub(crate) struct Identity {
    pub device_id: String,
    pub iid: String,
    pub device_token: String,
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Identity")
            .field("device_id", &"<已隐藏>")
            .field("iid", &"<已隐藏>")
            .field("device_token", &"<已隐藏>")
            .finish()
    }
}

fn parse_cookie_line(line: &str) -> Option<(String, String)> {
    let first = line.split(';').next().unwrap_or("").trim();
    let (name, value) = first.split_once('=')?;
    let name = name.trim();
    let value = value.trim();
    let value = if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        &value[1..value.len() - 1]
    } else {
        value
    };
    Some((name.to_string(), value.to_string()))
}

fn is_ascii_printable(value: &str) -> bool {
    value.bytes().all(|b| (32..=126).contains(&b))
}

/// 从原始 `Set-Cookie` 行中只提取 4 个设备引导字段（最多前 32 行）。
pub(crate) fn registration_cookies(lines: &[String]) -> Vec<(String, String)> {
    let mut result: Vec<(String, String)> = Vec::new();
    for line in lines.iter().take(32) {
        if line.chars().count() > 16384 || line.contains('\r') || line.contains('\n') {
            continue;
        }
        let Some((name, value)) = parse_cookie_line(line) else {
            continue;
        };
        if !COOKIE_NAMES.contains(&name.as_str()) {
            continue;
        }
        if value.len() >= 8192 || !is_ascii_printable(&value) {
            continue;
        }
        if let Some(slot) = result.iter_mut().find(|(k, _)| *k == name) {
            slot.1 = value;
        } else {
            result.push((name, value));
        }
    }
    result
}

fn parse_password_text(raw: &[u8]) -> Option<Map<String, Value>> {
    let value: Value = serde_json::from_slice(raw).ok()?;
    match value {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn valid_cookie_name_live(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.bytes().all(|b| (33..=126).contains(&b) && b != b';' && b != b'=' && b != b',')
}

fn parse_stored_cookies(map: &Map<String, Value>) -> Result<Vec<(String, String)>, DeviceError> {
    let mut out = Vec::with_capacity(map.len());
    for (name, value) in map {
        let Value::String(s) = value else {
            return Err(err("stored-device-invalid"));
        };
        if !valid_cookie_name_live(name)
            || s.len() > 8192
            || !s.bytes().all(|b| (32..=126).contains(&b))
        {
            return Err(err("stored-device-invalid"));
        }
        out.push((name.clone(), s.clone()));
    }
    Ok(out)
}

fn state_to_context(map: &Map<String, Value>) -> Result<sign::DeviceContext, DeviceError> {
    let invalid = || err("stored-device-invalid");
    let Some(Value::Object(params_obj)) = map.get("params") else {
        return Err(invalid());
    };
    if params_obj.get("aid").and_then(Value::as_str) != Some("8662") {
        return Err(invalid());
    }
    let device_id = params_obj.get("device_id").and_then(valid_id).ok_or_else(invalid)?;
    let iid = params_obj.get("iid").and_then(valid_id).ok_or_else(invalid)?;
    let mut params: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in params_obj {
        match v {
            Value::String(s) => {
                params.insert(k.clone(), s.clone());
            }
            Value::Number(n) => {
                params.insert(k.clone(), n.to_string());
            }
            _ => return Err(invalid()),
        }
    }
    params.insert("device_id".to_string(), device_id);
    params.insert("iid".to_string(), iid);
    let device_token = match map.get("device_token") {
        None => String::new(),
        Some(Value::String(s)) if s.chars().count() <= 8192 => s.clone(),
        Some(_) => return Err(invalid()),
    };
    let cookies = match map.get("cookies") {
        None => Vec::new(),
        Some(Value::Object(c)) => parse_stored_cookies(c)?,
        Some(_) => return Err(invalid()),
    };
    let user_agent = match map.get("user_agent") {
        Some(Value::String(s)) if !s.is_empty() && s.len() <= 1024 && is_ascii_printable(s) => s.clone(),
        _ => return Err(invalid()),
    };
    Ok(sign::DeviceContext { params, device_token, cookies, user_agent })
}

/// 读取已保存的账号设备上下文；文件不存在返回 `Ok(None)`，损坏返回固定错误。
pub(crate) fn load_device_context(path: &Path) -> Result<Option<sign::DeviceContext>, DeviceError> {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(_) => return Ok(None),
    };
    if !meta.is_file() || meta.len() > MAX_STORED {
        return Err(err("stored-device-invalid"));
    }
    let raw = fs::read(path).map_err(|_| err("stored-device-invalid"))?;
    let decrypted = crate::dpapi::unprotect(&raw).ok_or_else(|| err("stored-device-invalid"))?;
    if decrypted.is_empty() || decrypted.len() > 1024 * 1024 {
        return Err(err("stored-device-invalid"));
    }
    let map = parse_password_text(&decrypted).ok_or_else(|| err("stored-device-invalid"))?;
    state_to_context(&map).map(Some)
}

fn sibling(path: &Path, ext: &str) -> PathBuf {
    path.with_extension(ext)
}

#[cfg(windows)]
fn win_link_count(path: &Path) -> Option<u32> {
    use std::os::windows::ffi::OsStrExt;
    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    #[repr(C)]
    struct ByHandleFileInformation {
        file_attributes: u32,
        creation_time: FileTime,
        last_access_time: FileTime,
        last_write_time: FileTime,
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            desired_access: u32,
            share_mode: u32,
            security_attributes: *mut core::ffi::c_void,
            creation_disposition: u32,
            flags_and_attributes: u32,
            template_file: *mut core::ffi::c_void,
        ) -> *mut core::ffi::c_void;
        fn GetFileInformationByHandle(
            file: *mut core::ffi::c_void,
            file_information: *mut ByHandleFileInformation,
        ) -> i32;
        fn CloseHandle(object: *mut core::ffi::c_void) -> i32;
    }
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let invalid = (-1isize) as *mut core::ffi::c_void;
    unsafe {
        let handle = CreateFileW(wide.as_ptr(), 0, 7, std::ptr::null_mut(), 3, 0x0200_0000, std::ptr::null_mut());
        if handle.is_null() || handle == invalid {
            return None;
        }
        let mut info: ByHandleFileInformation = std::mem::zeroed();
        let ok = GetFileInformationByHandle(handle, &mut info);
        CloseHandle(handle);
        if ok == 0 { None } else { Some(info.number_of_links) }
    }
}

fn single_link_file(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return false;
    }
    #[cfg(windows)]
    {
        let _ = &meta;
        win_link_count(path) == Some(1)
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::MetadataExt;
        meta.nlink() == 1
    }
}

fn path_exists(path: &Path) -> bool {
    fs::metadata(path).is_ok()
}

struct RegistrationLock {
    _file: File,
}

fn acquire_lock(lock_path: &Path) -> Result<RegistrationLock, DeviceError> {
    if fs::symlink_metadata(lock_path).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
        return Err(err("stored-device-invalid"));
    }
    if path_exists(lock_path) && !single_link_file(lock_path) {
        return Err(err("stored-device-invalid"));
    }
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(lock_path)
        .map_err(|_| err("registration-preflight-failed"))?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(1);
    if len == 0 {
        file.write_all(b"0").map_err(|_| err("registration-preflight-failed"))?;
        file.flush().map_err(|_| err("registration-preflight-failed"))?;
    }
    match file.try_lock() {
        Ok(()) => Ok(RegistrationLock { _file: file }),
        Err(_) => Err(err("registration-in-progress")),
    }
}

/// 设备注册 HTTP 传输抽象（便于离线测试注入）。
pub(crate) struct RegistrationRequest<'a> {
    pub url: &'a str,
    pub body: &'a [u8],
    pub headers: &'a BTreeMap<String, String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyReadError {
    TooLarge,
    Failed,
}

pub(crate) struct RegistrationResponse {
    pub status: u16,
    pub set_cookies: Vec<String>,
    pub body: Result<Vec<u8>, BodyReadError>,
}

pub(crate) trait RegistrationTransport {
    fn post(&mut self, request: &RegistrationRequest<'_>) -> Result<RegistrationResponse, ()>;
}

struct ReqwestRegister {
    client: reqwest::blocking::Client,
}

impl ReqwestRegister {
    fn new() -> Result<Self, DeviceError> {
        let client = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(25))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| err("registration-preflight-failed"))?;
        Ok(Self { client })
    }
}

impl RegistrationTransport for ReqwestRegister {
    fn post(&mut self, request: &RegistrationRequest<'_>) -> Result<RegistrationResponse, ()> {
        let mut builder = self.client.post(request.url).body(request.body.to_vec());
        for (name, value) in request.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        let response = builder.send().map_err(|_| ())?;
        let status = response.status().as_u16();
        let set_cookies: Vec<String> = response
            .headers()
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok().map(|s| s.to_string()))
            .collect();
        if status != 200 {
            return Ok(RegistrationResponse { status, set_cookies, body: Ok(Vec::new()) });
        }
        let body = match net::read_limited(response, MAX_RESPONSE) {
            Ok(bytes) => Ok(bytes),
            Err(BodyError::TooLarge) => Err(BodyReadError::TooLarge),
            Err(BodyError::Io) => return Err(()),
        };
        Ok(RegistrationResponse { status, set_cookies, body })
    }
}

fn attempt_marker(time_unix: f64, status: &str) -> String {
    json!({"status": status, "time": time_unix.trunc() as i64}).to_string()
}

fn validate_previous_marker(device_path: &Path, marker: &Path, now_unix: f64) -> Result<(), DeviceError> {
    let needs_review = || err("previous-registration-needs-review");
    let Ok(meta) = fs::symlink_metadata(marker) else {
        return Err(needs_review());
    };
    if meta.file_type().is_symlink() || !single_link_file(marker) || meta.len() > 4096 {
        return Err(needs_review());
    }
    let text = fs::read_to_string(marker).map_err(|_| needs_review())?;
    let value: Value = serde_json::from_str(&text).map_err(|_| needs_review())?;
    let Value::Object(map) = value else {
        return Err(needs_review());
    };
    let Some(Value::Number(time)) = map.get("time") else {
        return Err(needs_review());
    };
    if time.is_f64() {
        return Err(needs_review());
    }
    let timestamp = time.as_i64().ok_or_else(needs_review)?;
    let status_ok = matches!(map.get("status").and_then(Value::as_str), Some("started") | Some("failed"));
    if !status_ok {
        return Err(needs_review());
    }
    if now_unix - (timestamp as f64) < 60.0 {
        return Err(err("registration-retry-cooldown"));
    }
    let archive = sibling(device_path, "previous-attempt.json");
    if path_exists(&archive) && !single_link_file(&archive) {
        return Err(needs_review());
    }
    if fs::symlink_metadata(&archive).map(|m| m.file_type().is_symlink()).unwrap_or(false) {
        return Err(needs_review());
    }
    fs::rename(marker, &archive).map_err(|_| needs_review())?;
    Ok(())
}

fn write_started_marker(path: &Path, now_unix: f64) -> Result<(), DeviceError> {
    let marker = sibling(path, "attempt.json");
    let mut file = match OpenOptions::new().write(true).create_new(true).open(&marker) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(err("previous-registration-needs-review"));
        }
        Err(_) => return Err(err("registration-preflight-failed")),
    };
    let body = attempt_marker(now_unix, "started");
    let write_result = (|| -> std::io::Result<()> {
        file.write_all(body.as_bytes())?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    })();
    if write_result.is_err() {
        return Err(err("registration-preflight-failed"));
    }
    Ok(())
}

fn initialize_once<T: RegistrationTransport, F: FnOnce() -> Result<T, DeviceError>>(
    path: &Path,
    now_unix: f64,
    now_ms: u64,
    rnd: &RegistrationRandom,
    factory: F,
) -> Result<InitOutcome, DeviceError> {
    let marker = sibling(path, "attempt.json");
    if path_exists(&marker) {
        return Err(err("previous-registration-needs-review"));
    }
    // 本地准备（不视为一次注册尝试）：先校验准备与加密组件，再占用一次性标记。
    let prepared_and_transport = (|| -> Result<(PreparedRegistration, T), DeviceError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|_| err("registration-preflight-failed"))?;
            }
        }
        let prepared = prepare_registration_with(now_ms, rnd).map_err(|_| err("registration-preflight-failed"))?;
        let probe = b"hongguo-device-protection-preflight-v1";
        let roundtrip = crate::dpapi::protect(probe)
            .and_then(|enc| crate::dpapi::unprotect(&enc));
        if roundtrip.as_deref() != Some(&probe[..]) {
            return Err(err("registration-preflight-failed"));
        }
        let transport = factory().map_err(|_| err("registration-preflight-failed"))?;
        Ok((prepared, transport))
    })();
    let (prepared, mut transport) = match prepared_and_transport {
        Ok(pair) => pair,
        Err(e) => return Err(e),
    };
    write_started_marker(path, now_unix)?;
    let mut outcome: &'static str = "failed";

    let result = (|| -> Result<InitOutcome, DeviceError> {
        let request = RegistrationRequest {
            url: &prepared.url,
            body: &prepared.body,
            headers: &prepared.headers,
        };
        let response = transport.post(&request).map_err(|_| err("registration-incomplete"))?;
        if response.status != 200 {
            return Err(err("registration-http-rejected"));
        }
        let payload = match response.body {
            Ok(bytes) => bytes,
            Err(BodyReadError::TooLarge) => return Err(err("response-too-large")),
            Err(BodyReadError::Failed) => return Err(err("registration-incomplete")),
        };
        let identity = parse_identity(&payload)?;
        let cookies = registration_cookies(&response.set_cookies);
        let mut params_obj = Map::new();
        for (k, v) in &prepared.params {
            params_obj.insert(k.clone(), Value::String(v.clone()));
        }
        params_obj.insert("device_id".to_string(), Value::String(identity.device_id));
        params_obj.insert("iid".to_string(), Value::String(identity.iid));
        let mut cookies_obj = Map::new();
        for (name, value) in &cookies {
            cookies_obj.insert(name.clone(), Value::String(value.clone()));
        }
        let state = json!({
            "schema": 1,
            "params": Value::Object(params_obj),
            "device_token": identity.device_token,
            "cookies": Value::Object(cookies_obj),
            "user_agent": USER_AGENT,
        });
        let raw = serde_json::to_vec(&state).map_err(|_| err("registration-preflight-failed"))?;
        let encrypted = crate::dpapi::protect(&raw).ok_or_else(|| err("device-state-protection-failed"))?;
        let pending = sibling(path, "registration.pending");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&pending)
            .map_err(|_| err("registration-incomplete"))?;
        let write_result = (|| -> std::io::Result<()> {
            file.write_all(&encrypted)?;
            file.flush()?;
            file.sync_all()?;
            Ok(())
        })();
        drop(file);
        if write_result.is_err() {
            return Err(err("registration-incomplete"));
        }
        // Windows rename 在目标已存在时失败，不会覆盖已初始化的设备身份。
        fs::rename(&pending, path).map_err(|_| err("registration-incomplete"))?;
        outcome = "registered";
        Ok(InitOutcome { initialized: true, reused: false, authenticated: false })
    })();

    let _ = fs::write(&marker, attempt_marker(now_unix, outcome).as_bytes());
    result
}

fn initialize_inner<T, F>(
    path: &Path,
    recover: bool,
    now_unix: f64,
    now_ms: u64,
    rnd: &RegistrationRandom,
    factory: F,
) -> Result<InitOutcome, DeviceError>
where
    T: RegistrationTransport,
    F: FnOnce() -> Result<T, DeviceError>,
{
    if load_device_context(path)?.is_some() {
        return Ok(InitOutcome { initialized: true, reused: true, authenticated: false });
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|_| err("registration-preflight-failed"))?;
        }
    }
    let lock_path = sibling(path, "registration.lock");
    let _lock = acquire_lock(&lock_path)?;
    if load_device_context(path)?.is_some() {
        return Ok(InitOutcome { initialized: true, reused: true, authenticated: false });
    }
    let pending = sibling(path, "registration.pending");
    if path_exists(&pending) {
        // 成功响应后崩溃不能触发再次注册：校验待定文件后直接转正。
        if !single_link_file(&pending) {
            return Err(err("stored-device-invalid"));
        }
        load_device_context(&pending)?;
        fs::rename(&pending, path).map_err(|_| err("registration-incomplete"))?;
        return Ok(InitOutcome { initialized: true, reused: true, authenticated: false });
    }
    let marker = sibling(path, "attempt.json");
    if path_exists(&marker) && recover {
        validate_previous_marker(path, &marker, now_unix)?;
    }
    initialize_once(path, now_unix, now_ms, rnd, factory)
}

/// 显式登录动作触发的一次性设备初始化（超时/崩溃后不自动重放）。
pub fn initialize_for_login(path: &Path) -> Result<InitOutcome, DeviceError> {
    let (now_unix, now_ms) = now_parts();
    let rnd = RegistrationRandom::random();
    initialize_inner(path, true, now_unix, now_ms, &rnd, || ReqwestRegister::new())
}

#[allow(dead_code)]
pub(crate) fn initialize_for_login_with<T: RegistrationTransport, F>(
    path: &Path,
    now_unix: f64,
    now_ms: u64,
    rnd: &RegistrationRandom,
    factory: F,
) -> Result<InitOutcome, DeviceError>
where
    F: FnOnce() -> Result<T, DeviceError>,
{
    initialize_inner(path, true, now_unix, now_ms, rnd, factory)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn vectors() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/m5_vectors.json")).unwrap()
    }

    fn temp_path(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hg-device-test-{tag}-{}-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
            rand::random::<u32>(),
        ));
        dir.join(DEVICE_FILE)
    }

    fn fixed_random() -> RegistrationRandom {
        let cdid = "12345678-1234-4234-8234-123456789abc".to_string();
        RegistrationRandom {
            clientudid: cdid.clone(),
            req_id: cdid.clone(),
            cdid,
            openudid: "0123456789abcdef".to_string(),
            key_seed: std::array::from_fn(|i| i as u8),
        }
    }

    #[test]
    fn prepare_matches_reference_vector() {
        let v = vectors();
        let case = &v["device_prepare"];
        let now_ms = case["now_ms"].as_u64().unwrap();
        let rnd = fixed_random();
        assert_eq!(rnd.key_seed.to_vec(), hex::decode(case["key_seed"].as_str().unwrap()).unwrap());
        let prepared = prepare_registration_with(now_ms, &rnd).unwrap();
        assert_eq!(prepared.url, case["url"].as_str().unwrap());
        let expected_params: BTreeMap<String, String> = case["params"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, val)| (k.clone(), val.as_str().unwrap().to_string()))
            .collect();
        assert_eq!(prepared.params, expected_params);
        let expected_headers: BTreeMap<String, String> = case["headers"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, val)| (k.clone(), val.as_str().unwrap().to_string()))
            .collect();
        let mut got_headers = prepared.headers.clone();
        let stub = got_headers.remove("X-SS-STUB").unwrap();
        let mut expected = expected_headers.clone();
        assert_eq!(expected.remove("X-SS-STUB").as_deref(), Some("<md5>"));
        assert_eq!(got_headers, expected);
        let mut want_stub = hex::encode(sign::md5_bytes(&prepared.body));
        want_stub.make_ascii_uppercase();
        assert_eq!(stub, want_stub);
        assert_eq!(&prepared.body[..6], &tt_encrypt::TT_PREFIX);
        assert_eq!(&prepared.body[6..38], &rnd.key_seed);
        let plain = tt_encrypt::decrypt(&prepared.body).unwrap();
        let payload: Value = serde_json::from_slice(&plain).unwrap();
        assert_eq!(payload, case["payload"]);
    }

    #[test]
    fn valid_id_rules() {
        assert_eq!(valid_id(&json!("123456789")).as_deref(), Some("123456789"));
        assert_eq!(valid_id(&json!(123456789)).as_deref(), Some("123456789"));
        assert!(valid_id(&json!("000123456")).is_some());
        assert!(valid_id(&json!("00000")).is_none());
        assert!(valid_id(&json!(0)).is_none());
        assert!(valid_id(&json!(-123456)).is_none());
        assert!(valid_id(&json!(true)).is_none());
        assert!(valid_id(&json!(123456789.0)).is_none());
        assert!(valid_id(&json!("1234")).is_none());
        assert!(valid_id(&json!("１２３４５６")).is_none());
        assert!(valid_id(&json!(null)).is_none());
    }

    #[test]
    fn parse_identity_accepts_plain_and_encrypted() {
        let plain = br#"{"device_id_str":"123456789","install_id":223456789,"device_token":"tok"}"#;
        let id = parse_identity(plain).unwrap();
        assert_eq!(id.device_id, "123456789");
        assert_eq!(id.iid, "223456789");
        assert_eq!(id.device_token, "tok");
        // device_id_str 为空时回退到 device_id
        let fallback = br#"{"device_id_str":"","device_id":123456789,"install_id_str":"223456789"}"#;
        let id = parse_identity(fallback).unwrap();
        assert_eq!(id.device_id, "123456789");
        assert_eq!(id.device_token, "");
        // TTEncrypt 密文响应
        let payload = br#"{"device_id":"123456789","install_id":"223456789"}"#;
        let enc = tt_encrypt::encrypt_with_key_seed(payload, &[5u8; 32]).unwrap();
        let id = parse_identity(&enc).unwrap();
        assert_eq!(id.device_id, "123456789");
        assert_eq!(id.iid, "223456789");
    }

    #[test]
    fn parse_identity_rejects_invalid() {
        assert_eq!(parse_identity(b"{}").unwrap_err().code(), "device-not-issued");
        assert_eq!(
            parse_identity(br#"{"device_id":"123456789"}"#).unwrap_err().code(),
            "device-not-issued"
        );
        assert_eq!(parse_identity(b"not json").unwrap_err().code(), "invalid-registration-response");
        assert_eq!(
            parse_identity(br#"{"device_id":"123456789","install_id":"223456789","device_token":5}"#)
                .unwrap_err()
                .code(),
            "invalid-registration-response"
        );
        assert_eq!(parse_identity(b"[]").unwrap_err().code(), "invalid-registration-response");
        let big = vec![b' '; MAX_RESPONSE + 1];
        assert_eq!(parse_identity(&big).unwrap_err().code(), "response-too-large");
    }

    #[test]
    fn registration_cookies_filters_and_overrides() {
        let lines: Vec<String> = vec![
            "odin_tt=abc; Path=/; Domain=.snssdk.com".into(),
            "ttreq=\"quoted\"; Path=/".into(),
            "other=drop".into(),
            "store-region=cn".into(),
            "store-region-src=did".into(),
            "odin_tt=updated".into(),
            "bad_value=ok".into(),
            "ttreq=non-ascii-é".into(),
        ];
        let cookies = registration_cookies(&lines);
        let map: BTreeMap<String, String> = cookies.into_iter().collect();
        assert_eq!(map.get("odin_tt").map(String::as_str), Some("updated"));
        assert_eq!(map.get("ttreq").map(String::as_str), Some("quoted"));
        assert_eq!(map.get("store-region").map(String::as_str), Some("cn"));
        assert_eq!(map.get("store-region-src").map(String::as_str), Some("did"));
        assert_eq!(map.len(), 4);
    }

    fn write_state(path: &Path, device_id: &str, iid: &str) {
        let state = json!({
            "schema": 1,
            "params": {"aid": "8662", "device_id": device_id, "iid": iid, "ts": "1"},
            "device_token": "tok",
            "cookies": {"odin_tt": "abc", "store-region": "cn"},
            "user_agent": USER_AGENT,
        });
        let enc = crate::dpapi::protect(&serde_json::to_vec(&state).unwrap()).unwrap();
        fs::write(path, enc).unwrap();
    }

    struct FakeTransport {
        mode: FakeMode,
        calls: usize,
    }

    enum FakeMode {
        Json(&'static str),
        Status(u16),
        NetworkError,
        BodyTooLarge,
    }

    impl RegistrationTransport for FakeTransport {
        fn post(&mut self, request: &RegistrationRequest<'_>) -> Result<RegistrationResponse, ()> {
            self.calls += 1;
            assert!(request.url.starts_with(REGISTER_URL));
            assert!(!request.body.is_empty());
            assert_eq!(request.headers.get("X-SS-DP").map(String::as_str), Some("8662"));
            match self.mode {
                FakeMode::Json(body) => Ok(RegistrationResponse {
                    status: 200,
                    set_cookies: vec!["odin_tt=dev; Path=/".into(), "store-region=cn".into()],
                    body: Ok(body.as_bytes().to_vec()),
                }),
                FakeMode::Status(code) => Ok(RegistrationResponse {
                    status: code,
                    set_cookies: vec![],
                    body: Ok(Vec::new()),
                }),
                FakeMode::NetworkError => Err(()),
                FakeMode::BodyTooLarge => Ok(RegistrationResponse {
                    status: 200,
                    set_cookies: vec![],
                    body: Err(BodyReadError::TooLarge),
                }),
            }
        }
    }

    #[test]
    fn initialize_registers_once_and_reuses() {
        let path = temp_path("register");
        let rnd = fixed_random();
        let now = 1_735_686_794.0;
        let outcome = initialize_for_login_with(
            &path,
            now,
            1_735_686_794_000,
            &rnd,
            || Ok(FakeTransport { mode: FakeMode::Json(r#"{"device_id":"123456789","install_id":"223456789","device_token":"tok"}"#), calls: 0 }),
        )
        .unwrap();
        assert!(outcome.initialized && !outcome.reused && !outcome.authenticated);
        let ctx = load_device_context(&path).unwrap().unwrap();
        assert_eq!(ctx.params.get("device_id").map(String::as_str), Some("123456789"));
        assert_eq!(ctx.params.get("iid").map(String::as_str), Some("223456789"));
        assert_eq!(ctx.device_token, "tok");
        assert_eq!(ctx.user_agent, USER_AGENT);
        assert!(ctx.cookies.contains(&("odin_tt".to_string(), "dev".to_string())));
        assert!(ctx.cookies.contains(&("store-region".to_string(), "cn".to_string())));
        assert!(!path.with_extension("registration.pending").exists());
        let marker: Value = serde_json::from_str(&fs::read_to_string(path.with_extension("attempt.json")).unwrap()).unwrap();
        assert_eq!(marker["status"], "registered");
        assert_eq!(marker["time"], json!(1735686794));
        // 再次初始化直接复用，不调用网络
        let outcome = initialize_for_login_with(&path, now, 1_735_686_794_000, &rnd, || -> Result<FakeTransport, DeviceError> {
            panic!("must not call transport when reused")
        })
        .unwrap();
        assert!(outcome.reused && outcome.initialized);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn initialize_handles_http_and_network_failures_with_marker() {
        let path = temp_path("httpfail");
        let rnd = fixed_random();
        let now = 1_735_686_794.0;
        let err1 = initialize_for_login_with(&path, now, 1_735_686_794_000, &rnd, || {
            Ok(FakeTransport { mode: FakeMode::Status(500), calls: 0 })
        })
        .unwrap_err();
        assert_eq!(err1.code(), "registration-http-rejected");
        assert!(!path.exists());
        let marker: Value = serde_json::from_str(&fs::read_to_string(path.with_extension("attempt.json")).unwrap()).unwrap();
        assert_eq!(marker["status"], "failed");
        assert_eq!(marker["time"], json!(1735686794));
        // 60 秒内重试 → 冷却
        let err2 = initialize_for_login_with(&path, now + 10.0, 1_735_686_804_000, &rnd, || -> Result<FakeTransport, DeviceError> {
            panic!("must not call transport during cooldown")
        })
        .unwrap_err();
        assert_eq!(err2.code(), "registration-retry-cooldown");
        // 超过 60 秒后允许一次新尝试，旧标记归档
        let outcome = initialize_for_login_with(&path, now + 61.0, 1_735_686_855_000, &rnd, || {
            Ok(FakeTransport { mode: FakeMode::Json(r#"{"device_id":"123456789","install_id":"223456789"}"#), calls: 0 })
        })
        .unwrap();
        assert!(!outcome.reused);
        assert!(path.with_extension("previous-attempt.json").exists());
        assert!(path.exists());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn initialize_network_error_sets_failed_marker() {
        let path = temp_path("neterr");
        let rnd = fixed_random();
        let err = initialize_for_login_with(&path, 100.0, 100_000, &rnd, || {
            Ok(FakeTransport { mode: FakeMode::NetworkError, calls: 0 })
        })
        .unwrap_err();
        assert_eq!(err.code(), "registration-incomplete");
        let marker: Value = serde_json::from_str(&fs::read_to_string(path.with_extension("attempt.json")).unwrap()).unwrap();
        assert_eq!(marker["status"], "failed");
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn initialize_rejects_malformed_marker_and_recovers_pending() {
        let path = temp_path("marker");
        let rnd = fixed_random();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path.with_extension("attempt.json"), b"not-json").unwrap();
        let err = initialize_for_login_with(&path, 1000.0, 1_000_000, &rnd, || -> Result<FakeTransport, DeviceError> {
            panic!("must not call transport")
        })
        .unwrap_err();
        assert_eq!(err.code(), "previous-registration-needs-review");

        // pending：校验后转正为正式文件，不发起网络
        let pending_path = temp_path("pending");
        fs::create_dir_all(pending_path.parent().unwrap()).unwrap();
        write_state(&pending_path.with_extension("registration.pending"), "123456789", "223456789");
        let outcome = initialize_for_login_with(&pending_path, 1000.0, 1_000_000, &rnd, || -> Result<FakeTransport, DeviceError> {
            panic!("must not call transport for pending")
        })
        .unwrap();
        assert!(outcome.reused);
        assert!(pending_path.exists());
        assert!(!pending_path.with_extension("registration.pending").exists());
        assert!(load_device_context(&pending_path).unwrap().is_some());
        let _ = fs::remove_dir_all(path.parent().unwrap());
        let _ = fs::remove_dir_all(pending_path.parent().unwrap());
    }

    #[test]
    fn initialize_reports_too_large_and_lock_contention() {
        let path = temp_path("toolarge");
        let rnd = fixed_random();
        let err = initialize_for_login_with(&path, 100.0, 100_000, &rnd, || {
            Ok(FakeTransport { mode: FakeMode::BodyTooLarge, calls: 0 })
        })
        .unwrap_err();
        assert_eq!(err.code(), "response-too-large");
        let _ = fs::remove_dir_all(path.parent().unwrap());

        let path = temp_path("lock");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let lock_path = path.with_extension("registration.lock");
        fs::write(&lock_path, b"0").unwrap();
        let lock_file = OpenOptions::new().read(true).write(true).open(&lock_path).unwrap();
        lock_file.try_lock().unwrap();
        let err = initialize_for_login_with(&path, 100.0, 100_000, &rnd, || -> Result<FakeTransport, DeviceError> {
            panic!("must not call transport when locked")
        })
        .unwrap_err();
        assert_eq!(err.code(), "registration-in-progress");
        drop(lock_file);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn initialize_preflight_failure_leaves_no_marker() {
        let path = temp_path("preflight");
        let rnd = fixed_random();
        let err = initialize_for_login_with(&path, 100.0, 100_000, &rnd, || -> Result<FakeTransport, DeviceError> {
            Err(err("registration-preflight-failed"))
        })
        .unwrap_err();
        assert_eq!(err.code(), "registration-preflight-failed");
        assert!(!path.with_extension("attempt.json").exists());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn load_context_rejects_corrupt_or_mismatched_state() {
        let path = temp_path("loaderr");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"garbage").unwrap();
        assert_eq!(load_device_context(&path).unwrap_err().code(), "stored-device-invalid");
        // aid 不匹配
        let state = json!({
            "schema": 1,
            "params": {"aid": "1", "device_id": "123456789", "iid": "223456789"},
            "device_token": "",
            "cookies": {},
            "user_agent": USER_AGENT,
        });
        let enc = crate::dpapi::protect(&serde_json::to_vec(&state).unwrap()).unwrap();
        fs::write(&path, enc).unwrap();
        assert_eq!(load_device_context(&path).unwrap_err().code(), "stored-device-invalid");
        // 缺失文件返回 None
        assert!(load_device_context(&temp_path("missing")).unwrap().is_none());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
