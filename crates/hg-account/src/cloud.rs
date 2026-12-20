//! 需要账号签名的云业务接口（云收藏、云历史/进度同步、追更、预约）。
//!
//! 对照旧客户端协议参考（`phone_account_social.py`、`phone_account_favorites.py`、
//! `phone_favorite_journal.py`、`phone_reservation*.py`、`phone_optional_lists.py`、
//! `phone_account_following.py`、`phone_following_*.py`、`phone_progress_sync.py`）：
//! - 写操作先写入 DPAPI 加密的本地记账文件，再单次发送，不自动重试；
//! - 队列/超时结果记为未知，只有读回与目标状态一致才转为 verified；
//! - 响应中的 cookie/token 不替换当前登录会话；
//! - 错误文案固定，不输出 token/cookie/URL/内容标识。

use crate::dpapi;
use crate::sign::{self, account_defaults, DeviceContext, SignNonces, ACCOUNT_FIELDS};
use crate::sms::SmsError;
use crate::transport::{build_request_headers, AccountTransport, CloudErrors};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use flate2::{Compression, GzBuilder};
use rand::RngCore;
use reqwest::Method;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub const FAVORITES_HOST: &str = "api5-normal-lq.fqnovel.com";
pub const FAVORITES_PATH: &str = "/reading/bookapi/bookshelf/video/list/v";
pub const FAVORITE_UPDATE_PATH: &str = "/reading/bookapi/bookshelf/video/update/v";
pub const RESERVATION_PATH: &str = "/reading/bookapi/search/uncover_subscribe/v";
pub const RESERVATIONS_LIST_PATH: &str = "/reading/user/subscribe/list/v1/";
pub const FOLLOWING_READ_PATH: &str = "/novel/articleapi/relation/get_user_action/v1/";
pub const FOLLOWING_WRITE_PATH: &str = "/novel/articleapi/do_action/v1/";
pub const HISTORY_LIST_PATH: &str = "/reading/bookapi/read_history/list/v";
pub const HISTORY_UPDATE_PATH: &str = "/reading/bookapi/read_history/update/v";
pub const PROGRESS_UPLOAD_PATH: &str = "/reading/bookapi/read_progress/upload/v";

const FAVORITE_JOURNAL_FILE: &str = "account-favorite-attempts.dpapi";
const RESERVATION_JOURNAL_FILE: &str = "account-reservation-attempts.dpapi";
const FOLLOWING_JOURNAL_FILE: &str = "account-following-attempts.dpapi";
const PROGRESS_JOURNAL_FILE: &str = "account-progress-sync.dpapi";

const JOURNAL_LIMIT: usize = 1024 * 1024;
const JOURNAL_ROWS_MAX: usize = 512;
const PROGRESS_RAW_LIMIT: usize = 1_000_000;
const TERMINAL: [&str; 2] = ["verified", "rejected"];
const MEMBERSHIP_STATES: [&str; 4] = ["verified", "rejected", "unknown", "acknowledged"];

const MEDUSA_VERSION: [u8; 20] = [
    0x05, 0x00, 0x00, 0x00, 0x2d, 0x4b, 0x4f, 0xca, 0x49, 0x75, 0x0d, 0x43, 0x3f, 0xb5, 0xae, 0x2c,
    0x22, 0x6d, 0xcc, 0x56,
];
const READ_MEDUSA_FRAME: [u8; 20] = [
    0x03, 0x00, 0x00, 0x00, 0xf7, 0xe8, 0x5f, 0xfa, 0xd7, 0xd7, 0xdc, 0x3b, 0xd6, 0x2a, 0xc8, 0x70,
    0x57, 0xcf, 0x61, 0x18,
];

const MIN_MS: u64 = 946_684_800_000;
const MAX_MS: u64 = 4_102_444_800_000;

// ---------------------------------------------------------------------------
// 基础工具
// ---------------------------------------------------------------------------

fn now_ms64() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn resolve_now(now_ms: Option<u64>) -> u64 {
    now_ms.unwrap_or_else(now_ms64)
}

fn md5_hex_upper(data: &[u8]) -> String {
    let mut s = hex::encode(sign::md5_bytes(data));
    s.make_ascii_uppercase();
    s
}

fn gzip6(data: &[u8]) -> Result<Vec<u8>, SmsError> {
    let mut enc = GzBuilder::new().mtime(0).write(Vec::new(), Compression::new(6));
    enc.write_all(data).map_err(|_| SmsError::new("数据压缩失败，尚未发送"))?;
    enc.finish().map_err(|_| SmsError::new("数据压缩失败，尚未发送"))
}

fn valid_request_id(s: &str) -> bool {
    let len = s.len();
    (16..=64).contains(&len)
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn valid_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// 剧集标识（预约/追更/进度/日记账）：`[1-9][0-9]{7,18}` 且不超过 i64 上限。
fn valid_identity19(s: &str) -> bool {
    let b = s.as_bytes();
    (8..=19).contains(&b.len())
        && (b'1'..=b'9').contains(&b[0])
        && b[1..].iter().all(|c| c.is_ascii_digit())
        && s.parse::<i64>().is_ok()
}

/// 片单/收藏标识：`[1-9][0-9]{7,23}`。
fn valid_identity23(s: &str) -> bool {
    let b = s.as_bytes();
    (8..=24).contains(&b.len())
        && (b'1'..=b'9').contains(&b[0])
        && b[1..].iter().all(|c| c.is_ascii_digit())
}

fn identity23_value(value: Option<&Value>) -> String {
    let s = match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) if !n.is_f64() => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else {
                String::new()
            }
        }
        _ => String::new(),
    };
    if valid_identity23(&s) { s } else { String::new() }
}

fn int_value(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) if !n.is_f64() => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else {
                n.as_u64().and_then(|u| if u <= i64::MAX as u64 { Some(u as i64) } else { None })
            }
        }
        _ => None,
    }
}

fn integer_field(value: Option<&Value>, low: i64, high: i64) -> Result<i64, SmsError> {
    let parsed = match value {
        Some(Value::String(s)) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => s.parse::<i64>().ok(),
        Some(v) => int_value(v),
        None => None,
    };
    match parsed {
        Some(v) if low <= v && v <= high => Ok(v),
        _ => Err(SmsError::new("手机进度字段不完整，未上传；本地记录已保留。")),
    }
}

fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|v| v != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(_) | Value::Object(_) => String::new(),
    }
}

fn or_truthy<'a>(values: &[Option<&'a Value>]) -> Option<&'a Value> {
    values.iter().flatten().find(|v| py_truthy(v)).copied()
}

fn text_value(value: Option<&Value>, limit: usize) -> String {
    match value {
        Some(Value::String(s)) => s.trim().chars().take(limit).collect(),
        _ => String::new(),
    }
}

fn code_text(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::Number(n)) if !n.is_f64() => Some(n.to_string()),
        Some(Value::String(s)) => Some(s.clone()),
        _ => None,
    }
}

fn valid_business_code(s: &str) -> bool {
    let b = s.as_bytes();
    if b.is_empty() {
        return false;
    }
    let digits = if b[0] == b'-' { &b[1..] } else { b };
    (1..=6).contains(&digits.len()) && digits.iter().all(|c| c.is_ascii_digit())
}

/// 依据旧收藏协议的响应分类：`unknown` / `rejected` / `acknowledged`。
pub fn classify_response(root: &Value) -> &'static str {
    let Some(obj) = root.as_object() else { return "unknown" };
    let mut codes: Vec<Option<&Value>> = vec![obj.get("code")];
    if let Some(v) = obj.get("error_code") {
        codes.push(Some(v));
    }
    if let Some(data) = obj.get("data").and_then(Value::as_object) {
        if let Some(v) = data.get("error_code") {
            codes.push(Some(v));
        }
    }
    let mut strings: Vec<String> = Vec::with_capacity(codes.len());
    for code in codes {
        let Some(text) = code_text(code) else { return "unknown" };
        if !valid_business_code(&text) {
            return "unknown";
        }
        strings.push(text);
    }
    if strings.iter().any(|s| s != "0") { "rejected" } else { "acknowledged" }
}

fn response_has_code(root: &Value, wanted: &str) -> bool {
    let Some(obj) = root.as_object() else { return false };
    let mut values: Vec<Option<&Value>> = vec![obj.get("code"), obj.get("error_code")];
    if let Some(data) = obj.get("data").and_then(Value::as_object) {
        values.push(data.get("error_code"));
    }
    values
        .into_iter()
        .flatten()
        .filter_map(|v| code_text(Some(v)))
        .any(|s| s == wanted)
}

fn route_query(url: &str, path: &str, error_message: &str) -> Result<String, SmsError> {
    let parsed = reqwest::Url::parse(url).map_err(|_| SmsError::new(error_message))?;
    let query = parsed.query().unwrap_or("");
    if parsed.scheme() != "https"
        || parsed.host_str() != Some(sign::HOST)
        || parsed.path() != path
        || query.is_empty()
        || parsed.fragment().is_some()
    {
        return Err(SmsError::new(error_message));
    }
    Ok(query.to_string())
}

fn check_url_roundtrip(url: &str, error_message: &str) -> Result<(), SmsError> {
    let roundtrip = reqwest::Url::parse(url).ok().map(|u| u.as_str().to_string());
    if roundtrip.as_deref() != Some(url) {
        return Err(SmsError::new(error_message));
    }
    Ok(())
}

fn random_reading_request(now_ms: u64) -> String {
    let mut b = [0u8; 4];
    rand::rngs::OsRng.fill_bytes(&mut b);
    let n = u32::from_le_bytes(b) % 900_000_000;
    format!("{}-{}", now_ms, 100_000_000 + n)
}

fn auth_context(transport: &AccountTransport) -> Result<(DeviceContext, String), SmsError> {
    transport.require_authenticated()?;
    let ctx = transport
        .context_ref()
        .ok_or_else(|| SmsError::new("账号设备尚未准备好，请稍后重试"))?
        .clone();
    Ok((ctx, transport.uid().to_string()))
}

fn account_binding(ctx: &DeviceContext, uid: &str) -> Result<String, SmsError> {
    let aid = ctx.params.get("aid").map(String::as_str);
    let device_id = ctx.params.get("device_id").map(String::as_str).unwrap_or("");
    let iid = ctx.params.get("iid").map(String::as_str).unwrap_or("");
    if aid != Some("8662") || device_id.is_empty() || iid.is_empty() || uid.is_empty() {
        return Err(SmsError::new("账号设备未就绪，未更改手机收藏"));
    }
    let payload = serde_json::to_string(&json!(["8662", device_id, iid, uid]))
        .map_err(|_| SmsError::new("账号设备未就绪，未更改手机收藏"))?;
    Ok(hex::encode(Sha256::digest(payload.as_bytes())))
}

/// 生成符合校验规则的写操作请求标识（32 位十六进制）。
pub fn new_request_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

// ---------------------------------------------------------------------------
// 请求签名与最小化请求头
// ---------------------------------------------------------------------------

fn request_context(ctx: &DeviceContext) -> DeviceContext {
    let mut params = BTreeMap::new();
    for (k, v) in &ctx.params {
        if ACCOUNT_FIELDS.contains(&k.as_str()) {
            params.insert(k.clone(), v.clone());
        }
    }
    for (k, v) in account_defaults() {
        params.entry(k.to_string()).or_insert_with(|| v.to_string());
    }
    if let Some(vc) = params.get("version_code").cloned() {
        params.entry("pv_player".to_string()).or_insert(vc);
    }
    DeviceContext {
        params,
        device_token: ctx.device_token.clone(),
        cookies: ctx.cookies.clone(),
        user_agent: ctx.user_agent.clone(),
    }
}

fn passport_components(
    query: &[u8],
    body: &[u8],
    seconds: u64,
    nonces: &SignNonces,
) -> Result<BTreeMap<String, String>, SmsError> {
    if seconds > u32::MAX as u64 {
        return Err(SmsError::new(sign::SIGN_ERROR));
    }
    let mut headers = BTreeMap::new();
    headers.insert(
        "X-Gorgon".to_string(),
        sign::gorgon_with_nonce(query, body, seconds, nonces.gorgon_nonce).map_err(SmsError::new)?,
    );
    headers.insert(
        "X-Helios".to_string(),
        sign::helios_with_nonce(seconds, nonces.helios_nonce).map_err(SmsError::new)?,
    );
    headers.insert("X-Khronos".to_string(), seconds.to_string());
    headers.insert("X-Argus".to_string(), B64.encode((seconds as u32).to_le_bytes()));
    headers.insert("X-Ladon".to_string(), B64.encode((seconds as u32).to_be_bytes()));
    if !body.is_empty() {
        headers.insert("X-SS-STUB".to_string(), md5_hex_upper(body));
    }
    Ok(headers)
}

const SOCIAL_ALLOWED_PATHS: [&str; 10] = [
    "/novel/commentapi/comment/add/v1/",
    "/novel/commentapi/reply/add/v1/",
    "/novel/commentapi/comment/del/v1/",
    "/novel/commentapi/comment/do_action/v1/",
    FOLLOWING_WRITE_PATH,
    FAVORITE_UPDATE_PATH,
    "/reading/bookapi/read_progress/get/v",
    HISTORY_UPDATE_PATH,
    PROGRESS_UPLOAD_PATH,
    RESERVATION_PATH,
];

fn sign_social_with_nonces(
    ctx: &DeviceContext,
    body: &[u8],
    now_ms: u64,
    path: &str,
    nonces: Option<&SignNonces>,
) -> Result<(String, BTreeMap<String, String>), SmsError> {
    if !SOCIAL_ALLOWED_PATHS.contains(&path) {
        return Err(SmsError::new("不支持的 JSON 接口"));
    }
    let seconds = now_ms / 1000;
    if seconds > u32::MAX as u64 {
        return Err(SmsError::new(sign::SIGN_ERROR));
    }
    let mut params: BTreeMap<String, String> = ctx.params.clone();
    params.remove("tt_data");
    params.insert("ts".to_string(), seconds.to_string());
    let body_digest = sign::md5_bytes(body);
    let mut final_query = String::new();
    let mut rticket = String::new();
    let mut found = false;
    for offset in 0..256u64 {
        let ticket = (now_ms + offset).to_string();
        params.insert("_rticket".to_string(), ticket.clone());
        let query = sign::urlencode_sorted(&params);
        let qd = sign::sm3_bytes(query.as_bytes());
        let sel = sign::selector(&qd, &body_digest, seconds).map_err(SmsError::new)?;
        if (sel & 15) % 3 == 2 {
            final_query = query;
            rticket = ticket;
            found = true;
            break;
        }
    }
    if !found {
        return Err(SmsError::new(sign::SIGN_ERROR));
    }
    let generated;
    let n = match nonces {
        Some(n) => n,
        None => {
            generated = SignNonces::random();
            &generated
        }
    };
    let query_bytes = final_query.as_bytes();
    let mut headers = passport_components(query_bytes, body, seconds, n)?;
    let device_id = params.get("device_id").cloned().ok_or_else(|| SmsError::new("账号设备配置不匹配"))?;
    headers.insert(
        "X-Medusa".to_string(),
        sign::medusa_with_nonces(query_bytes, body, seconds, &device_id, n.medusa_nonces, "7.3.9.32")
            .map_err(SmsError::new)?,
    );
    headers.insert("User-Agent".to_string(), ctx.user_agent.clone());
    headers.insert("Accept".to_string(), "application/json".to_string());
    headers.insert("Content-Type".to_string(), "application/json; charset=utf-8".to_string());
    headers.insert("X-SS-DP".to_string(), "8662".to_string());
    headers.insert("X-SS-REQ-TICKET".to_string(), rticket);
    if matches!(path, "/novel/commentapi/comment/add/v1/" | "/novel/commentapi/reply/add/v1/") {
        headers.insert("comment-source".to_string(), "4".to_string());
        headers.insert("server-channel".to_string(), "18".to_string());
    }
    Ok((format!("{}{}?{}", sign::ORIGIN, path, final_query), headers))
}

const LIBRARY_ALLOWED_PATHS: [&str; 4] = [
    FAVORITES_PATH,
    HISTORY_LIST_PATH,
    FOLLOWING_READ_PATH,
    RESERVATIONS_LIST_PATH,
];

fn signed_library_get_with_nonces(
    ctx: &DeviceContext,
    path: &str,
    extra: Option<&BTreeMap<String, String>>,
    now_ms: u64,
    nonces: Option<&SignNonces>,
) -> Result<(String, Vec<u8>, BTreeMap<String, String>), SmsError> {
    if !LIBRARY_ALLOWED_PATHS.contains(&path) {
        return Err(SmsError::new("不支持的云片单操作"));
    }
    let seconds = now_ms / 1000;
    if seconds > u32::MAX as u64 {
        return Err(SmsError::new(sign::SIGN_ERROR));
    }
    let mut params: BTreeMap<String, String> = ctx.params.clone();
    params.remove("tt_data");
    if let Some(extra) = extra {
        for (k, v) in extra {
            params.insert(k.clone(), v.clone());
        }
    }
    params.insert("ts".to_string(), seconds.to_string());
    let body: Vec<u8> = Vec::new();
    let body_digest = [0u8; 16];
    let mut final_query = String::new();
    let mut rticket = String::new();
    let mut found = false;
    for offset in 0..256u64 {
        let ticket = (now_ms + offset).to_string();
        params.insert("_rticket".to_string(), ticket.clone());
        let query = sign::urlencode_sorted(&params);
        let qd = sign::sm3_bytes(query.as_bytes());
        let sel = sign::selector(&qd, &body_digest, seconds).map_err(SmsError::new)?;
        if (sel & 15) % 3 == 2 {
            final_query = query;
            rticket = ticket;
            found = true;
            break;
        }
    }
    if !found {
        return Err(SmsError::new(sign::SIGN_ERROR));
    }
    let generated;
    let n = match nonces {
        Some(n) => n,
        None => {
            generated = SignNonces::random();
            &generated
        }
    };
    let query_bytes = final_query.as_bytes();
    let mut headers = passport_components(query_bytes, &body, seconds, n)?;
    let device_id = params.get("device_id").cloned().ok_or_else(|| SmsError::new("账号设备配置不匹配"))?;
    headers.insert(
        "X-Medusa".to_string(),
        sign::medusa_with_nonces(query_bytes, &body, seconds, &device_id, n.medusa_nonces, "7.3.9.32")
            .map_err(SmsError::new)?,
    );
    headers.insert("User-Agent".to_string(), ctx.user_agent.clone());
    headers.insert(
        "Accept".to_string(),
        "application/json; charset=utf-8,application/x-protobuf".to_string(),
    );
    headers.insert("Accept-Encoding".to_string(), "gzip".to_string());
    headers.insert(
        "Content-Type".to_string(),
        "application/x-www-form-urlencoded; charset=UTF-8".to_string(),
    );
    headers.insert("X-SS-DP".to_string(), "8662".to_string());
    headers.insert("X-SS-REQ-TICKET".to_string(), rticket);
    headers.insert("X-TT-Request-Tag".to_string(), "t=0;n=1".to_string());
    headers.insert(
        "X-TT-Trace-Id".to_string(),
        format!("00-{}-{}-01", hex::encode(n.trace_a), hex::encode(n.trace_b)),
    );
    headers.insert("Passport-SDK-Version".to_string(), "5051452".to_string());
    headers.insert("Sdk-Version".to_string(), "2".to_string());
    headers.insert("X-XS-From-Web".to_string(), "0".to_string());
    headers.insert("X-VC-Bdturing-SDK-Version".to_string(), "4.0.3.cn".to_string());
    headers.insert("lc".to_string(), "101".to_string());
    headers.insert("X-TT-Store-Region".to_string(), "cn".to_string());
    headers.insert("X-TT-Store-Region-Src".to_string(), "did".to_string());
    for (k, v) in sign::region_headers(&ctx.cookies) {
        headers.insert(k.to_string(), v);
    }
    Ok((format!("{}{}?{}", sign::ORIGIN, path, final_query), body, headers))
}

fn strict_b64_decode(s: &str) -> Option<Vec<u8>> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=')) {
        return None;
    }
    B64.decode(s.as_bytes()).ok()
}

fn reading_minimal_headers(headers: &BTreeMap<String, String>) -> Result<BTreeMap<String, String>, SmsError> {
    let mut out = BTreeMap::new();
    for (k, v) in headers {
        let lower = k.to_ascii_lowercase();
        if matches!(lower.as_str(), "x-gorgon" | "x-argus" | "x-ladon" | "x-ss-stub" | "x-tt-trace-id") {
            continue;
        }
        if out.keys().any(|existing: &String| existing.to_ascii_lowercase() == lower) {
            return Err(SmsError::new("收藏签名头重复，尚未发送"));
        }
        out.insert(k.clone(), v.clone());
    }
    let time_key = out
        .keys()
        .find(|k| k.eq_ignore_ascii_case("x-khronos"))
        .cloned()
        .ok_or_else(|| SmsError::new("收藏签名版本异常，尚未发送"))?;
    let medusa_key = out
        .keys()
        .find(|k| k.eq_ignore_ascii_case("x-medusa"))
        .cloned()
        .ok_or_else(|| SmsError::new("收藏签名版本异常，尚未发送"))?;
    let seconds = out
        .get(&time_key)
        .and_then(|v| v.parse::<u32>().ok())
        .ok_or_else(|| SmsError::new("收藏签名时间异常，尚未发送"))?;
    let raw = strict_b64_decode(out.get(&medusa_key).map(String::as_str).unwrap_or(""))
        .ok_or_else(|| SmsError::new("收藏签名版本异常，尚未发送"))?;
    let mask_base = seconds.to_le_bytes();
    let mut mask = [0u8; 20];
    for i in 0..5 {
        mask[i * 4..i * 4 + 4].copy_from_slice(&mask_base);
    }
    if raw.len() < 272 {
        return Err(SmsError::new("收藏签名版本异常，尚未发送"));
    }
    for i in 0..20 {
        if raw[i] ^ mask[i] != MEDUSA_VERSION[i] {
            return Err(SmsError::new("收藏签名版本异常，尚未发送"));
        }
    }
    let mut replaced = Vec::with_capacity(raw.len());
    for i in 0..20 {
        replaced.push(READ_MEDUSA_FRAME[i] ^ mask[i]);
    }
    replaced.extend_from_slice(&raw[20..]);
    out.insert(medusa_key, B64.encode(replaced));
    Ok(out)
}

fn prepare_reading_json(
    ctx: &DeviceContext,
    body: &[u8],
    now_ms: u64,
    path: &str,
    nonces: Option<&SignNonces>,
) -> Result<(String, BTreeMap<String, String>), SmsError> {
    let (origin_url, headers) = sign_social_with_nonces(ctx, body, now_ms, path, nonces)?;
    let query = route_query(&origin_url, path, "收藏签名路由异常，尚未发送")?;
    let headers = reading_minimal_headers(&headers)?;
    Ok((format!("https://{}{}?{}", FAVORITES_HOST, path, query), headers))
}

fn live_headers(
    transport: &AccountTransport,
    signed: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    build_request_headers(signed, transport.cookies(), transport.token())
}

// ---------------------------------------------------------------------------
// 写操作记账（DPAPI 加密，最多 512 行）
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
struct MembershipRow {
    account: String,
    request_id: String,
    series_id: String,
    favorite: bool,
    state: String,
    at: f64,
}

impl MembershipRow {
    fn to_json(&self) -> Value {
        json!({
            "account": self.account,
            "requestId": self.request_id,
            "seriesId": self.series_id,
            "favorite": self.favorite,
            "state": self.state,
            "at": self.at,
        })
    }

    fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let account = obj.get("account")?.as_str()?.to_string();
        let request_id = obj.get("requestId")?.as_str()?.to_string();
        let series_id = obj.get("seriesId")?.as_str()?.to_string();
        let favorite = obj.get("favorite")?.as_bool()?;
        let state = obj.get("state")?.as_str()?.to_string();
        let at = match obj.get("at")? {
            Value::Number(n) => n.as_f64()?,
            _ => return None,
        };
        if !valid_hex64(&account)
            || !valid_request_id(&request_id)
            || !valid_identity23(&series_id)
            || !MEMBERSHIP_STATES.contains(&state.as_str())
            || !at.is_finite()
            || !(0.0..=4_102_444_800.0).contains(&at)
        {
            return None;
        }
        Some(Self { account, request_id, series_id, favorite, state, at })
    }
}

fn journal_path(device_path: &Path, name: &str) -> PathBuf {
    device_path.with_file_name(name)
}

fn journal_read(path: &Path) -> Result<Vec<MembershipRow>, SmsError> {
    let fail = || SmsError::new("无法读取待确认收藏记录，未发送新的操作");
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(fail()),
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > (JOURNAL_LIMIT + 4096) as u64 {
        return Err(fail());
    }
    let raw = fs::read(path).map_err(|_| fail())?;
    let decrypted = dpapi::unprotect(&raw).ok_or_else(fail)?;
    let value: Value = serde_json::from_slice(&decrypted).map_err(|_| fail())?;
    let obj = value.as_object().ok_or_else(fail)?;
    if obj.get("version").and_then(Value::as_i64) != Some(1) {
        return Err(fail());
    }
    let rows = obj.get("attempts").and_then(Value::as_array).ok_or_else(fail)?;
    if rows.len() > JOURNAL_ROWS_MAX {
        return Err(fail());
    }
    let mut out = Vec::with_capacity(rows.len());
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for row in rows {
        let parsed = MembershipRow::from_json(row).ok_or_else(fail)?;
        if !seen.insert((parsed.account.clone(), parsed.request_id.clone())) {
            return Err(fail());
        }
        out.push(parsed);
    }
    Ok(out)
}

fn journal_write(path: &Path, rows: &[MembershipRow]) -> Result<(), SmsError> {
    let fail = || SmsError::new("无法保存收藏操作记录，请先核对手机片单");
    if rows.len() > JOURNAL_ROWS_MAX {
        return Err(SmsError::new("待确认收藏记录过多，请先核对已有操作"));
    }
    let value = json!({
        "version": 1,
        "attempts": rows.iter().map(MembershipRow::to_json).collect::<Vec<_>>(),
    });
    let raw = serde_json::to_vec(&value).map_err(|_| fail())?;
    if raw.is_empty() || raw.len() > JOURNAL_LIMIT {
        return Err(SmsError::new("收藏记录过大，未发送新的操作"));
    }
    let encrypted = dpapi::protect(&raw).ok_or_else(fail)?;
    let temporary = path.with_extension("tmp");
    if let Ok(meta) = fs::symlink_metadata(&temporary) {
        if meta.file_type().is_symlink() {
            return Err(fail());
        }
    }
    let write_result = (|| -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = fs::File::create(&temporary)?;
        file.write_all(&encrypted)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temporary);
        return Err(fail());
    }
    Ok(())
}

fn is_terminal(state: &str) -> bool {
    TERMINAL.contains(&state)
}

fn journal_begin(
    path: &Path,
    account: &str,
    request_id: &str,
    series_id: &str,
    favorite: bool,
    now_secs: f64,
) -> Result<(MembershipRow, bool), SmsError> {
    let rows = journal_read(path)?;
    for row in &rows {
        if row.account != account {
            continue;
        }
        if row.request_id == request_id {
            if row.series_id != series_id || row.favorite != favorite {
                return Err(SmsError::new("操作标识已使用，请重新选择收藏操作"));
            }
            return Ok((row.clone(), false));
        }
    }
    for row in &rows {
        if row.account == account && row.series_id == series_id && !is_terminal(&row.state) {
            return Ok((row.clone(), false));
        }
    }
    let pending: Vec<MembershipRow> = rows.iter().filter(|r| !is_terminal(&r.state)).cloned().collect();
    let mut terminal: Vec<MembershipRow> = rows.iter().filter(|r| is_terminal(&r.state)).cloned().collect();
    terminal.sort_by(|a, b| a.at.partial_cmp(&b.at).unwrap_or(std::cmp::Ordering::Equal));
    if terminal.len() > 256 {
        terminal = terminal.split_off(terminal.len() - 256);
    }
    let row = MembershipRow {
        account: account.to_string(),
        request_id: request_id.to_string(),
        series_id: series_id.to_string(),
        favorite,
        state: "unknown".to_string(),
        at: now_secs,
    };
    let mut combined = pending;
    combined.extend(terminal);
    combined.push(row.clone());
    journal_write(path, &combined)?;
    Ok((row, true))
}

fn journal_finish(
    path: &Path,
    account: &str,
    request_id: &str,
    state: &str,
) -> Result<MembershipRow, SmsError> {
    if !MEMBERSHIP_STATES.contains(&state) {
        return Err(SmsError::new("收藏结果无效"));
    }
    let mut rows = journal_read(path)?;
    if let Some(index) = rows.iter().position(|r| r.account == account && r.request_id == request_id) {
        rows[index].state = state.to_string();
        let updated = rows[index].clone();
        journal_write(path, &rows)?;
        return Ok(updated);
    }
    Err(SmsError::new("没有找到此账号的收藏操作记录"))
}

fn journal_find(path: &Path, account: &str, request_id: &str) -> Result<Option<MembershipRow>, SmsError> {
    let rows = journal_read(path)?;
    Ok(rows.into_iter().find(|r| r.account == account && r.request_id == request_id))
}

fn journal_pending(path: &Path, account: &str) -> Result<Vec<MembershipRow>, SmsError> {
    let rows = journal_read(path)?;
    Ok(rows.into_iter().filter(|r| r.account == account && !is_terminal(&r.state)).collect())
}

#[derive(Clone, Copy)]
enum MembershipKind {
    Favorite,
    Reservation,
    Following,
}

fn membership_message(kind: MembershipKind, state: &str) -> &'static str {
    match (kind, state) {
        (MembershipKind::Favorite, "verified") => "已确认手机收藏状态。",
        (MembershipKind::Favorite, "rejected") => "红果未接受此次操作，桌面收藏保持原样。",
        (MembershipKind::Favorite, "unknown") => "手机收藏结果尚未确认，请先核对，勿重复提交。",
        (MembershipKind::Favorite, _) => "操作已提交，正在等待读取手机收藏核对。",
        (MembershipKind::Reservation, "verified") => "已读取确认手机预约状态。",
        (MembershipKind::Reservation, "rejected") => "红果未接受此次预约操作。",
        (MembershipKind::Reservation, "unknown") => "预约结果尚未确认，请先核对，勿重复提交。",
        (MembershipKind::Reservation, _) => "预约已提交，等待手机片单确认。",
        (MembershipKind::Following, "verified") => "已读取确认手机追更状态。",
        (MembershipKind::Following, "rejected") => "红果未接受此次追更操作。",
        (MembershipKind::Following, "unknown") => "追更结果尚未确认，请先核对，勿重复提交。",
        (MembershipKind::Following, _) => "追更操作已提交，等待手机片单确认。",
    }
}

/// 单个收藏/预约/追更操作的回执（只含状态与固定文案）。
#[derive(Clone, Debug, PartialEq)]
pub struct MembershipReceipt {
    pub request_id: String,
    pub target_id: String,
    pub wanted: bool,
    pub state: String,
    pub message: String,
}

fn public_receipt(kind: MembershipKind, row: &MembershipRow) -> MembershipReceipt {
    MembershipReceipt {
        request_id: row.request_id.clone(),
        target_id: row.series_id.clone(),
        wanted: row.favorite,
        state: row.state.clone(),
        message: membership_message(kind, &row.state).to_string(),
    }
}

// ---------------------------------------------------------------------------
// 云收藏
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct FavoriteItem {
    pub series_id: String,
    pub title: String,
    pub cover: String,
    pub episode_count: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FavoritesPage {
    pub items: Vec<FavoriteItem>,
    pub complete: bool,
    pub has_more: bool,
}

fn read_favorites_raw(
    transport: &mut AccountTransport,
    now_ms: u64,
    nonces: Option<&SignNonces>,
) -> Result<Value, SmsError> {
    let ctx = transport
        .context_ref()
        .ok_or_else(|| SmsError::new("账号设备尚未准备好，请稍后重试"))?
        .clone();
    let (origin_url, body, headers) = signed_library_get_with_nonces(&ctx, FAVORITES_PATH, None, now_ms, nonces)?;
    if !body.is_empty() {
        return Err(SmsError::new("手机收藏请求格式异常"));
    }
    let prefix = format!("{}{}?", sign::ORIGIN, FAVORITES_PATH);
    if !origin_url.starts_with(&prefix) {
        return Err(SmsError::new("手机收藏请求格式异常"));
    }
    let url = format!(
        "https://{}{}?{}",
        FAVORITES_HOST,
        FAVORITES_PATH,
        &origin_url[prefix.len()..]
    );
    let full_headers = live_headers(transport, &headers);
    let errors = CloudErrors {
        timeout: "手机收藏读取超时，请稍后手动重试",
        connect: "手机收藏连接失败，请稍后手动重试",
        status: "手机收藏暂时无法读取，请稍后重试",
        too_large: "手机收藏响应超出限制，请稍后重试",
        parse: "手机收藏返回了无法识别的内容",
        format: "手机收藏响应格式异常",
    };
    check_url_roundtrip(&url, "手机收藏请求编码发生变化，已停止读取")?;
    let root = transport.cloud_exchange(Method::GET, &url, None, &full_headers, &errors)?;
    if response_has_code(&root, "1009") {
        return Err(SmsError::with_code(
            "手机收藏读取未获授权，请稍后重试；当前登录已保留。",
            Some("1009".to_string()),
        ));
    }
    Ok(root)
}

fn parse_favorites_root(root: &Value) -> Result<FavoritesPage, SmsError> {
    if classify_response(root) != "acknowledged" {
        return Err(SmsError::new("手机收藏读取未完成，请稍后重试。"));
    }
    let Some(data) = root.get("data") else {
        return Err(SmsError::new("手机收藏格式尚未识别"));
    };
    let rows: &Vec<Value>;
    let data_obj = data.as_object();
    if let Some(arr) = data.as_array() {
        rows = arr;
    } else if let Some(obj) = data_obj {
        let mut found = None;
        for key in [
            // 线上 `bookshelf/video/list/v` 实际返回 data.video_shelf_info（元素只含 series_id 等书架字段）
            "video_shelf_info",
            "bookshelf_video_list",
            "bookshelf_list",
            "video_list",
            "video_shelf_list",
            "books",
            "data_list",
            "list",
            "items",
        ] {
            if let Some(Value::Array(arr)) = obj.get(key) {
                found = Some(arr);
                break;
            }
        }
        match found {
            Some(arr) => rows = arr,
            None => {
                return Err(SmsError::new("手机收藏格式尚未识别"));
            }
        }
    } else {
        return Err(SmsError::new("手机收藏格式尚未识别"));
    }
    let mut has_more = false;
    let mut more_valid = true;
    if let Some(obj) = data_obj {
        match obj.get("has_more") {
            None | Some(Value::Null) => {}
            Some(Value::Bool(b)) => has_more = *b,
            Some(Value::Number(n)) if int_value(&Value::Number(n.clone())) == Some(1) => has_more = true,
            Some(Value::Number(n)) if int_value(&Value::Number(n.clone())) == Some(0) => {}
            Some(_) => more_valid = false,
        }
    }
    let mut items: Vec<FavoriteItem> = Vec::new();
    let mut unsupported = 0usize;
    for row in rows {
        let Some(item_obj) = row.as_object() else {
            unsupported += 1;
            continue;
        };
        let book_map = ["book_info", "book_data", "video_info", "video_data", "series_info", "video_detail", "book"]
            .iter()
            .find_map(|key| item_obj.get(*key).and_then(Value::as_object))
            .unwrap_or(item_obj);
        let mut sid = String::new();
        for key in ["book_id_str", "book_id", "series_id", "series_id_str", "video_id", "videoId"] {
            let candidate = book_map.get(key).or_else(|| item_obj.get(key));
            let id = identity23_value(candidate);
            if !id.is_empty() {
                sid = id;
                break;
            }
        }
        if sid.is_empty() {
            unsupported += 1;
            continue;
        }
        let mut title = String::new();
        for key in ["series_title", "title", "book_name", "name", "video_title"] {
            title = text_value(book_map.get(key).or_else(|| item_obj.get(key)), 200);
            if !title.is_empty() {
                break;
            }
        }
        // 线上收藏条目只含 series_id，标题/封面/集数由应用层补充；缺标题不算格式异常。
        let mut cover = String::new();
        for key in [
            "series_cover",
            "cover",
            "book_cover",
            "thumb_url",
            "cover_url",
            "video_cover",
            "poster_url",
            "horizontal_cover",
        ] {
            cover = text_value(book_map.get(key).or_else(|| item_obj.get(key)), 8192);
            if !cover.is_empty() {
                break;
            }
        }
        let mut episode_count = 0u32;
        for key in ["episode_cnt", "episode_count", "serial_count", "total_episode_count", "chapter_count", "episode_num"] {
            if let Some(v) = book_map.get(key).or_else(|| item_obj.get(key)) {
                let parsed = match v {
                    Value::Number(n) => n.as_i64(),
                    Value::String(s) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => s.parse::<i64>().ok(),
                    _ => None,
                };
                if let Some(n) = parsed {
                    if (0..=100_000).contains(&n) {
                        episode_count = n as u32;
                        break;
                    }
                }
            }
        }
        if items.iter().any(|it| it.series_id == sid) {
            continue;
        }
        items.push(FavoriteItem { series_id: sid, title, cover, episode_count });
    }
    let complete = unsupported == 0 && more_valid && !has_more;
    Ok(FavoritesPage { items, complete, has_more })
}

/// 读取云收藏列表（单次 GET，不采纳响应 cookie/token）。
pub fn fetch_favorites(transport: &mut AccountTransport, now_ms: Option<u64>) -> Result<FavoritesPage, SmsError> {
    transport.require_authenticated()?;
    let root = read_favorites_raw(transport, resolve_now(now_ms), None)?;
    parse_favorites_root(&root)
}

fn favorite_body(series_id: &str, wanted: bool, now_ms: u64) -> Result<Vec<u8>, SmsError> {
    if !valid_identity23(series_id) {
        return Err(SmsError::new("剧集标识无效，请重新打开剧集"));
    }
    if !(MIN_MS..=MAX_MS).contains(&now_ms) {
        return Err(SmsError::new("系统时间异常，尚未更改手机收藏"));
    }
    let body = json!({
        "is_cancelled": false,
        "update_bookshelf_video_list": [{
            "book_id": series_id,
            "book_type": 2,
            "modify_time": now_ms,
            "video_shelf_operate_type": if wanted { 0 } else { 1 },
        }],
        "shark_extra": {
            "enter_from": "MainFragmentActivity",
            "previous_page": "",
            "page_list": "MainFragmentActivity",
            "is_active_behavior": "true",
            "inactive_type": "0",
        },
    });
    serde_json::to_vec(&body).map_err(|_| SmsError::new("收藏操作参数无效"))
}

/// 单次云收藏写操作：先写入本地记账，再发送一次；不做自动重试。
#[allow(clippy::too_many_arguments)]
pub fn favorite_change(
    transport: &mut AccountTransport,
    device_path: &Path,
    series_id: &str,
    wanted: bool,
    request_id: &str,
    now_ms: Option<u64>,
) -> Result<MembershipReceipt, SmsError> {
    if !valid_identity23(series_id) {
        return Err(SmsError::new("剧集标识无效，请重新打开剧集"));
    }
    if !valid_request_id(request_id) {
        return Err(SmsError::new("收藏操作标识无效"));
    }
    let now_ms = resolve_now(now_ms);
    let (ctx, uid) = auth_context(transport)?;
    let account = account_binding(&ctx, &uid)?;
    let payload = favorite_body(series_id, wanted, now_ms)?;
    let body = gzip6(&payload)?;
    let (url, mut headers) = prepare_reading_json(&request_context(&ctx), &body, now_ms, FAVORITE_UPDATE_PATH, None)?;
    headers.insert("Content-Encoding".to_string(), "gzip".to_string());
    headers.insert("X-Reading-Request".to_string(), random_reading_request(now_ms));
    let full_headers = live_headers(transport, &headers);
    check_url_roundtrip(&url, "收藏请求编码异常，尚未发送")?;
    let path = journal_path(device_path, FAVORITE_JOURNAL_FILE);
    let (row, send) = journal_begin(&path, &account, request_id, series_id, wanted, now_ms as f64 / 1000.0)?;
    if !send {
        return Ok(public_receipt(MembershipKind::Favorite, &row));
    }
    let errors = CloudErrors {
        timeout: "手机服务请求超时，结果尚未确认；请勿连续重复提交",
        connect: "手机服务连接失败，请稍后重试",
        status: "手机服务暂不可用，请稍后重试",
        too_large: "手机收藏响应超出限制，请稍后重试",
        parse: "手机收藏返回了无法识别的内容",
        format: "手机收藏响应格式异常",
    };
    let result = match transport.cloud_exchange(Method::POST, &url, Some(&body), &full_headers, &errors) {
        Ok(root) => classify_response(&root).to_string(),
        Err(_) => "unknown".to_string(),
    };
    match journal_finish(&path, &account, request_id, &result) {
        Ok(updated) => Ok(public_receipt(MembershipKind::Favorite, &updated)),
        Err(_) => Ok(public_receipt(MembershipKind::Favorite, &row)),
    }
}

/// 通过一次完整收藏列表读取核对未决收藏操作。
pub fn favorite_reconcile(
    transport: &mut AccountTransport,
    device_path: &Path,
    request_id: &str,
) -> Result<MembershipReceipt, SmsError> {
    if !valid_request_id(request_id) {
        return Err(SmsError::new("收藏操作标识无效"));
    }
    let (ctx, uid) = auth_context(transport)?;
    let account = account_binding(&ctx, &uid)?;
    let path = journal_path(device_path, FAVORITE_JOURNAL_FILE);
    let row = journal_find(&path, &account, request_id)?
        .ok_or_else(|| SmsError::new("没有找到此账号的收藏操作记录"))?;
    if matches!(row.state.as_str(), "verified" | "rejected") {
        return Ok(public_receipt(MembershipKind::Favorite, &row));
    }
    let page = fetch_favorites(transport, None)?;
    let observed = if page.complete {
        Some(page.items.iter().any(|it| it.series_id == row.series_id))
    } else {
        None
    };
    if observed == Some(row.favorite) {
        if let Ok(updated) = journal_finish(&path, &account, request_id, "verified") {
            return Ok(public_receipt(MembershipKind::Favorite, &updated));
        }
    }
    Ok(public_receipt(MembershipKind::Favorite, &row))
}

/// 当前账号尚未确认的收藏操作。
pub fn favorite_pending(
    transport: &AccountTransport,
    device_path: &Path,
) -> Result<Vec<MembershipReceipt>, SmsError> {
    let (ctx, uid) = auth_context(transport)?;
    let account = account_binding(&ctx, &uid)?;
    let path = journal_path(device_path, FAVORITE_JOURNAL_FILE);
    Ok(journal_pending(&path, &account)?
        .iter()
        .map(|r| public_receipt(MembershipKind::Favorite, r))
        .collect())
}

// ---------------------------------------------------------------------------
// 预约与手机片单（预约分区）
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct ReservationItem {
    pub series_id: String,
    pub title: String,
    pub cover: String,
    pub episode_count: u32,
    pub reservation_id: String,
    pub online: bool,
    pub note: String,
    pub publish_at: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ReservationPage {
    pub kind: String,
    pub online: bool,
    pub offset: i64,
    pub items: Vec<ReservationItem>,
    pub has_more: bool,
    pub next_offset: i64,
    pub unsupported_count: usize,
}

fn validate_optional_query(offset: i64, online: bool) -> Result<(), SmsError> {
    if !(0..=2000).contains(&offset) {
        return Err(SmsError::new("手机片单分页参数无效"));
    }
    let _ = online;
    Ok(())
}

fn reservations_query(offset: i64, online: bool) -> BTreeMap<String, String> {
    let mut q = BTreeMap::new();
    q.insert("limit".to_string(), "20".to_string());
    q.insert("offset".to_string(), offset.to_string());
    q.insert("subscribe_offset".to_string(), offset.to_string());
    q.insert("tab_type".to_string(), "13".to_string());
    q.insert("subscribe_order_type".to_string(), "0".to_string());
    q.insert("swipe_type".to_string(), "0".to_string());
    q.insert("need_calendar_schema".to_string(), "false".to_string());
    q.insert("is_online".to_string(), if online { "true" } else { "false" }.to_string());
    q
}

fn prepare_reservations_list(
    ctx: &DeviceContext,
    offset: i64,
    online: bool,
    now_ms: u64,
    nonces: Option<&SignNonces>,
) -> Result<(String, BTreeMap<String, String>), SmsError> {
    let fields = reservations_query(offset, online);
    let filtered = request_context(ctx);
    let (origin_url, body, headers) =
        signed_library_get_with_nonces(&filtered, RESERVATIONS_LIST_PATH, Some(&fields), now_ms, nonces)?;
    if !body.is_empty() {
        return Err(SmsError::new("手机片单请求路由异常"));
    }
    let query = route_query(&origin_url, RESERVATIONS_LIST_PATH, "手机片单请求路由异常")?;
    for (k, v) in &fields {
        let pair = format!(
            "{}={}",
            sign::quote_plus(k),
            sign::quote_plus(v)
        );
        if query.split('&').filter(|p| *p == pair).count() != 1 {
            return Err(SmsError::new("手机片单请求参数异常"));
        }
    }
    let headers = reading_minimal_headers(&headers)?;
    Ok((
        format!("https://{}{}?{}", FAVORITES_HOST, RESERVATIONS_LIST_PATH, query),
        headers,
    ))
}

fn parse_reservations_page(root: &Value, offset: i64, online: bool) -> Result<ReservationPage, SmsError> {
    validate_optional_query(offset, online)?;
    if classify_response(root) != "acknowledged" {
        return Err(SmsError::new("手机片单读取未完成，原列表和登录保持原样。"));
    }
    let Some(data) = root.get("data").and_then(Value::as_object) else {
        return Err(SmsError::new("手机片单读取未完成，原列表和登录保持原样。"));
    };
    let rows = match data.get("subscribe_items") {
        Some(Value::Array(arr)) if arr.len() <= 200 => arr,
        _ => return Err(SmsError::new("手机片单格式尚未识别")),
    };
    let more = match data.get("has_more") {
        Some(Value::Bool(b)) => *b,
        _ => return Err(SmsError::new("手机片单格式尚未识别")),
    };
    let nxt = data.get("next_offset");
    if more {
        let Some(nxt) = nxt.and_then(int_value) else {
            return Err(SmsError::new("手机片单分页没有前进"));
        };
        if rows.is_empty() || !(offset < nxt && nxt <= 2000) {
            return Err(SmsError::new("手机片单分页没有前进"));
        }
    }
    let next_offset = if more { nxt.and_then(int_value).unwrap_or(offset) } else { offset };
    let mut items: Vec<ReservationItem> = Vec::new();
    let mut unsupported = 0usize;
    for row in rows {
        let Some(row_obj) = row.as_object() else {
            return Err(SmsError::new("手机片单条目格式异常"));
        };
        let has_subscribed = match row_obj.get("has_subscribed") {
            Some(Value::Bool(b)) => *b,
            _ => return Err(SmsError::new("预约状态未确认，原列表保持原样。")),
        };
        let row_online = match row_obj.get("is_online") {
            Some(Value::Bool(b)) => *b,
            _ => return Err(SmsError::new("预约状态未确认，原列表保持原样。")),
        };
        if !has_subscribed {
            unsupported += 1;
            continue;
        }
        if row_online != online {
            return Err(SmsError::new("预约分区不匹配，请重新读取"));
        }
        let detail = row_obj.get("subscribe_data").and_then(Value::as_object);
        let detail_map = detail;
        let series_candidate = detail_map
            .and_then(|d| d.get("series_id"))
            .or_else(|| row_obj.get("item_id"));
        let sid = identity23_value(series_candidate);
        if sid.is_empty() {
            unsupported += 1;
            continue;
        }
        let video_detail = detail_map.and_then(|d| d.get("video_detail")).and_then(Value::as_object);
        let title_val = or_truthy(&[
            video_detail.and_then(|v| v.get("series_title")),
            detail_map.and_then(|d| d.get("title")),
            row_obj.get("name"),
        ]);
        let title = text_value(title_val, 200);
        if title.is_empty() {
            return Err(SmsError::new("手机片单剧集资料不完整"));
        }
        let cover_val = or_truthy(&[
            video_detail.and_then(|v| v.get("series_cover")),
            detail_map.and_then(|d| d.get("cover")),
            row_obj.get("cover"),
        ]);
        let cover = text_value(cover_val, 8192);
        let count_val = video_detail
            .and_then(|v| v.get("episode_cnt"))
            .or_else(|| detail_map.and_then(|d| d.get("episode_cnt")));
        let episode_count = match count_val.and_then(int_value) {
            Some(n) if (0..=100_000).contains(&n) => n as u32,
            _ => 0,
        };
        let reservation_id = identity23_value(row_obj.get("item_id"));
        let stamp_val = or_truthy(&[
            row_obj.get("schedule_publish_time"),
            row_obj.get("expected_publish_time"),
        ]);
        let publish_at = match stamp_val.and_then(int_value) {
            Some(n) if (946_684_800..=4_102_444_800).contains(&n) => Some(n as u64),
            _ => None,
        };
        let note = text_value(row_obj.get("expected_rec_text"), 200);
        let item = ReservationItem {
            series_id: sid.clone(),
            title,
            cover,
            episode_count,
            reservation_id: reservation_id.clone(),
            online,
            note,
            publish_at,
        };
        if let Some(existing) = items.iter_mut().find(|it| it.series_id == sid) {
            if existing.reservation_id != item.reservation_id {
                unsupported += 1;
            }
            *existing = item;
        } else {
            items.push(item);
        }
    }
    if !rows.is_empty() && items.is_empty() && unsupported == 0 {
        return Err(SmsError::new("手机片单条目尚未识别"));
    }
    Ok(ReservationPage {
        kind: "reservations".to_string(),
        online,
        offset,
        items,
        has_more: more,
        next_offset,
        unsupported_count: unsupported,
    })
}

/// 读取手机片单的预约分区（离线/在线）。
pub fn fetch_reservations(
    transport: &mut AccountTransport,
    offset: i64,
    online: bool,
) -> Result<ReservationPage, SmsError> {
    validate_optional_query(offset, online)?;
    let (ctx, _uid) = auth_context(transport)?;
    let now_ms = now_ms64();
    let (url, headers) = prepare_reservations_list(&ctx, offset, online, now_ms, None)?;
    let full_headers = live_headers(transport, &headers);
    let errors = CloudErrors {
        timeout: "手机片单暂未读取成功，原列表和登录保持原样。",
        connect: "手机片单暂未读取成功，原列表和登录保持原样。",
        status: "手机片单服务暂不可用，登录保持原样。",
        too_large: "手机片单响应超出限制",
        parse: "手机片单暂未读取成功，原列表和登录保持原样。",
        format: "手机片单读取未完成，原列表和登录保持原样。",
    };
    check_url_roundtrip(&url, "手机片单编码异常，未发送")?;
    let root = transport.cloud_exchange(Method::GET, &url, None, &full_headers, &errors)?;
    parse_reservations_page(&root, offset, online)
}

fn observed_reservation_with<F>(item_id: &str, mut read_page: F) -> Option<bool>
where
    F: FnMut(bool, i64) -> Result<ReservationPage, SmsError>,
{
    if !valid_identity19(item_id) {
        return None;
    }
    let mut remaining = 3usize;
    let mut complete = true;
    for online in [false, true] {
        let mut offset: i64 = 0;
        loop {
            if remaining == 0 {
                return None;
            }
            remaining -= 1;
            let page = read_page(online, offset).ok()?;
            if page.kind != "reservations" || page.online != online || page.offset != offset {
                return None;
            }
            for item in &page.items {
                let target = item.reservation_id.as_str();
                if !valid_identity19(target) {
                    complete = false;
                }
                if target == item_id {
                    return Some(true);
                }
            }
            if page.unsupported_count != 0 {
                complete = false;
            }
            if !page.has_more {
                break;
            }
            let nxt = page.next_offset;
            if !(offset < nxt && nxt <= 2000) {
                return None;
            }
            offset = nxt;
        }
    }
    if complete { Some(false) } else { None }
}

fn reservation_body(item_id: &str, reserved: bool) -> Value {
    // 与只读参考客户端 phone_reservation.py 保持一致：op_type 1 预约、2 取消，item_type 1。
    let op_type = if reserved { 1 } else { 2 };
    json!({
        "item_id": item_id,
        "item_type": 1,
        "op_type": op_type,
        "wish_list_all_del": 0,
        "shark_param": {
            "enter_from": "BulletActivity",
            "previous_page": "MainFragmentActivity",
            "page_list": "MainFragmentActivity,BulletActivity",
        },
    })
}

fn prepare_reservation_post(
    ctx: &DeviceContext,
    item_id: &str,
    reserved: bool,
    now_ms: u64,
    nonces: Option<&SignNonces>,
) -> Result<(String, BTreeMap<String, String>, Vec<u8>), SmsError> {
    if !(MIN_MS..=MAX_MS).contains(&now_ms) {
        return Err(SmsError::new("系统时间异常"));
    }
    let payload = serde_json::to_vec(&reservation_body(item_id, reserved))
        .map_err(|_| SmsError::new("预约参数无效，尚未提交"))?;
    let body = gzip6(&payload)?;
    let (origin_url, headers) =
        sign_social_with_nonces(&request_context(ctx), &body, now_ms, RESERVATION_PATH, nonces)?;
    let query = route_query(&origin_url, RESERVATION_PATH, "预约签名路由异常，尚未提交")?;
    let mut headers = reading_minimal_headers(&headers)?;
    headers.insert("Content-Encoding".to_string(), "gzip".to_string());
    Ok((
        format!("https://{}{}?{}", FAVORITES_HOST, RESERVATION_PATH, query),
        headers,
        body,
    ))
}

/// 单次预约写操作：写前记账、发送一次、不重试。
#[allow(clippy::too_many_arguments)]
pub fn reservation_change(
    transport: &mut AccountTransport,
    device_path: &Path,
    item_id: &str,
    reserved: bool,
    request_id: &str,
    now_ms: Option<u64>,
) -> Result<MembershipReceipt, SmsError> {
    if !valid_identity19(item_id) {
        return Err(SmsError::new("预约对象或目标状态无效"));
    }
    if !valid_request_id(request_id) {
        return Err(SmsError::new("预约操作标识无效"));
    }
    let now_ms = resolve_now(now_ms);
    let (ctx, uid) = auth_context(transport)?;
    let account = account_binding(&ctx, &uid)?;
    let (url, mut headers, body) = prepare_reservation_post(&ctx, item_id, reserved, now_ms, None)?;
    headers.insert("X-Reading-Request".to_string(), random_reading_request(now_ms));
    let full_headers = live_headers(transport, &headers);
    check_url_roundtrip(&url, "预约编码异常，尚未提交")?;
    let path = journal_path(device_path, RESERVATION_JOURNAL_FILE);
    let (row, send) = journal_begin(&path, &account, request_id, item_id, reserved, now_ms as f64 / 1000.0)?;
    if !send {
        return Ok(public_receipt(MembershipKind::Reservation, &row));
    }
    let errors = CloudErrors {
        timeout: "手机服务请求超时，结果尚未确认；请勿连续重复提交",
        connect: "手机服务连接失败，请稍后重试",
        status: "手机服务暂不可用，请稍后重试",
        too_large: "预约响应超出限制",
        parse: "手机服务返回了无法识别的内容",
        format: "手机服务响应格式异常",
    };
    let result = match transport.cloud_exchange(Method::POST, &url, Some(&body), &full_headers, &errors) {
        Ok(root) => classify_response(&root).to_string(),
        Err(_) => "unknown".to_string(),
    };
    match journal_finish(&path, &account, request_id, &result) {
        Ok(updated) => Ok(public_receipt(MembershipKind::Reservation, &updated)),
        Err(_) => Ok(public_receipt(MembershipKind::Reservation, &row)),
    }
}

fn reservation_reconcile_inner(
    transport: &mut AccountTransport,
    device_path: &Path,
    request_id: &str,
) -> Result<MembershipReceipt, SmsError> {
    if !valid_request_id(request_id) {
        return Err(SmsError::new("预约操作标识无效"));
    }
    let (ctx, uid) = auth_context(transport)?;
    let account = account_binding(&ctx, &uid)?;
    let path = journal_path(device_path, RESERVATION_JOURNAL_FILE);
    let row = journal_find(&path, &account, request_id)?
        .ok_or_else(|| SmsError::new("未找到当前账号的预约记录"))?;
    if matches!(row.state.as_str(), "verified" | "rejected") {
        return Ok(public_receipt(MembershipKind::Reservation, &row));
    }
    let observed = observed_reservation_with(&row.series_id, |online, offset| {
        fetch_reservations(transport, offset, online)
    });
    if observed == Some(row.favorite) {
        if let Ok(updated) = journal_finish(&path, &account, request_id, "verified") {
            return Ok(public_receipt(MembershipKind::Reservation, &updated));
        }
    }
    Ok(public_receipt(MembershipKind::Reservation, &row))
}

/// 核对未决预约操作：依次读取离线/在线预约分区（最多 3 页）。
pub fn reservation_reconcile(
    transport: &mut AccountTransport,
    device_path: &Path,
    request_id: &str,
) -> Result<MembershipReceipt, SmsError> {
    reservation_reconcile_inner(transport, device_path, request_id)
}

/// 当前账号尚未确认的预约操作。
pub fn reservation_pending(
    transport: &AccountTransport,
    device_path: &Path,
) -> Result<Vec<MembershipReceipt>, SmsError> {
    let (ctx, uid) = auth_context(transport)?;
    let account = account_binding(&ctx, &uid)?;
    let path = journal_path(device_path, RESERVATION_JOURNAL_FILE);
    Ok(journal_pending(&path, &account)?
        .iter()
        .map(|r| public_receipt(MembershipKind::Reservation, r))
        .collect())
}

// ---------------------------------------------------------------------------
// 追更
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct FollowingSeries {
    pub series_id: String,
    pub title: String,
    pub episode_count: u32,
    pub last_episode: Option<u32>,
    pub caught_up: Option<bool>,
    pub is_reference: bool,
    pub order: Option<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FollowingAlbum {
    pub album_id: String,
    pub title: String,
    pub items: Vec<FollowingSeries>,
    pub total_series: Option<u32>,
    pub caught_up: Option<bool>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FollowingPage {
    pub items: Vec<FollowingSeries>,
    pub albums: Vec<FollowingAlbum>,
    pub cursor: String,
    pub has_more: bool,
    pub unsupported_count: usize,
}

fn cursor_value(value: &str) -> Result<String, SmsError> {
    if value.chars().count() > 2048 || value.chars().any(|c| (c as u32) < 32 || c == '\u{7f}') {
        return Err(SmsError::new("追更分页位置无效，请重新读取"));
    }
    Ok(if value.is_empty() { "0".to_string() } else { value.to_string() })
}

fn parse_following_series(video: &Value) -> Result<FollowingSeries, SmsError> {
    let Some(obj) = video.as_object() else {
        return Err(SmsError::new("手机追更条目尚未识别"));
    };
    let common = obj.get("common");
    let expand = obj.get("expand");
    let sid = match obj.get("video_id") {
        Some(Value::String(s)) if valid_identity23(s) => s.clone(),
        _ => return Err(SmsError::new("手机追更剧集标识异常")),
    };
    let (Some(common_obj), Some(expand_obj)) = (common.and_then(Value::as_object), expand.and_then(Value::as_object))
    else {
        return Err(SmsError::new("手机追更剧集信息不完整"));
    };
    let title = match common_obj.get("title") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().chars().take(200).collect::<String>(),
        _ => return Err(SmsError::new("手机追更剧名或集数尚未识别")),
    };
    let total = match expand_obj.get("episode_cnt").and_then(int_value) {
        Some(n) if 0 < n && n <= 100_000 => n as u32,
        _ => return Err(SmsError::new("手机追更剧名或集数尚未识别")),
    };
    let last_episode = match expand_obj.get("latest_watched_vid_index").and_then(int_value) {
        Some(n) if 0 < n && n <= total as i64 => Some(n as u32),
        _ => None,
    };
    let caught_up = match expand_obj.get("has_watched_latest_episode") {
        Some(Value::Bool(b)) => Some(*b),
        _ => None,
    };
    Ok(FollowingSeries {
        series_id: sid,
        title,
        episode_count: total,
        last_episode,
        caught_up,
        is_reference: false,
        order: None,
    })
}

fn parse_following_page(root: &Value, previous: &str) -> Result<FollowingPage, SmsError> {
    let root_obj = root.as_object();
    let code_ok = root_obj.and_then(|o| o.get("code")).map(|v| py_str(v) == "0").unwrap_or(false);
    if !code_ok {
        return Err(SmsError::new("手机追更读取未完成，已保留上次记录"));
    }
    let Some(data) = root_obj.and_then(|o| o.get("data")).and_then(Value::as_object) else {
        return Err(SmsError::new("手机追更响应缺少数据"));
    };
    let error_ok = data.get("error_code").map(|v| py_str(v) == "0").unwrap_or(true);
    if !error_ok {
        return Err(SmsError::new("红果未接受此次追更读取，已保留上次记录"));
    }
    let rows = match data.get("mix_data") {
        Some(Value::Array(arr)) if arr.len() <= 200 => arr,
        _ => return Err(SmsError::new("手机追更格式尚未识别，已保留上次记录")),
    };
    let info = match data.get("comment_list_info").and_then(Value::as_object) {
        Some(obj) => obj,
        None => return Err(SmsError::new("手机追更格式尚未识别，已保留上次记录")),
    };
    let more = match info.get("has_more") {
        Some(Value::Bool(b)) => *b,
        _ => return Err(SmsError::new("手机追更格式尚未识别，已保留上次记录")),
    };
    if more {
        match info.get("cursor") {
            Some(Value::String(s)) if !s.is_empty() => {}
            _ => return Err(SmsError::new("手机追更缺少下一页位置")),
        }
    }
    let cursor = if more {
        cursor_value(info.get("cursor").and_then(Value::as_str).unwrap_or(""))?
    } else {
        String::new()
    };
    if more && (rows.is_empty() || cursor == previous) {
        return Err(SmsError::new("手机追更分页没有前进，请重新读取"));
    }
    let mut items: Vec<FollowingSeries> = Vec::new();
    let mut albums: Vec<FollowingAlbum> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut album_seen: HashSet<String> = HashSet::new();
    let mut nested_count = 0usize;
    for row in rows {
        let Some(row_obj) = row.as_object() else {
            return Err(SmsError::new("手机追更条目尚未识别"));
        };
        if row_obj.get("album").map(Value::is_object).unwrap_or(false) && !row_obj.contains_key("video") {
            let raw = row_obj.get("album").and_then(Value::as_object).unwrap();
            let aid = match raw.get("album_id") {
                Some(Value::String(s)) if valid_identity23(s) && !album_seen.contains(s) => s.clone(),
                _ => return Err(SmsError::new("手机追更合集标识异常")),
            };
            let album_title = match raw.get("album_name") {
                Some(Value::String(s)) if !s.trim().is_empty() => s.trim().chars().take(200).collect::<String>(),
                _ => return Err(SmsError::new("手机追更合集格式尚未识别")),
            };
            let videos = match raw.get("album_video_list") {
                Some(Value::Array(arr)) if arr.len() <= 1000 => arr,
                _ => return Err(SmsError::new("手机追更合集格式尚未识别")),
            };
            nested_count += videos.len();
            if nested_count > 2000 {
                return Err(SmsError::new("追更合集条目过多，请稍后重试"));
            }
            let mut children: Vec<FollowingSeries> = Vec::new();
            let mut child_seen: HashSet<String> = HashSet::new();
            for video in videos {
                let expand = if video.is_object() {
                    video.get("expand").and_then(Value::as_object)
                } else {
                    None
                };
                let reference = expand
                    .and_then(|e| e.get("series_id"))
                    .and_then(Value::as_str)
                    .filter(|s| valid_identity23(s));
                let item = if let Some(reference) = reference {
                    let order = expand
                        .and_then(|e| e.get("series_in_album_order"))
                        .and_then(int_value)
                        .filter(|n| *n > 0 && *n <= 100_000)
                        .map(|n| n as u32);
                    FollowingSeries {
                        series_id: reference.to_string(),
                        title: String::new(),
                        episode_count: 0,
                        last_episode: None,
                        caught_up: None,
                        is_reference: true,
                        order,
                    }
                } else {
                    parse_following_series(video)?
                };
                if !child_seen.insert(item.series_id.clone()) {
                    return Err(SmsError::new("手机追更合集剧目重复"));
                }
                children.push(item);
            }
            let total_series = match raw.get("video_count").and_then(int_value) {
                Some(n) if n >= children.len() as i64 && n <= 100_000 => Some(n as u32),
                _ => None,
            };
            let caught_up = match raw.get("has_watched_latest_series_in_album") {
                Some(Value::Bool(b)) => Some(*b),
                _ => None,
            };
            album_seen.insert(aid.clone());
            albums.push(FollowingAlbum {
                album_id: aid,
                title: album_title,
                items: children,
                total_series,
                caught_up,
            });
        } else if !row_obj.contains_key("album") {
            let video = row_obj.get("video").unwrap_or(&Value::Null);
            let item = parse_following_series(video)?;
            if !seen.insert(item.series_id.clone()) {
                return Err(SmsError::new("手机追更剧集标识异常"));
            }
            items.push(item);
        } else {
            return Err(SmsError::new("手机追更条目尚未识别"));
        }
    }
    Ok(FollowingPage {
        items,
        albums,
        cursor,
        has_more: more,
        unsupported_count: 0,
    })
}

/// 读取一页手机追更列表（cursor 为空表示第一页）。
pub fn fetch_following(transport: &mut AccountTransport, cursor: &str) -> Result<FollowingPage, SmsError> {
    let previous = cursor_value(cursor)?;
    let (ctx, _uid) = auth_context(transport)?;
    let mut query = BTreeMap::new();
    query.insert("action_channel".to_string(), "9".to_string());
    query.insert("count".to_string(), "20".to_string());
    query.insert("cursor_str".to_string(), previous.clone());
    let now_ms = now_ms64();
    let (url, _body, signed) = signed_library_get_with_nonces(&ctx, FOLLOWING_READ_PATH, Some(&query), now_ms, None)?;
    let mut headers = live_headers(transport, &signed);
    headers.insert("X-Reading-Request".to_string(), random_reading_request(now_ms));
    let errors = CloudErrors {
        timeout: "追更请求未完成，请核对手机状态。",
        connect: "追更请求未完成，请核对手机状态。",
        status: "追更请求未完成，请核对手机状态。",
        too_large: "追更响应未完整读取，请核对手机状态。",
        parse: "追更请求未完成，请核对手机状态。",
        format: "手机追更响应格式异常",
    };
    check_url_roundtrip(&url, "追更请求编码发生变化，尚未发送。")?;
    let root = transport.cloud_exchange(Method::GET, &url, None, &headers, &errors)?;
    if response_has_code(&root, "1009") {
        return Err(SmsError::with_code("红果账号会话已过期，请重新登录。", Some("1009".to_string())));
    }
    parse_following_page(&root, &previous)
}

fn following_body(series_id: &str, following: bool) -> Value {
    json!({
        "action_type": if following { 34 } else { 35 },
        "object_id": series_id,
        "object_type": 10,
        "business_param": {
            "book_id": 0,
            "has_aigc_content": false,
            "modify_count": 0,
            "shark_param": {
                "enter_from": "MainFragmentActivity",
                "previous_page": "",
                "page_list": "MainFragmentActivity",
            },
        },
    })
}

fn prepare_following_post(
    ctx: &DeviceContext,
    series_id: &str,
    following: bool,
    now_ms: u64,
    nonces: Option<&SignNonces>,
) -> Result<(String, BTreeMap<String, String>, Vec<u8>), SmsError> {
    if !(MIN_MS..=MAX_MS).contains(&now_ms) {
        return Err(SmsError::new("系统时间异常，尚未提交追更。"));
    }
    let body = serde_json::to_vec(&following_body(series_id, following))
        .map_err(|_| SmsError::new("追更参数无效，尚未提交。"))?;
    let (origin_url, headers) =
        sign_social_with_nonces(&request_context(ctx), &body, now_ms, FOLLOWING_WRITE_PATH, nonces)?;
    let query = route_query(&origin_url, FOLLOWING_WRITE_PATH, "追更签名路由异常，尚未提交。")?;
    let headers = reading_minimal_headers(&headers)?;
    Ok((
        format!("https://{}{}?{}", FAVORITES_HOST, FOLLOWING_WRITE_PATH, query),
        headers,
        body,
    ))
}

/// 单次追更写操作（不压缩明文 JSON，写前记账、发送一次）。
#[allow(clippy::too_many_arguments)]
pub fn following_change(
    transport: &mut AccountTransport,
    device_path: &Path,
    series_id: &str,
    following: bool,
    request_id: &str,
    now_ms: Option<u64>,
) -> Result<MembershipReceipt, SmsError> {
    if !valid_identity19(series_id) {
        return Err(SmsError::new("追更剧目或目标状态无效。"));
    }
    if !valid_request_id(request_id) {
        return Err(SmsError::new("追更操作标识无效。"));
    }
    let now_ms = resolve_now(now_ms);
    let (ctx, uid) = auth_context(transport)?;
    let account = account_binding(&ctx, &uid)?;
    let (url, mut headers, body) = prepare_following_post(&ctx, series_id, following, now_ms, None)?;
    headers.insert("X-Reading-Request".to_string(), random_reading_request(now_ms));
    let full_headers = live_headers(transport, &headers);
    check_url_roundtrip(&url, "追更请求编码发生变化，尚未发送。")?;
    let path = journal_path(device_path, FOLLOWING_JOURNAL_FILE);
    let (row, send) = journal_begin(&path, &account, request_id, series_id, following, now_ms as f64 / 1000.0)?;
    if !send {
        return Ok(public_receipt(MembershipKind::Following, &row));
    }
    let errors = CloudErrors {
        timeout: "追更请求未完成，请核对手机状态。",
        connect: "追更请求未完成，请核对手机状态。",
        status: "追更请求未完成，请核对手机状态。",
        too_large: "追更响应未完整读取，请核对手机状态。",
        parse: "追更请求未完成，请核对手机状态。",
        format: "手机追更响应格式异常",
    };
    let result = match transport.cloud_exchange(Method::POST, &url, Some(&body), &full_headers, &errors) {
        Ok(root) => classify_response(&root).to_string(),
        Err(_) => "unknown".to_string(),
    };
    match journal_finish(&path, &account, request_id, &result) {
        Ok(updated) => Ok(public_receipt(MembershipKind::Following, &updated)),
        Err(_) => Ok(public_receipt(MembershipKind::Following, &row)),
    }
}

fn observed_following_with<F>(series_id: &str, mut read_page: F) -> Option<bool>
where
    F: FnMut(&str) -> Result<FollowingPage, SmsError>,
{
    if !valid_identity19(series_id) {
        return None;
    }
    let mut cursor = String::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut seen_albums: HashSet<String> = HashSet::new();
    for _ in 0..3 {
        let page = read_page(&cursor).ok()?;
        if page.items.len() > 200 || page.albums.len() > 200 || page.unsupported_count != 0 {
            return None;
        }
        for album in &page.albums {
            if !valid_identity19(&album.album_id)
                || seen_albums.contains(&album.album_id)
                || album.items.len() > 1000
            {
                return None;
            }
            for child in &album.items {
                if !valid_identity19(&child.series_id) {
                    return None;
                }
            }
            seen_albums.insert(album.album_id.clone());
        }
        let mut found = false;
        for item in &page.items {
            let target = item.series_id.as_str();
            if !valid_identity19(target) || seen.contains(target) {
                return None;
            }
            seen.insert(target.to_string());
            if target == series_id {
                found = true;
            }
        }
        if found {
            return Some(true);
        }
        if !page.has_more {
            return Some(false);
        }
        let next_cursor = page.cursor.as_str();
        if next_cursor.is_empty()
            || next_cursor.chars().count() > 2048
            || next_cursor.chars().any(|c| (c as u32) < 32 || c == '\u{7f}')
            || next_cursor == cursor
            || visited.contains(next_cursor)
            || (page.items.is_empty() && page.albums.is_empty())
        {
            return None;
        }
        visited.insert(cursor);
        cursor = next_cursor.to_string();
    }
    None
}

fn following_reconcile_inner(
    transport: &mut AccountTransport,
    device_path: &Path,
    request_id: &str,
) -> Result<MembershipReceipt, SmsError> {
    if !valid_request_id(request_id) {
        return Err(SmsError::new("追更操作标识无效。"));
    }
    let (ctx, uid) = auth_context(transport)?;
    let account = account_binding(&ctx, &uid)?;
    let path = journal_path(device_path, FOLLOWING_JOURNAL_FILE);
    let row = journal_find(&path, &account, request_id)?
        .ok_or_else(|| SmsError::new("未找到当前账号的追更记录。"))?;
    if matches!(row.state.as_str(), "verified" | "rejected") {
        return Ok(public_receipt(MembershipKind::Following, &row));
    }
    let observed = observed_following_with(&row.series_id, |cursor| fetch_following(transport, cursor));
    if observed == Some(row.favorite) {
        if let Ok(updated) = journal_finish(&path, &account, request_id, "verified") {
            return Ok(public_receipt(MembershipKind::Following, &updated));
        }
    }
    Ok(public_receipt(MembershipKind::Following, &row))
}

/// 核对未决追更操作：读取直接追更列表（最多 3 页，合集子项不算直接追更）。
pub fn following_reconcile(
    transport: &mut AccountTransport,
    device_path: &Path,
    request_id: &str,
) -> Result<MembershipReceipt, SmsError> {
    following_reconcile_inner(transport, device_path, request_id)
}

/// 当前账号尚未确认的追更操作。
pub fn following_pending(
    transport: &AccountTransport,
    device_path: &Path,
) -> Result<Vec<MembershipReceipt>, SmsError> {
    let (ctx, uid) = auth_context(transport)?;
    let account = account_binding(&ctx, &uid)?;
    let path = journal_path(device_path, FOLLOWING_JOURNAL_FILE);
    Ok(journal_pending(&path, &account)?
        .iter()
        .map(|r| public_receipt(MembershipKind::Following, r))
        .collect())
}

// ---------------------------------------------------------------------------
// 云历史与进度同步
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct HistoryEntry {
    pub series_id: String,
    pub title: String,
    pub cover: String,
    pub episode_count: u32,
    pub video_id: String,
    pub episode: u32,
    pub position_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct HistoryListPage {
    pub entries: Vec<HistoryEntry>,
    pub row_count: usize,
    pub has_more: bool,
    pub next_offset: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProgressLocal {
    pub series_id: String,
    pub video_id: String,
    pub episode: u32,
    pub position_ms: u64,
    pub watched_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RemotePoint {
    pub video_id: String,
    pub index: u32,
    pub position_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProgressOutcome {
    pub state: String,
    pub message: String,
    pub local: Option<ProgressLocal>,
    pub remote: Option<RemotePoint>,
}

fn local_to_json(local: &ProgressLocal) -> Value {
    json!({
        "seriesId": local.series_id,
        "videoId": local.video_id,
        "episode": local.episode,
        "positionMs": local.position_ms,
        "watchedAtMs": local.watched_at_ms,
    })
}

fn local_from_json(value: &Value) -> Option<ProgressLocal> {
    let obj = value.as_object()?;
    let series_id = obj.get("seriesId")?.as_str()?.to_string();
    let video_id = obj.get("videoId")?.as_str()?.to_string();
    let episode = int_value(obj.get("episode")?)?;
    let position_ms = int_value(obj.get("positionMs")?)?;
    let watched_at_ms = int_value(obj.get("watchedAtMs")?)?;
    if episode < 0 || position_ms < 0 || watched_at_ms < 0 {
        return None;
    }
    Some(ProgressLocal {
        series_id,
        video_id,
        episode: episode as u32,
        position_ms: position_ms as u64,
        watched_at_ms: watched_at_ms as u64,
    })
}

fn remote_to_json(point: &RemotePoint) -> Value {
    json!({
        "videoId": point.video_id,
        "index": point.index,
        "positionMs": point.position_ms,
        "updatedAtMs": point.updated_at_ms,
    })
}

fn remote_from_json(value: &Value) -> Option<RemotePoint> {
    let obj = value.as_object()?;
    let video_id = obj.get("videoId")?.as_str()?.to_string();
    let index = int_value(obj.get("index")?)?;
    let position_ms = int_value(obj.get("positionMs")?)?;
    let updated_at_ms = int_value(obj.get("updatedAtMs")?)?;
    if index < 0 || position_ms < 0 || updated_at_ms < 0 {
        return None;
    }
    Some(RemotePoint {
        video_id,
        index: index as u32,
        position_ms: position_ms as u64,
        updated_at_ms: updated_at_ms as u64,
    })
}

#[derive(Debug)]
struct HistoryRowRaw {
    rid: String,
    is_delete: bool,
    row: Value,
}

#[derive(Debug)]
struct ParsedHistoryPage {
    rows: Vec<HistoryRowRaw>,
    has_more: bool,
    next_offset: i64,
}

fn history_query(offset: i64, first_load: bool) -> BTreeMap<String, String> {
    let mut q = BTreeMap::new();
    q.insert("limit".to_string(), "20".to_string());
    q.insert("offset".to_string(), offset.to_string());
    q.insert("book_type".to_string(), "2".to_string());
    q.insert("full_field".to_string(), "false".to_string());
    q.insert("query_soft_deleted".to_string(), "false".to_string());
    q.insert("last_min_read_timestamp_ms".to_string(), "0".to_string());
    q.insert(
        "is_first_load".to_string(),
        if first_load { "true" } else { "false" }.to_string(),
    );
    q
}

fn fetch_history_raw(
    transport: &mut AccountTransport,
    offset: i64,
    first_load: bool,
    now_ms: u64,
) -> Result<Value, SmsError> {
    let ctx = transport
        .context_ref()
        .ok_or_else(|| SmsError::new("账号设备尚未准备好，请稍后重试"))?
        .clone();
    let query = history_query(offset, first_load);
    let (url, _body, signed) = signed_library_get_with_nonces(&ctx, HISTORY_LIST_PATH, Some(&query), now_ms, None)?;
    let headers = live_headers(transport, &signed);
    let errors = CloudErrors {
        timeout: "手机进度响应未确认，请勿重复上传。",
        connect: "手机进度响应未确认，请勿重复上传。",
        status: "手机进度服务暂不可用，登录和本地记录已保留。",
        too_large: "手机进度响应超出限制",
        parse: "手机进度响应未确认，请勿重复上传。",
        format: "手机进度响应未确认，请勿重复上传。",
    };
    check_url_roundtrip(&url, "进度请求编码发生变化，未发送")?;
    let root = transport.cloud_exchange(Method::GET, &url, None, &headers, &errors)?;
    if classify_response(&root) != "acknowledged" {
        return Err(SmsError::new("红果未确认此次进度操作，登录和本地记录已保留。"));
    }
    Ok(root)
}

fn parse_history_root(root: &Value, offset: i64) -> Result<ParsedHistoryPage, SmsError> {
    let data = root.get("data").and_then(Value::as_object);
    let Some(data) = data else {
        return Err(SmsError::new("手机历史格式未确认，未上传。"));
    };
    let rows_value = if data.contains_key("data_list") {
        data.get("data_list")
    } else {
        data.get("history_list")
    };
    let rows = match rows_value {
        Some(Value::Array(arr)) if arr.len() <= 500 => arr,
        _ => return Err(SmsError::new("手机历史格式未确认，未上传。")),
    };
    let mut out_rows = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(row_obj) = row.as_object() else {
            return Err(SmsError::new("手机历史格式异常"));
        };
        let book = if row_obj.contains_key("book_info") {
            row_obj
                .get("book_info")
                .and_then(Value::as_object)
                .ok_or_else(|| SmsError::new("手机历史格式异常"))?
        } else if row_obj.contains_key("book_data") {
            row_obj
                .get("book_data")
                .and_then(Value::as_object)
                .ok_or_else(|| SmsError::new("手机历史格式异常"))?
        } else {
            row_obj
        };
        let rid_value = if let Some(v) = book.get("book_id_str") {
            v
        } else if let Some(v) = book.get("book_id") {
            v
        } else if let Some(v) = book.get("series_id") {
            v
        } else {
            &Value::String(String::new())
        };
        let rid = py_str(rid_value);
        let is_delete = matches!(row_obj.get("is_delete"), Some(Value::Bool(true)))
            || row_obj.get("is_delete").and_then(int_value) == Some(1);
        out_rows.push(HistoryRowRaw { rid, is_delete, row: row.clone() });
    }
    let more_value = data.get("has_more");
    let more = match more_value {
        Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(v) if int_value(v) == Some(0) => false,
        Some(v) if int_value(v) == Some(1) => true,
        _ => return Err(SmsError::new("无法确认手机历史完整性，未上传。")),
    };
    let next_offset = if more {
        let Some(nxt) = data.get("next_offset") else {
            return Err(SmsError::new("手机进度字段不完整，未上传；本地记录已保留。"));
        };
        let nxt = integer_field(Some(nxt), offset + 1, MAX_MS as i64)?;
        if rows.is_empty() {
            return Err(SmsError::new("手机历史分页为空，未上传。"));
        }
        nxt
    } else {
        offset
    };
    Ok(ParsedHistoryPage { rows: out_rows, has_more: more, next_offset })
}

fn remote_point(row: &Value) -> Result<RemotePoint, SmsError> {
    let row_obj = row.as_object().ok_or_else(|| SmsError::new("手机历史格式异常"))?;
    let progress_val = if row_obj.contains_key("read_progress") {
        row_obj.get("read_progress")
    } else if row_obj.contains_key("progress") {
        row_obj.get("progress")
    } else {
        Some(row)
    };
    let progress = progress_val
        .and_then(Value::as_object)
        .ok_or_else(|| SmsError::new("手机进度字段不完整，未上传；本地记录已保留。"))?;
    let mut timestamps: Vec<i64> = Vec::new();
    for key in ["read_timestamp_ms", "update_timestamp_ms"] {
        if let Some(v) = progress.get(key) {
            timestamps.push(integer_field(Some(v), MIN_MS as i64, MAX_MS as i64)?);
        }
    }
    let Some(updated_at_ms) = timestamps.into_iter().max() else {
        return Err(SmsError::new("手机记录缺少更新时间，未上传。"));
    };
    let vid_value = if let Some(v) = progress.get("vid") {
        v
    } else if let Some(v) = progress.get("item_id") {
        v
    } else {
        &Value::String(String::new())
    };
    let video_id = py_str(vid_value);
    if !valid_identity19(&video_id) {
        return Err(SmsError::new("手机记录缺少视频标识，未上传。"));
    }
    let position_value = if let Some(v) = progress.get("current_play_position") {
        Some(v)
    } else {
        progress.get("current_play_time")
    };
    let position_ms = integer_field(position_value, 0, 86_400_000)?;
    let index = integer_field(progress.get("vid_index"), 0, 99_999)?;
    Ok(RemotePoint {
        video_id,
        index: index as u32,
        position_ms: position_ms as u64,
        updated_at_ms: updated_at_ms as u64,
    })
}

fn read_remote(
    transport: &mut AccountTransport,
    series_id: &str,
    now_ms: u64,
) -> Result<Option<RemotePoint>, SmsError> {
    let mut offset: i64 = 0;
    let mut seen: HashSet<String> = HashSet::new();
    let started = Instant::now();
    for page in 0..10 {
        if started.elapsed() > std::time::Duration::from_secs(75) {
            return Err(SmsError::new("手机历史读取超时，未上传。"));
        }
        let root = fetch_history_raw(transport, offset, page == 0, now_ms)?;
        let parsed = parse_history_root(&root, offset)?;
        let mut found: Option<RemotePoint> = None;
        for row in &parsed.rows {
            if !seen.insert(row.rid.clone()) {
                return Err(SmsError::new("手机历史分页重复，未上传。"));
            }
            if row.rid == series_id {
                if row.is_delete {
                    return Err(SmsError::new("手机已删除此历史，未上传。"));
                }
                let point = remote_point(&row.row)?;
                if found.is_none() {
                    found = Some(point);
                }
            }
        }
        if let Some(point) = found {
            return Ok(Some(point));
        }
        if !parsed.has_more {
            return Ok(None);
        }
        offset = parsed.next_offset;
    }
    Err(SmsError::new("手机历史尚未读取完整，未上传。"))
}

fn history_entry_from_row(row: &HistoryRowRaw) -> Option<HistoryEntry> {
    if row.is_delete {
        return None;
    }
    let row_obj = row.row.as_object()?;
    let book = if let Some(v) = row_obj.get("book_info").and_then(Value::as_object) {
        v
    } else if let Some(v) = row_obj.get("book_data").and_then(Value::as_object) {
        v
    } else {
        row_obj
    };
    let point = remote_point(&row.row).ok()?;
    let mut series_id = identity23_value(Some(&Value::String(row.rid.clone())));
    if series_id.is_empty() {
        // 历史 book 字段可能只有整数 book_id，py_str 结果同样可校验。
        series_id = row.rid.clone();
    }
    if series_id.is_empty() || !valid_identity19(&series_id) {
        return None;
    }
    let title = or_truthy(&[
        book.get("series_title"),
        book.get("book_name"),
        book.get("title"),
        book.get("name"),
        book.get("video_title"),
    ]);
    let title = text_value(title, 200);
    if title.is_empty() {
        return None;
    }
    let cover = or_truthy(&[
        book.get("series_cover"),
        book.get("thumb_url"),
        book.get("cover"),
        book.get("book_cover"),
        book.get("cover_url"),
    ]);
    let cover = text_value(cover, 8192);
    let episode_count = book
        .get("episode_cnt")
        .or_else(|| book.get("serial_count"))
        .or_else(|| book.get("episode_count"))
        .or_else(|| book.get("total_episode_count"))
        .and_then(int_value)
        .filter(|n| (0..=100_000).contains(n))
        .map(|n| n as u32)
        .unwrap_or(0);
    Some(HistoryEntry {
        series_id,
        title,
        cover,
        episode_count,
        video_id: point.video_id,
        episode: point.index.saturating_add(1),
        position_ms: point.position_ms,
        updated_at_ms: point.updated_at_ms,
    })
}

/// 读取云历史列表的一页（最多 20 条）。
pub fn fetch_history_list(transport: &mut AccountTransport, offset: i64) -> Result<HistoryListPage, SmsError> {
    if offset < 0 || offset > MAX_MS as i64 {
        return Err(SmsError::new("手机进度字段不完整，未上传；本地记录已保留。"));
    }
    let (ctx, _uid) = auth_context(transport)?;
    let now_ms = now_ms64();
    let root = fetch_history_raw(transport, offset, offset == 0, now_ms)?;
    let parsed = parse_history_root(&root, offset)?;
    let mut seen: HashSet<String> = HashSet::new();
    for row in &parsed.rows {
        if !seen.insert(row.rid.clone()) {
            return Err(SmsError::new("手机历史分页重复，未上传。"));
        }
    }
    let entries: Vec<HistoryEntry> = parsed.rows.iter().filter_map(history_entry_from_row).collect();
    let _ = ctx;
    Ok(HistoryListPage {
        entries,
        row_count: parsed.rows.len(),
        has_more: parsed.has_more,
        next_offset: parsed.next_offset,
    })
}

fn validate_progress(local: &ProgressLocal, now_ms: u64, desktop_history: bool) -> Result<(), SmsError> {
    if !valid_identity19(&local.series_id) || !valid_identity19(&local.video_id) {
        return Err(SmsError::new("进度与当前剧集不匹配"));
    }
    if !(1..=99_999).contains(&local.episode) {
        return Err(SmsError::new("手机进度字段不完整，未上传；本地记录已保留。"));
    }
    if !(1..=86_400_000).contains(&local.position_ms) {
        return Err(SmsError::new("手机进度字段不完整，未上传；本地记录已保留。"));
    }
    let earliest = if desktop_history { MIN_MS } else { now_ms.saturating_sub(86_400_000) };
    let latest = now_ms.saturating_add(5000);
    if local.watched_at_ms < earliest || local.watched_at_ms > latest {
        return Err(SmsError::new("手机进度字段不完整，未上传；本地记录已保留。"));
    }
    Ok(())
}

fn progress_decision(local: &ProgressLocal, remote: Option<&RemotePoint>) -> Option<&'static str> {
    let remote = remote?;
    if remote.updated_at_ms >= local.watched_at_ms {
        return Some("手机记录更新，已跳过上传。");
    }
    let same_episode = remote.index == local.episode.saturating_sub(1);
    let same_video = remote.video_id == local.video_id;
    if same_episode != same_video {
        return Some("手机与桌面的分集对应不一致，已跳过上传；本地记录已保留。");
    }
    if remote.index > local.episode.saturating_sub(1) {
        return Some("手机已看到后面的集数，已跳过上传。");
    }
    if remote.video_id == local.video_id && remote.position_ms >= local.position_ms {
        return Some("手机续播位置已相同或更靠后，无需上传。");
    }
    None
}

fn progress_bodies(local: &ProgressLocal) -> Result<(Value, Value), SmsError> {
    let sid: i64 = local
        .series_id
        .parse()
        .map_err(|_| SmsError::new("进度与当前剧集不匹配"))?;
    let vid: i64 = local
        .video_id
        .parse()
        .map_err(|_| SmsError::new("进度与当前剧集不匹配"))?;
    let index = local.episode.saturating_sub(1);
    let history = json!({
        "book_id": sid,
        "book_type": 2,
        "vid": vid,
        "vid_index": index,
        "current_play_position": local.position_ms,
        "player_accumulate_total_time": local.position_ms,
        "read_timestamp_ms": local.watched_at_ms,
        "update_timestamp_ms": local.watched_at_ms,
        "is_delete": false,
        "is_interactive_game": false,
        "is_listen_mode": false,
        "user_digg": false,
        "use_soft_delete": false,
        "meet_guide_comment_tag": false,
        "user_playlet_comment_flag": false,
        "chapter_index": 0,
        "is_multi_season": 0,
        "season_index": 0,
        "digged_count": 0,
        "duration": 0,
        "episode_cnt": 0,
        "origin_novel_book_id": 0,
        "recent_reads": 0,
        "retain_video_play_time": 0,
        "series_play_cnt": 0,
        "tone_id": 0,
    });
    let progress = json!({
        "book_id": local.series_id,
        "book_type": 2,
        "item_id": local.video_id,
        "vid_index": index,
        "current_play_time": local.position_ms,
        "player_cumulative_total_duration": local.position_ms,
        "read_timestamp_ms": local.watched_at_ms,
        "progress_type": 0,
        "channel_id": 0,
        "cur_channel_id": 0,
        "page_index": 0,
        "paragraph_offset": 0,
        "tone_id": 0,
        "check_timestamp": false,
        "is_listen_mode": false,
        "is_local_book": false,
        "listen_and_read": false,
        "page_progress_rate": 0.0,
    });
    Ok((json!({ "update_datas": [history] }), json!({ "books": [progress] })))
}

fn progress_matches(local: &ProgressLocal, remote: Option<&RemotePoint>) -> bool {
    let Some(remote) = remote else { return false };
    remote.video_id == local.video_id
        && remote.index == local.episode.saturating_sub(1)
        && remote.position_ms.abs_diff(local.position_ms) <= 1000
        && remote.updated_at_ms == local.watched_at_ms
}

fn send_progress_post(
    transport: &mut AccountTransport,
    path: &str,
    payload: &Value,
    now_ms: u64,
) -> Result<(), SmsError> {
    let ctx = transport
        .context_ref()
        .ok_or_else(|| SmsError::new("账号设备尚未准备好，请稍后重试"))?
        .clone();
    let raw = serde_json::to_vec(payload).map_err(|_| SmsError::new("进度请求编码发生变化，未发送"))?;
    let body = gzip6(&raw)?;
    let (url, mut headers) = prepare_reading_json(&request_context(&ctx), &body, now_ms, path, None)?;
    headers.insert("Content-Encoding".to_string(), "gzip".to_string());
    headers.insert("X-Reading-Request".to_string(), random_reading_request(now_ms));
    let full_headers = live_headers(transport, &headers);
    check_url_roundtrip(&url, "进度请求编码发生变化，未发送")?;
    let errors = CloudErrors {
        timeout: "手机进度响应未确认，请勿重复上传。",
        connect: "手机进度响应未确认，请勿重复上传。",
        status: "手机进度服务暂不可用，登录和本地记录已保留。",
        too_large: "手机进度响应超出限制",
        parse: "手机进度响应未确认，请勿重复上传。",
        format: "手机进度响应未确认，请勿重复上传。",
    };
    let root = transport.cloud_exchange(Method::POST, &url, Some(&body), &full_headers, &errors)?;
    if classify_response(&root) != "acknowledged" {
        return Err(SmsError::new("红果未确认此次进度操作，登录和本地记录已保留。"));
    }
    Ok(())
}

fn progress_journal_read(path: &Path) -> Result<Map<String, Value>, SmsError> {
    let fail = || SmsError::new("进度同步记录暂不可读，未上传。");
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(_) => return Err(fail()),
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > JOURNAL_LIMIT as u64 {
        return Err(fail());
    }
    let raw = fs::read(path).map_err(|_| fail())?;
    let decrypted = dpapi::unprotect(&raw).ok_or_else(fail)?;
    let value: Value = serde_json::from_slice(&decrypted).map_err(|_| fail())?;
    let obj = value.as_object().ok_or_else(fail)?;
    if obj.len() > JOURNAL_ROWS_MAX {
        return Err(fail());
    }
    Ok(obj.clone())
}

fn progress_journal_save(path: &Path, rows: &Map<String, Value>) -> Result<(), SmsError> {
    if rows.len() > JOURNAL_ROWS_MAX {
        return Err(SmsError::new("进度同步记录已满，未上传。"));
    }
    let raw = serde_json::to_vec(&Value::Object(rows.clone()))
        .map_err(|_| SmsError::new("无法保存进度记录，未上传。"))?;
    if raw.len() > PROGRESS_RAW_LIMIT {
        return Err(SmsError::new("进度同步记录已满，未上传。"));
    }
    let encrypted = dpapi::protect(&raw).ok_or_else(|| SmsError::new("无法保存进度记录，未上传。"))?;
    let temporary = path.with_extension("tmp");
    if let Ok(meta) = fs::symlink_metadata(&temporary) {
        if meta.file_type().is_symlink() {
            return Err(SmsError::new("进度记录路径异常"));
        }
    }
    let result = (|| -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = fs::File::create(&temporary)?;
        file.write_all(&encrypted)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
        return Err(SmsError::new("无法保存进度记录，未上传。"));
    }
    Ok(())
}

/// 同步预览：读取手机历史并检查未决记录/进度决策；不写入手机。
pub fn progress_preview(
    transport: &mut AccountTransport,
    device_path: &Path,
    local: &ProgressLocal,
    desktop_history: bool,
    now_ms: Option<u64>,
) -> Result<ProgressOutcome, SmsError> {
    let now = resolve_now(now_ms);
    let (ctx, uid) = auth_context(transport)?;
    let account = account_binding(&ctx, &uid)?;
    validate_progress(local, now, desktop_history)?;
    let remote = read_remote(transport, &local.series_id, now)?;
    let key = format!("{}:{}", account, local.series_id);
    let path = journal_path(device_path, PROGRESS_JOURNAL_FILE);
    let mut rows = progress_journal_read(&path)?;
    if let Some(previous) = rows.get(&key).cloned() {
        let prev_obj = previous
            .as_object()
            .ok_or_else(|| SmsError::new("进度同步记录暂不可读，未上传。"))?;
        let prev_state = prev_obj.get("state").and_then(Value::as_str).unwrap_or("");
        if prev_state == "unknown" {
            let prev_local = prev_obj
                .get("local")
                .and_then(local_from_json)
                .ok_or_else(|| SmsError::new("进度同步记录暂不可读，未上传。"))?;
            if progress_matches(&prev_local, remote.as_ref()) {
                let complete = prev_obj.get("stage").and_then(Value::as_str) == Some("progress_ack");
                let new_state = if complete { "readback" } else { "history_only" };
                let mut updated = prev_obj.clone();
                updated.insert("state".to_string(), json!(new_state));
                rows.insert(key.clone(), Value::Object(updated));
                progress_journal_save(&path, &rows)?;
                return Ok(ProgressOutcome {
                    state: new_state.to_string(),
                    message: if complete {
                        "云端历史已读回一致，请在手机确认续播。".to_string()
                    } else {
                        "已核对上次历史记录；续播接口尚未确认。继续播放几秒后可同步新的位置。".to_string()
                    },
                    local: Some(prev_local),
                    remote,
                });
            }
            if let Some(r) = remote.as_ref() {
                if r.updated_at_ms > prev_local.watched_at_ms {
                    let mut updated = prev_obj.clone();
                    updated.insert("state".to_string(), json!("superseded"));
                    updated.insert("remote".to_string(), remote_to_json(r));
                    updated.insert("observedAt".to_string(), json!(now));
                    if rows.get(&key) != Some(&previous) {
                        return Err(SmsError::new("同步记录已变化，请重新核对。"));
                    }
                    rows.insert(key.clone(), Value::Object(updated));
                    progress_journal_save(&path, &rows)?;
                    return Ok(ProgressOutcome {
                        state: "skipped".to_string(),
                        message: "手机已有更新的观看进度，旧同步已停止补发。本地记录已保留；继续观看后可同步新的位置。"
                            .to_string(),
                        local: Some(local.clone()),
                        remote,
                    });
                }
            }
            return Ok(ProgressOutcome {
                state: "unknown".to_string(),
                message: "上次上传结果尚未确认，未重复上传；请稍后读取核对。".to_string(),
                local: None,
                remote: None,
            });
        }
        if prev_state == "superseded" {
            let observed_val = prev_obj.get("remote");
            let observed_ts = observed_val
                .and_then(Value::as_object)
                .and_then(|o| o.get("updatedAtMs"))
                .and_then(int_value);
            let unstable = match (observed_ts, remote.as_ref()) {
                (Some(ts), Some(r)) => {
                    let observed_remote = observed_val.and_then(remote_from_json);
                    if let Some(obs) = observed_remote.as_ref() {
                        r.updated_at_ms < ts as u64
                            || (r.updated_at_ms == ts as u64 && *r != *obs)
                    } else {
                        // updatedAtMs 存在但其余字段不完整：避免误判稳定，按不稳定处理。
                        true
                    }
                }
                _ => true,
            };
            if unstable {
                return Ok(ProgressOutcome {
                    state: "skipped".to_string(),
                    message: "手机进度读取尚未稳定，已跳过上传；本地记录已保留。".to_string(),
                    local: Some(local.clone()),
                    remote,
                });
            }
            let r = remote.as_ref().unwrap();
            let ts = observed_ts.unwrap() as u64;
            if r.updated_at_ms > ts {
                let mut updated = prev_obj.clone();
                updated.insert("remote".to_string(), remote_to_json(r));
                updated.insert("observedAt".to_string(), json!(now));
                if rows.get(&key) != Some(&previous) {
                    return Err(SmsError::new("同步记录已变化，请重新核对。"));
                }
                rows.insert(key.clone(), Value::Object(updated));
                progress_journal_save(&path, &rows)?;
            }
        }
    }
    if let Some(why) = progress_decision(local, remote.as_ref()) {
        return Ok(ProgressOutcome {
            state: "skipped".to_string(),
            message: why.to_string(),
            local: None,
            remote,
        });
    }
    Ok(ProgressOutcome {
        state: "ready".to_string(),
        message: "确认后再次检查手机进度；有变化就跳过。".to_string(),
        local: Some(local.clone()),
        remote,
    })
}

/// 提交进度同步：再次读取手机历史核对基线，写前记账后依次提交历史与续播进度并读回核对。
#[allow(clippy::too_many_arguments)]
pub fn progress_commit(
    transport: &mut AccountTransport,
    device_path: &Path,
    local: &ProgressLocal,
    desktop_history: bool,
    baseline: Option<&RemotePoint>,
    now_ms: Option<u64>,
) -> Result<ProgressOutcome, SmsError> {
    let now = resolve_now(now_ms);
    let (ctx, uid) = auth_context(transport)?;
    let account = account_binding(&ctx, &uid)?;
    validate_progress(local, now, desktop_history)?;
    let remote = read_remote(transport, &local.series_id, now)?;
    if remote.as_ref() != baseline {
        return Ok(ProgressOutcome {
            state: "skipped".to_string(),
            message: "手机进度已更新，已跳过上传。".to_string(),
            local: None,
            remote,
        });
    }
    let key = format!("{}:{}", account, local.series_id);
    let path = journal_path(device_path, PROGRESS_JOURNAL_FILE);
    let mut rows = progress_journal_read(&path)?;
    if rows
        .get(&key)
        .and_then(Value::as_object)
        .and_then(|o| o.get("state"))
        .and_then(Value::as_str)
        == Some("unknown")
    {
        return Ok(ProgressOutcome {
            state: "unknown".to_string(),
            message: "上次同步尚未确认，请在手机核对。".to_string(),
            local: None,
            remote: None,
        });
    }
    if !rows.contains_key(&key) && rows.len() >= JOURNAL_ROWS_MAX {
        let prefix = format!("{}:", account);
        let mut completed: Vec<(i64, String)> = Vec::new();
        for (old_key, row) in &rows {
            if !old_key.starts_with(&prefix) {
                continue;
            }
            let Some(obj) = row.as_object() else { continue };
            if obj.get("state").and_then(Value::as_str) != Some("readback")
                || obj.get("stage").and_then(Value::as_str) != Some("progress_ack")
            {
                continue;
            }
            if let Some(at) = obj.get("at").and_then(int_value) {
                if 0 <= at && at as u64 <= now {
                    completed.push((at, old_key.clone()));
                }
            }
        }
        let Some(min_key) = completed
            .into_iter()
            .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
            .map(|(_, k)| k)
        else {
            return Err(SmsError::new("进度同步记录已满，未上传。"));
        };
        rows.remove(&min_key);
    }
    let mut row = Map::new();
    row.insert("state".to_string(), json!("unknown"));
    row.insert("stage".to_string(), json!("history_dispatched"));
    row.insert("local".to_string(), local_to_json(local));
    row.insert("at".to_string(), json!(now));
    rows.insert(key.clone(), Value::Object(row));
    progress_journal_save(&path, &rows)?;

    let unknown_outcome = || ProgressOutcome {
        state: "unknown".to_string(),
        message: "进度上传结果尚未确认，已停止重复上传。登录和本地记录已保留。".to_string(),
        local: None,
        remote: None,
    };
    let result: Result<ProgressOutcome, SmsError> = (|| {
        let (update_payload, upload_payload) = progress_bodies(local)?;
        send_progress_post(transport, HISTORY_UPDATE_PATH, &update_payload, now)?;
        if let Some(Value::Object(obj)) = rows.get_mut(&key) {
            obj.insert("stage".to_string(), json!("history_ack"));
        }
        progress_journal_save(&path, &rows)?;
        let between = read_remote(transport, &local.series_id, now)?;
        let own = progress_matches(local, between.as_ref());
        if !own && between.as_ref() != baseline {
            return Ok(ProgressOutcome {
                state: "unknown".to_string(),
                message: "手机历史读回不一致，已停止后续上传；本地记录已保留。".to_string(),
                local: None,
                remote: None,
            });
        }
        if let Some(Value::Object(obj)) = rows.get_mut(&key) {
            obj.insert("stage".to_string(), json!("progress_dispatched"));
        }
        progress_journal_save(&path, &rows)?;
        send_progress_post(transport, PROGRESS_UPLOAD_PATH, &upload_payload, now)?;
        if let Some(Value::Object(obj)) = rows.get_mut(&key) {
            obj.insert("stage".to_string(), json!("progress_ack"));
        }
        progress_journal_save(&path, &rows)?;
        let after = read_remote(transport, &local.series_id, now)?;
        if !progress_matches(local, after.as_ref()) {
            return Ok(ProgressOutcome {
                state: "unknown".to_string(),
                message: "进度提交后读回不一致，请在手机核对。".to_string(),
                local: None,
                remote: None,
            });
        }
        if let Some(Value::Object(obj)) = rows.get_mut(&key) {
            obj.insert("state".to_string(), json!("readback"));
        }
        progress_journal_save(&path, &rows)?;
        Ok(ProgressOutcome {
            state: "readback".to_string(),
            message: "云端历史已读回一致。请打开手机红果确认能从这里续播。".to_string(),
            local: Some(local.clone()),
            remote: after,
        })
    })();
    match result {
        Ok(outcome) => Ok(outcome),
        Err(_) => Ok(unknown_outcome()),
    }
}

// ---------------------------------------------------------------------------
// 单元测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use std::io::Read;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hg-cloud-test-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_context() -> DeviceContext {
        let mut params = BTreeMap::new();
        params.insert("aid".to_string(), "8662".to_string());
        params.insert("device_id".to_string(), "123456789".to_string());
        params.insert("iid".to_string(), "223456789".to_string());
        params.insert("version_code".to_string(), "73932".to_string());
        params.insert("version_name".to_string(), "7.3.9.32".to_string());
        DeviceContext {
            params,
            device_token: "devtok".to_string(),
            cookies: vec![("store-region".to_string(), "cn".to_string())],
            user_agent: "test-agent".to_string(),
        }
    }

    #[test]
    fn classify_response_matches_reference() {
        assert_eq!(classify_response(&json!({"code": 0})), "acknowledged");
        assert_eq!(classify_response(&json!({"code": "0", "data": {"error_code": 0}})), "acknowledged");
        assert_eq!(classify_response(&json!({"code": 0, "error_code": "1009"})), "rejected");
        assert_eq!(classify_response(&json!({"code": 0, "data": {"error_code": "5"}})), "rejected");
        assert_eq!(classify_response(&json!({"code": 0, "data": {"error_code": "bad"}})), "unknown");
        assert_eq!(classify_response(&json!({"code": true})), "unknown");
        assert_eq!(classify_response(&json!({"code": "abcde"})), "unknown");
        assert_eq!(classify_response(&json!({"code": "1234567"})), "unknown");
        assert_eq!(classify_response(&json!({})), "unknown");
        assert_eq!(classify_response(&json!([0])), "unknown");
    }

    #[test]
    fn gzip6_header_has_zero_mtime_and_roundtrips() {
        let data = b"{\"a\":1,\"b\":\"hello\"}";
        let gz = gzip6(data).unwrap();
        assert_eq!(&gz[..2], &[0x1f, 0x8b]);
        assert_eq!(&gz[4..8], &[0, 0, 0, 0]);
        let mut out = Vec::new();
        GzDecoder::new(&gz[..]).read_to_end(&mut out).unwrap();
        assert_eq!(out, data);
    }

    #[test]
    fn sign_social_and_library_routes_are_deterministic_with_fixed_nonces() {
        let ctx = sample_context();
        let body = b"{\"k\":1}";
        let nonces = SignNonces::random();
        let now_ms = 1_700_000_000_123u64;
        let (url, headers) = sign_social_with_nonces(&ctx, body, now_ms, FAVORITE_UPDATE_PATH, Some(&nonces)).unwrap();
        assert!(url.starts_with(&format!("{}{}?", sign::ORIGIN, FAVORITE_UPDATE_PATH)));
        assert!(url.contains("_rticket="));
        assert!(url.contains("ts=1700000000"));
        assert!(headers.contains_key("X-Gorgon"));
        assert!(headers.contains_key("X-Helios"));
        assert!(headers.contains_key("X-Khronos"));
        assert_eq!(headers.get("X-Khronos").unwrap(), "1700000000");
        assert!(headers.contains_key("X-Argus"));
        assert!(headers.contains_key("X-Ladon"));
        assert!(headers.contains_key("X-SS-STUB"));
        assert!(headers.contains_key("X-Medusa"));
        assert!(!headers.contains_key("comment-source"));
        // 相同参数与 nonce 两次签名一致
        let (url2, headers2) = sign_social_with_nonces(&ctx, body, now_ms, FAVORITE_UPDATE_PATH, Some(&nonces)).unwrap();
        assert_eq!(url, url2);
        assert_eq!(headers, headers2);
        // selector 条件满足
        let query = url.split_once('?').unwrap().1;
        let bd = sign::md5_bytes(body);
        let sel = sign::selector(&sign::sm3_bytes(query.as_bytes()), &bd, 1700000000).unwrap();
        assert_eq!((sel & 15) % 3, 2);

        // 空 body 的库 GET 签名使用零摘要，且路由校验通过
        let mut extra = BTreeMap::new();
        extra.insert("limit".to_string(), "20".to_string());
        let (lib_url, lib_body, lib_headers) =
            signed_library_get_with_nonces(&ctx, HISTORY_LIST_PATH, Some(&extra), now_ms, Some(&nonces)).unwrap();
        assert!(lib_body.is_empty());
        assert!(lib_url.starts_with(&format!("{}{}?", sign::ORIGIN, HISTORY_LIST_PATH)));
        assert!(lib_headers.contains_key("X-TT-Trace-Id"));
        assert!(lib_headers.contains_key("X-SS-STUB") == false);
        assert!(lib_headers.contains_key("X-Medusa"));
        let q = lib_url.split_once('?').unwrap().1;
        let sel = sign::selector(&sign::sm3_bytes(q.as_bytes()), &[0u8; 16], 1700000000).unwrap();
        assert_eq!((sel & 15) % 3, 2);
    }

    #[test]
    fn reading_minimal_headers_removes_extra_headers_and_rewrites_medusa() {
        let ctx = sample_context();
        let body = b"{\"x\":1}";
        let now_ms = 1_700_000_000_500u64;
        let nonces = SignNonces::random();
        let (url, headers) =
            sign_social_with_nonces(&request_context(&ctx), body, now_ms, RESERVATION_PATH, Some(&nonces)).unwrap();
        let query = url.split_once('?').unwrap().1;
        let minimal = reading_minimal_headers(&headers).unwrap();
        for removed in ["X-Gorgon", "X-Argus", "X-Ladon", "X-SS-STUB", "X-TT-Trace-Id"] {
            assert!(!minimal.contains_key(removed), "{removed} should be removed");
        }
        let seconds: u32 = 1_700_000_000;
        let raw_old = strict_b64_decode(headers.get("X-Medusa").unwrap()).unwrap();
        let raw_new = strict_b64_decode(minimal.get("X-Medusa").unwrap()).unwrap();
        assert_eq!(raw_new.len(), raw_old.len());
        let mask_base = seconds.to_le_bytes();
        let mut mask = [0u8; 20];
        for i in 0..5 {
            mask[i * 4..i * 4 + 4].copy_from_slice(&mask_base);
        }
        for i in 0..20 {
            assert_eq!(raw_new[i], READ_MEDUSA_FRAME[i] ^ mask[i]);
        }
        assert_eq!(&raw_new[20..], &raw_old[20..]);
        // 原始查询仍满足签名选择器条件
        let sel = sign::selector(&sign::sm3_bytes(query.as_bytes()), &sign::md5_bytes(body), seconds as u64).unwrap();
        assert_eq!((sel & 15) % 3, 2);
    }

    #[test]
    fn reading_minimal_headers_rejects_bad_input() {
        let mut headers = BTreeMap::new();
        headers.insert("X-Khronos".to_string(), "notanumber".to_string());
        headers.insert("X-Medusa".to_string(), B64.encode([0u8; 272]));
        assert_eq!(
            reading_minimal_headers(&headers).unwrap_err().message(),
            "收藏签名时间异常，尚未发送"
        );
        let mut dup = BTreeMap::new();
        dup.insert("X-Khronos".to_string(), "1".to_string());
        dup.insert("x-khronos".to_string(), "1".to_string());
        dup.insert("X-Medusa".to_string(), B64.encode([0u8; 272]));
        assert_eq!(
            reading_minimal_headers(&dup).unwrap_err().message(),
            "收藏签名头重复，尚未发送"
        );
        let mut bad = BTreeMap::new();
        bad.insert("X-Khronos".to_string(), "1".to_string());
        bad.insert("X-Medusa".to_string(), B64.encode([0u8; 272]));
        assert_eq!(
            reading_minimal_headers(&bad).unwrap_err().message(),
            "收藏签名版本异常，尚未发送"
        );
    }

    #[test]
    fn membership_journal_is_durable_and_idempotent() {
        let dir = temp_dir("journal");
        let device_path = dir.join(crate::device::DEVICE_FILE);
        let journal = journal_path(&device_path, FAVORITE_JOURNAL_FILE);
        let account = "a".repeat(64);
        let request = new_request_id();
        assert!(valid_request_id(&request));
        let (row, fresh) = journal_begin(&journal, &account, &request, "123456789012345", true, 100.0).unwrap();
        assert!(fresh);
        assert_eq!(row.state, "unknown");
        // 文件内容不以明文保存标识
        let raw = fs::read(&journal).unwrap();
        assert!(!raw.windows(8).any(|w| w == b"12345678"));
        // 重复相同请求返回原行且不再发送
        let (again, fresh) = journal_begin(&journal, &account, &request, "123456789012345", true, 200.0).unwrap();
        assert!(!fresh);
        assert_eq!(again, row);
        // 同一请求标识但不同对象报错
        let err = journal_begin(&journal, &account, &request, "123456789012345", false, 200.0).unwrap_err();
        assert_eq!(err.message(), "操作标识已使用，请重新选择收藏操作");
        // 同剧集存在非终态时返回旧行
        let other = new_request_id();
        let (blocked, fresh) = journal_begin(&journal, &account, &other, "123456789012345", false, 300.0).unwrap();
        assert!(!fresh);
        assert_eq!(blocked, row);
        // finish 后新请求才可写入
        let finished = journal_finish(&journal, &account, &request, "verified").unwrap();
        assert_eq!(finished.state, "verified");
        assert!(journal_pending(&journal, &account).unwrap().is_empty());
        let (new_row, fresh) = journal_begin(&journal, &account, &other, "123456789012345", false, 300.0).unwrap();
        assert!(fresh);
        assert_eq!(new_row.state, "unknown");
        assert_eq!(journal_pending(&journal, &account).unwrap().len(), 1);
        // 非终态保留 + 最近 256 条终态
        let mut rows = journal_read(&journal).unwrap();
        for i in 0..300 {
            rows.push(MembershipRow {
                account: account.clone(),
                request_id: format!("terminal-request-{i:04}"),
                series_id: format!("1234567890{:05}", i),
                favorite: true,
                state: "verified".to_string(),
                at: i as f64,
            });
        }
        journal_write(&journal, &rows).unwrap();
        let next_req = new_request_id();
        let (_, fresh) =
            journal_begin(&journal, &account, &next_req, "987654321098765", true, 999.0).unwrap();
        assert!(fresh);
        let all = journal_read(&journal).unwrap();
        let terminals = all.iter().filter(|r| is_terminal(&r.state)).count();
        assert_eq!(terminals, 256);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn favorites_parser_is_tolerant_and_tracks_completeness() {
        let root = json!({
            "code": 0,
            "data": {
                "bookshelf_video_list": [
                    {"book_info": {"book_id": "123456789012345", "series_title": "示例剧", "series_cover": "https://example.test/c.jpg", "episode_cnt": 80}},
                    {"book_info": {"book_id_str": "223456789012345", "title": "第二部", "cover": "https://example.test/d.jpg", "serial_count": "60"}},
                    {"book_info": {"book_id": "bad"}}
                ],
                "has_more": false
            }
        });
        let page = parse_favorites_root(&root).unwrap();
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.items[0].series_id, "123456789012345");
        assert_eq!(page.items[0].title, "示例剧");
        assert_eq!(page.items[0].episode_count, 80);
        assert_eq!(page.items[1].series_id, "223456789012345");
        assert_eq!(page.items[1].episode_count, 60);
        // 有非法条目时列表不完整，不能用于确认取消收藏
        assert!(!page.complete);
        assert!(!page.has_more);

        let complete_root = json!({
            "code": 0,
            "data": {"list": [{"book_id": "123456789012345", "book_name": "示例剧"}], "has_more": false}
        });
        let page = parse_favorites_root(&complete_root).unwrap();
        assert!(page.complete);
        assert_eq!(page.items[0].title, "示例剧");

        let rejected = parse_favorites_root(&json!({"code": 1009})).unwrap_err();
        assert_eq!(rejected.message(), "手机收藏读取未完成，请稍后重试。");

        // 线上实际形状：data.video_shelf_info，条目仅含 series_id 与书架字段（无标题/封面）
        let live_shape = json!({
            "code": 0,
            "data": {
                "max_bookshelf_cnt": 1000,
                "video_shelf_info": [
                    {"book_type": 2, "collect_time": 1797000000, "content_type": 0,
                     "is_custom_group": false, "modify_time": 1797000001,
                     "series_id": "7710503618658454553", "video_category_type": "short_play"}
                ]
            },
            "message": ""
        });
        let page = parse_favorites_root(&live_shape).unwrap();
        assert!(page.complete);
        assert!(!page.has_more);
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].series_id, "7710503618658454553");
        assert!(page.items[0].title.is_empty());
        assert_eq!(page.items[0].episode_count, 0);
    }

    #[test]
    fn reservations_parser_and_observed_membership() {
        let root = json!({
            "code": 0,
            "data": {
                "subscribe_items": [
                    {
                        "has_subscribed": true,
                        "is_online": false,
                        "item_id": "123456789012345",
                        "name": "预约剧",
                        "subscribe_data": {
                            "series_id": "223456789012345",
                            "title": "预约剧",
                            "cover": "https://example.test/a.jpg",
                            "episode_cnt": 30,
                            "video_detail": {"series_title": "预约剧详情", "series_cover": "https://example.test/b.jpg", "episode_cnt": 40}
                        },
                        "schedule_publish_time": 1700000000
                    },
                    {"has_subscribed": false, "is_online": false, "item_id": "323456789012345"}
                ],
                "has_more": false
            }
        });
        let page = parse_reservations_page(&root, 0, false).unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].series_id, "223456789012345");
        assert_eq!(page.items[0].title, "预约剧详情");
        assert_eq!(page.items[0].episode_count, 40);
        assert_eq!(page.items[0].reservation_id, "123456789012345");
        assert_eq!(page.items[0].publish_at, Some(1_700_000_000));
        assert_eq!(page.unsupported_count, 1);
        assert!(!page.has_more);

        // 分区不匹配报错
        let mismatch = parse_reservations_page(&root, 0, true).unwrap_err();
        assert_eq!(mismatch.message(), "预约分区不匹配，请重新读取");

        // 页数据用于 observed_membership（纯函数）
        let offline = ReservationPage {
            kind: "reservations".to_string(),
            online: false,
            offset: 0,
            items: vec![],
            has_more: false,
            next_offset: 0,
            unsupported_count: 0,
        };
        let online = ReservationPage {
            kind: "reservations".to_string(),
            online: true,
            offset: 0,
            items: vec![ReservationItem {
                series_id: "223456789012345".to_string(),
                title: "预约剧".to_string(),
                cover: String::new(),
                episode_count: 10,
                reservation_id: "123456789012345".to_string(),
                online: true,
                note: String::new(),
                publish_at: None,
            }],
            has_more: false,
            next_offset: 0,
            unsupported_count: 0,
        };
        let offline2 = offline.clone();
        let online2 = online.clone();
        let observed = observed_reservation_with("123456789012345", move |is_online, _offset| {
            Ok(if is_online { online2.clone() } else { offline2.clone() })
        });
        assert_eq!(observed, Some(true));
        // 离线/在线都完整但不存在 -> Some(false)
        let offline3 = offline.clone();
        let online3 = online.clone();
        let observed = observed_reservation_with("923456789012345", move |is_online, _offset| {
            Ok(if is_online { online3.clone() } else { offline3.clone() })
        });
        assert_eq!(observed, Some(false));
        // 分页未前进 -> None
        let mut bad = offline.clone();
        bad.has_more = true;
        bad.next_offset = 0;
        let bad2 = bad.clone();
        let observed = observed_reservation_with("123456789012345", move |_, _| Ok(bad2.clone()));
        assert_eq!(observed, None);
        let _ = bad;
    }

    #[test]
    fn following_parser_handles_series_album_and_errors() {
        let video = json!({
            "video_id": "123456789012345",
            "common": {"title": " 追更剧 "},
            "expand": {"episode_cnt": 50, "latest_watched_vid_index": 12, "has_watched_latest_episode": false}
        });
        let root = json!({
            "code": 0,
            "data": {
                "mix_data": [
                    {"video": video},
                    {"album": {
                        "album_id": "223456789012345",
                        "album_name": "合集",
                        "album_video_list": [
                            {"video_id": "323456789012345", "common": {"title": "合集剧"}, "expand": {"episode_cnt": 10}},
                            {"expand": {"series_id": "423456789012345", "series_in_album_order": 2}}
                        ],
                        "video_count": 2,
                        "has_watched_latest_series_in_album": true
                    }}
                ],
                "comment_list_info": {"has_more": true, "cursor": "next-cursor"},
                "error_code": "0"
            }
        });
        let page = parse_following_page(&root, "0").unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].title, "追更剧");
        assert_eq!(page.items[0].episode_count, 50);
        assert_eq!(page.items[0].last_episode, Some(12));
        assert_eq!(page.items[0].caught_up, Some(false));
        assert_eq!(page.albums.len(), 1);
        assert_eq!(page.albums[0].album_id, "223456789012345");
        assert_eq!(page.albums[0].items.len(), 2);
        assert_eq!(page.albums[0].items[1].series_id, "423456789012345");
        assert!(page.albums[0].items[1].is_reference);
        assert_eq!(page.albums[0].items[1].order, Some(2));
        assert_eq!(page.albums[0].total_series, Some(2));
        assert_eq!(page.albums[0].caught_up, Some(true));
        assert_eq!(page.cursor, "next-cursor");
        assert!(page.has_more);

        // 分页不前进
        let err = parse_following_page(&root, "next-cursor").unwrap_err();
        assert_eq!(err.message(), "手机追更分页没有前进，请重新读取");
        // 非零 code
        let err = parse_following_page(&json!({"code": 1}), "0").unwrap_err();
        assert_eq!(err.message(), "手机追更读取未完成，已保留上次记录");

        // observed_membership：直接追更匹配；合集子项不算直接追更
        let page_clone = page.clone();
        assert_eq!(
            observed_following_with("123456789012345", move |_| Ok(page_clone.clone())),
            Some(true)
        );
        // 第二页返回空且 has_more=false 的页面 -> 未找到但完整 => Some(false)
        let first = FollowingPage {
            items: vec![],
            albums: vec![],
            cursor: "c1".to_string(),
            has_more: true,
            unsupported_count: 0,
        };
        let second = FollowingPage {
            items: vec![],
            albums: vec![],
            cursor: String::new(),
            has_more: false,
            unsupported_count: 0,
        };
        let mut calls = 0;
        let observed = observed_following_with("123456789012345", move |_| {
            calls += 1;
            Ok(if calls == 1 { first.clone() } else { second.clone() })
        });
        // 第一页无条目且 hasMore 时视为分页未前进 -> None
        assert_eq!(observed, None);
        let _ = video;
    }

    #[test]
    fn progress_validation_decision_bodies_and_matching() {
        let now = 1_700_000_000_000u64;
        let local = ProgressLocal {
            series_id: "123456789012345".to_string(),
            video_id: "223456789012345".to_string(),
            episode: 3,
            position_ms: 90_000,
            watched_at_ms: now - 5000,
        };
        assert!(validate_progress(&local, now, false).is_ok());
        let mut bad = local.clone();
        bad.video_id = "bad".to_string();
        assert_eq!(validate_progress(&bad, now, false).unwrap_err().message(), "进度与当前剧集不匹配");
        let mut old = local.clone();
        old.watched_at_ms = now - 2 * 86_400_000;
        assert!(validate_progress(&old, now, false).is_err());
        assert!(validate_progress(&old, now, true).is_ok());

        let remote = RemotePoint {
            video_id: local.video_id.clone(),
            index: 2,
            position_ms: 95_000,
            updated_at_ms: now - 10_000,
        };
        assert_eq!(progress_decision(&local, None), None);
        // 手机记录更新时间更晚
        let newer = RemotePoint { updated_at_ms: local.watched_at_ms, ..remote.clone() };
        assert_eq!(progress_decision(&local, Some(&newer)), Some("手机记录更新，已跳过上传。"));
        // 同集位置更靠后
        assert_eq!(
            progress_decision(&local, Some(&remote)),
            Some("手机续播位置已相同或更靠后，无需上传。")
        );
        // 同集更靠前 -> 允许上传
        let behind = RemotePoint { position_ms: 10_000, ..remote.clone() };
        assert_eq!(progress_decision(&local, Some(&behind)), None);
        // 分集不一致
        let diff = RemotePoint { video_id: "923456789012345".to_string(), ..remote.clone() };
        assert_eq!(
            progress_decision(&local, Some(&diff)),
            Some("手机与桌面的分集对应不一致，已跳过上传；本地记录已保留。")
        );
        // 手机已看到更后面（不同剧集/更后集数）
        let ahead = RemotePoint { video_id: "923456789012345".to_string(), index: 5, ..remote.clone() };
        assert_eq!(
            progress_decision(&local, Some(&ahead)),
            Some("手机已看到后面的集数，已跳过上传。")
        );
        // bodies 字段形态
        let (update, upload) = progress_bodies(&local).unwrap();
        let h = &update["update_datas"][0];
        assert_eq!(h["book_id"], json!(123456789012345i64));
        assert_eq!(h["vid"], json!(223456789012345i64));
        assert_eq!(h["vid_index"], json!(2));
        assert_eq!(h["current_play_position"], json!(90_000));
        assert_eq!(h["player_accumulate_total_time"], json!(90_000));
        assert_eq!(h["read_timestamp_ms"], json!(local.watched_at_ms));
        assert_eq!(h["update_timestamp_ms"], json!(local.watched_at_ms));
        assert_eq!(h["is_delete"], json!(false));
        assert_eq!(h["tone_id"], json!(0));
        let p = &upload["books"][0];
        assert_eq!(p["book_id"], json!("123456789012345"));
        assert_eq!(p["item_id"], json!("223456789012345"));
        assert_eq!(p["current_play_time"], json!(90_000));
        assert_eq!(p["player_cumulative_total_duration"], json!(90_000));
        assert_eq!(p["progress_type"], json!(0));
        assert_eq!(p["page_progress_rate"], json!(0.0));

        let matching = RemotePoint {
            video_id: local.video_id.clone(),
            index: 2,
            position_ms: 91_000,
            updated_at_ms: local.watched_at_ms,
        };
        assert!(progress_matches(&local, Some(&matching)));
        let off = RemotePoint { updated_at_ms: local.watched_at_ms + 1, ..matching.clone() };
        assert!(!progress_matches(&local, Some(&off)));
        let off = RemotePoint { position_ms: 92_500, ..matching.clone() };
        assert!(!progress_matches(&local, Some(&off)));
    }

    #[test]
    fn history_point_parsing_and_journal_roundtrip() {
        let row = json!({
            "book_info": {"book_id_str": "123456789012345", "series_title": "历史剧", "series_cover": "https://example.test/h.jpg", "episode_cnt": 80},
            "read_progress": {
                "vid": "223456789012345",
                "vid_index": 4,
                "current_play_position": 123456,
                "read_timestamp_ms": "1700000000000",
                "update_timestamp_ms": 1700000001000i64
            },
            "is_delete": false
        });
        let point = remote_point(&row).unwrap();
        assert_eq!(point.video_id, "223456789012345");
        assert_eq!(point.index, 4);
        assert_eq!(point.position_ms, 123456);
        assert_eq!(point.updated_at_ms, 1_700_000_001_000);
        let raw = HistoryRowRaw { rid: "123456789012345".to_string(), is_delete: false, row };
        let entry = history_entry_from_row(&raw).unwrap();
        assert_eq!(entry.title, "历史剧");
        assert_eq!(entry.episode, 5);
        assert_eq!(entry.episode_count, 80);

        // 分页解析与完整性错误
        let root = json!({
            "code": 0,
            "data": {
                "data_list": [{"book_info": {"book_id_str": "123456789012345"}, "read_progress": {"vid": "223456789012345"}}],
                "has_more": true,
                "next_offset": 20
            }
        });
        let parsed = parse_history_root(&root, 0).unwrap();
        assert!(parsed.has_more);
        assert_eq!(parsed.next_offset, 20);
        assert_eq!(parsed.rows.len(), 1);
        let bad = json!({"code": 0, "data": {"data_list": [], "has_more": true, "next_offset": 20}});
        assert_eq!(
            parse_history_root(&bad, 0).unwrap_err().message(),
            "手机历史分页为空，未上传。"
        );
        let bad = json!({"code": 0, "data": {"data_list": [], "has_more": true}});
        assert_eq!(
            parse_history_root(&bad, 0).unwrap_err().message(),
            "手机进度字段不完整，未上传；本地记录已保留。"
        );
        let bad = json!({"code": 0, "data": {"data_list": []}});
        assert_eq!(
            parse_history_root(&bad, 0).unwrap_err().message(),
            "无法确认手机历史完整性，未上传。"
        );

        // 进度记账 DPAPI 往返（不保存明文 key）
        let dir = temp_dir("progress-journal");
        let path = journal_path(&dir.join(crate::device::DEVICE_FILE), PROGRESS_JOURNAL_FILE);
        let mut rows = Map::new();
        rows.insert(
            "account:123456789012345".to_string(),
            json!({"state": "unknown", "stage": "history_dispatched", "local": {"seriesId": "123456789012345"}, "at": 1700000000000u64}),
        );
        progress_journal_save(&path, &rows).unwrap();
        let raw = fs::read(&path).unwrap();
        assert!(!raw.windows(15).any(|w| w == b"123456789012345"));
        let loaded = progress_journal_read(&path).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.get("account:123456789012345").unwrap()["stage"], json!("history_dispatched"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cursor_and_identity_helpers() {
        assert_eq!(cursor_value("").unwrap(), "0");
        assert_eq!(cursor_value("0100_a-").unwrap(), "0100_a-");
        assert!(cursor_value(&"a".repeat(2049)).is_err());
        assert!(cursor_value("abc\n").is_err());
        assert!(valid_identity19("12345678"));
        assert!(!valid_identity19("1234567"));
        assert!(!valid_identity19("02345678"));
        assert!(!valid_identity19("9999999999999999999"));
        assert!(valid_identity23("123456789012345678901234"));
        assert!(!valid_identity23("1234567890123456789012345"));
        assert!(valid_request_id("abcdefghijklmnop"));
        assert!(!valid_request_id("short"));
    }
}
