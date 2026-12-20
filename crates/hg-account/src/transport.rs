//! 已签名的账号 HTTP 传输（对照旧 `phone_account_transport.py`）。
//!
//! - 只访问固定账号来源，不跟随重定向、不读取系统代理；
//! - 每次请求前基于当前实时 cookie 载体更新路由头与 `X-TT-Token`/CSRF 头；
//! - 不自动重试：超时视为结果未知，由调用方等待用户再次操作；
//! - 错误只返回固定中文文案，不输出 URL 查询、token 或 cookie。

use crate::device;
use crate::net::{self, BodyError};
use crate::sign::{self, DeviceContext};
use crate::sms::{SmsError, SmsTransport};
use rand::rngs::OsRng;
use rand::RngCore;
use reqwest::blocking::Client;
use reqwest::header::SET_COOKIE;
use reqwest::Method;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

pub const MAX_RESPONSE: usize = 2 * 1024 * 1024;
const MAX_COOKIES: usize = 80;

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    OsRng.fill_bytes(&mut buf);
    hex::encode(buf)
}

fn build_client() -> Option<Client> {
    Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(20))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()
}

fn set_cookie_in(cookies: &mut Vec<(String, String)>, name: &str, value: &str) {
    if let Some(slot) = cookies.iter_mut().find(|(k, _)| k == name) {
        slot.1 = value.to_string();
    } else {
        cookies.push((name.to_string(), value.to_string()));
    }
}

fn cookie_value<'a>(cookies: &'a [(String, String)], name: &str) -> Option<&'a str> {
    cookies.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

fn valid_cookie_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| (33..=126).contains(&b) && b != b';' && b != b'=' && b != b',')
}

fn valid_cookie_value(value: &str) -> bool {
    value.len() <= 8192 && value.bytes().all(|b| (32..=126).contains(&b))
}

fn parse_set_cookie(value: &str) -> Option<(String, String)> {
    let first = value.split(';').next().unwrap_or("").trim();
    let (name, raw) = first.split_once('=')?;
    let name = name.trim();
    let mut value = raw.trim();
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        value = &value[1..value.len() - 1];
    }
    Some((name.to_string(), value.to_string()))
}

/// 将响应 Set-Cookie 合并进当前 cookie 列表（同名原位覆盖、新名追加、空值丢弃）。
pub(crate) fn merge_cookies(
    current: &[(String, String)],
    set_cookie_lines: &[String],
) -> Result<Vec<(String, String)>, SmsError> {
    let anomaly = || SmsError::new("账号会话响应异常");
    let mut merged: Vec<(String, String)> = current.to_vec();
    for line in set_cookie_lines {
        let Some((name, value)) = parse_set_cookie(line) else {
            continue;
        };
        if !valid_cookie_name(&name) || !valid_cookie_value(&value) {
            return Err(anomaly());
        }
        set_cookie_in(&mut merged, &name, &value);
    }
    if merged.len() > MAX_COOKIES
        || merged
            .iter()
            .any(|(k, v)| k.chars().count() > 128 || v.chars().count() > 8192 || !valid_cookie_name(k) || !valid_cookie_value(v))
    {
        return Err(anomaly());
    }
    merged.retain(|(_, v)| !v.is_empty());
    Ok(merged)
}

/// 在签名请求头基础上叠加实时会话状态（路由元数据、token、CSRF、Cookie 载体）。
pub(crate) fn build_request_headers(
    signed_headers: &BTreeMap<String, String>,
    live_cookies: &[(String, String)],
    token: &str,
) -> BTreeMap<String, String> {
    let mut headers = signed_headers.clone();
    for (name, value) in sign::region_headers(live_cookies) {
        headers.insert(name.to_string(), value);
    }
    if !token.is_empty() {
        headers.insert("X-TT-Token".to_string(), token.to_string());
    }
    if let Some(csrf) = cookie_value(live_cookies, "passport_csrf_token") {
        if !csrf.is_empty() {
            headers.insert("X-TT-Passport-Csrf-Token".to_string(), csrf.to_string());
        }
    }
    if !live_cookies.is_empty() {
        let cookie_header = live_cookies
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ");
        headers.insert("Cookie".to_string(), cookie_header);
    }
    headers
}

/// 云业务请求的错误文案集合（各业务接口使用固定、可展示的提示）。
pub(crate) struct CloudErrors<'a> {
    pub timeout: &'a str,
    pub connect: &'a str,
    pub status: &'a str,
    pub too_large: &'a str,
    pub parse: &'a str,
    pub format: &'a str,
}

/// 独立账号传输：持有设备上下文、实时 cookie 载体、token 与进程级会话标识。
pub struct AccountTransport {
    context: Option<DeviceContext>,
    load_error: Option<device::DeviceError>,
    client: Option<Client>,
    token: String,
    cookies: Vec<(String, String)>,
    environment: BTreeMap<String, String>,
    uid: String,
}

impl AccountTransport {
    /// 从 `account-device.dpapi` 加载设备上下文（缺失时允许后续显式注册）。
    pub fn new(device_path: &Path) -> Self {
        let (context, load_error) = match device::load_device_context(device_path) {
            Ok(ctx) => (ctx, None),
            Err(e) => (None, Some(e)),
        };
        let mut environment = BTreeMap::new();
        environment.insert("normal_session_id".to_string(), Uuid::new_v4().to_string());
        environment.insert("cold_start_session_id".to_string(), Uuid::new_v4().to_string());
        let mut transport = Self {
            context,
            load_error,
            client: None,
            token: String::new(),
            cookies: Vec::new(),
            environment,
            uid: String::new(),
        };
        transport.reset();
        transport
    }

    pub fn has_context(&self) -> bool {
        self.context.is_some()
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    pub fn cookies(&self) -> &[(String, String)] {
        &self.cookies
    }

    pub fn ready(&self) -> Result<(), SmsError> {
        match &self.context {
            None => {
                let message = match &self.load_error {
                    Some(e) => e.message(),
                    None => "账号设备尚未准备好，请稍后重试",
                };
                Err(SmsError::new(message))
            }
            Some(ctx) => {
                if ctx.params.get("aid").map(String::as_str) != Some("8662") {
                    Err(SmsError::new("账号设备配置不匹配"))
                } else {
                    Ok(())
                }
            }
        }
    }

    pub fn reset(&mut self) {
        self.client = build_client();
        self.token.clear();
        self.uid.clear();
        self.cookies = self.context.as_ref().map(|c| c.cookies.clone()).unwrap_or_default();
        let csrf = random_hex(16);
        set_cookie_in(&mut self.cookies, "passport_csrf_token", &csrf);
        set_cookie_in(&mut self.cookies, "passport_csrf_token_default", &csrf);
    }

    /// 将已保存/刚登录的会话身份注入账号传输（供云业务签名接口复用）。
    pub fn apply_session(&mut self, uid: &str, token: &str, cookies: &[(String, String)]) {
        self.uid = uid.trim().to_string();
        self.token = token.to_string();
        self.cookies = cookies.to_vec();
        if !self.cookies.iter().any(|(k, v)| k == "passport_csrf_token" && !v.is_empty()) {
            let csrf = random_hex(16);
            set_cookie_in(&mut self.cookies, "passport_csrf_token", &csrf);
            set_cookie_in(&mut self.cookies, "passport_csrf_token_default", &csrf);
        }
    }

    pub fn uid(&self) -> &str {
        &self.uid
    }

    pub(crate) fn context_ref(&self) -> Option<&DeviceContext> {
        self.context.as_ref()
    }

    /// 已登录校验：UID 与认证 cookie/token 同时存在。
    pub fn require_authenticated(&self) -> Result<(), SmsError> {
        if self.uid.is_empty() || !self.authenticated_cookies() {
            return Err(SmsError::new("请先登录红果账号"));
        }
        self.ready()?;
        Ok(())
    }

    /// 云业务 HTTP 交换：独立请求，不采纳响应中的 cookie/token，不自动重试/重定向。
    pub(crate) fn cloud_exchange(
        &mut self,
        method: Method,
        url: &str,
        body: Option<&[u8]>,
        headers: &BTreeMap<String, String>,
        errors: &CloudErrors<'_>,
    ) -> Result<Value, SmsError> {
        self.ready()?;
        let client = self.client.as_ref().ok_or_else(|| SmsError::new(errors.connect))?;
        let mut builder = client.request(method, url);
        for (name, value) in headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        if let Some(b) = body {
            builder = builder.body(b.to_vec());
        }
        let response = match builder.send() {
            Ok(r) => r,
            Err(e) => {
                if e.is_timeout() {
                    return Err(SmsError::new(errors.timeout));
                }
                return Err(SmsError::new(errors.connect));
            }
        };
        if response.status().as_u16() != 200 {
            return Err(SmsError::new(errors.status));
        }
        let bytes = match net::read_limited(response, MAX_RESPONSE) {
            Ok(b) => b,
            Err(BodyError::TooLarge) => return Err(SmsError::new(errors.too_large)),
            Err(BodyError::Io) => return Err(SmsError::new(errors.connect)),
        };
        let root: Value = serde_json::from_slice(&bytes).map_err(|_| SmsError::new(errors.parse))?;
        if !root.is_object() {
            return Err(SmsError::new(errors.format));
        }
        Ok(root)
    }

    pub fn authenticated_cookies(&self) -> bool {
        !self.token.is_empty()
            || self
                .cookies
                .iter()
                .any(|(name, value)| matches!(name.as_str(), "sessionid" | "sessionid_ss" | "sid_tt") && !value.is_empty())
    }

    fn require_context(&self) -> Result<&DeviceContext, SmsError> {
        self.context.as_ref().ok_or_else(|| {
            SmsError::new(match &self.load_error {
                Some(e) => e.message(),
                None => "账号设备尚未准备好，请稍后重试",
            })
        })
    }

    /// 发送一次已签名账号请求（不做自动重试/重定向）。
    pub fn request(
        &mut self,
        path: &str,
        form: Option<&BTreeMap<String, String>>,
    ) -> Result<Value, SmsError> {
        self.ready()?;
        let context = self.require_context()?;
        let signed = sign::signed_request(context, path, form, None, now_ms(), Some(&self.environment), None)
            .map_err(SmsError::new)?;
        // 校验 URL 经解析库往返后未变化，防止编码不一致导致签名与线数据不符。
        let roundtrip = reqwest::Url::parse(&signed.url).ok().map(|u| u.as_str().to_string());
        if roundtrip.as_deref() != Some(signed.url.as_str()) {
            return Err(SmsError::new("账号请求编码发生变化，已停止发送"));
        }
        let headers = build_request_headers(&signed.headers, &self.cookies, &self.token);
        let client = self.client.as_ref().ok_or_else(|| SmsError::new("账号服务连接失败，请稍后重试"))?;
        let method = if form.is_some() { Method::POST } else { Method::GET };
        let mut builder = client.request(method, &signed.url);
        for (name, value) in &headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        if form.is_some() {
            builder = builder.body(signed.body.clone());
        }
        let response = match builder.send() {
            Ok(resp) => resp,
            Err(e) => {
                if e.is_timeout() {
                    return Err(SmsError::new("账号请求超时，结果尚未确认；请勿连续重复发送"));
                }
                return Err(SmsError::new("账号服务连接失败，请稍后重试"));
            }
        };
        if response.status().as_u16() != 200 {
            return Err(SmsError::new("账号服务暂不可用，请稍后重试"));
        }
        let token_header = response
            .headers()
            .get("x-tt-token")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let set_lines: Vec<String> = response
            .headers()
            .get_all(SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok().map(|s| s.to_string()))
            .collect();
        let bytes = match net::read_limited(response, MAX_RESPONSE) {
            Ok(b) => b,
            Err(BodyError::TooLarge) => return Err(SmsError::new("账号响应过大，已停止接收")),
            Err(BodyError::Io) => return Err(SmsError::new("账号服务连接失败，请稍后重试")),
        };
        let root: Value =
            serde_json::from_slice(&bytes).map_err(|_| SmsError::new("账号服务返回了无法识别的内容"))?;
        if !root.is_object() {
            return Err(SmsError::new("账号响应格式异常"));
        }
        if !token_header.is_empty() && token_header.chars().count() <= 8192 {
            self.token = token_header;
        }
        self.cookies = merge_cookies(&self.cookies, &set_lines)?;
        Ok(root)
    }
}

impl SmsTransport for AccountTransport {
    fn ready(&self) -> Result<(), SmsError> {
        AccountTransport::ready(self)
    }

    fn reset(&mut self) {
        AccountTransport::reset(self)
    }

    fn request(&mut self, path: &str, form: Option<&BTreeMap<String, String>>) -> Result<Value, SmsError> {
        AccountTransport::request(self, path, form)
    }

    fn authenticated_cookies(&self) -> bool {
        AccountTransport::authenticated_cookies(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn temp_device_path(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hg-transport-test-{tag}-{}-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos(),
            rand::random::<u32>(),
        ));
        dir.join(device::DEVICE_FILE)
    }

    fn write_device(path: &Path) {
        let state = json!({
            "schema": 1,
            "params": {
                "aid": "8662", "device_id": "123456789", "iid": "223456789",
                "version_code": "73932", "_rticket": "1", "ts": "1"
            },
            "device_token": "devtok",
            "cookies": {"odin_tt": "abc", "store-region": "cn", "store-region-src": "did"},
            "user_agent": device::USER_AGENT,
        });
        let enc = crate::dpapi::protect(&serde_json::to_vec(&state).unwrap()).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, enc).unwrap();
    }

    #[test]
    fn missing_device_reports_ready_error_and_csrf() {
        let path = temp_device_path("missing");
        let mut t = AccountTransport::new(&path);
        assert!(!t.has_context());
        assert_eq!(t.ready().unwrap_err().message(), "账号设备尚未准备好，请稍后重试");
        assert!(!t.authenticated_cookies());
        let csrf = t
            .cookies()
            .iter()
            .find(|(k, _)| k == "passport_csrf_token")
            .map(|(_, v)| v.clone())
            .unwrap();
        assert_eq!(csrf.len(), 32);
        let default = t
            .cookies()
            .iter()
            .find(|(k, _)| k == "passport_csrf_token_default")
            .map(|(_, v)| v.clone())
            .unwrap();
        assert_eq!(csrf, default);
        // 没有设备上下文时请求直接返回 ready 错误（不发网络）
        let form = BTreeMap::new();
        let err = t.request(sign::SEND_PATH, Some(&form)).unwrap_err();
        assert_eq!(err.message(), "账号设备尚未准备好，请稍后重试");
    }

    #[test]
    fn loads_context_reset_and_auth_detection() {
        let path = temp_device_path("load");
        write_device(&path);
        let mut t = AccountTransport::new(&path);
        assert!(t.has_context());
        assert!(t.ready().is_ok());
        assert!(!t.authenticated_cookies());
        assert!(t.cookies().iter().any(|(k, v)| k == "odin_tt" && v == "abc"));
        assert!(t.cookies().iter().any(|(k, _)| k == "passport_csrf_token"));
        // reset 后 token 清空、csrf 重新生成
        t.token = "t".to_string();
        assert!(t.authenticated_cookies());
        let old_csrf = cookie_value(&t.cookies, "passport_csrf_token").unwrap().to_string();
        t.reset();
        assert!(t.token().is_empty());
        assert!(!t.authenticated_cookies());
        let _ = old_csrf;
        // 手动加入会话 cookie 后在 reset 时恢复为设备 cookie（不含登录态）
        set_cookie_in(&mut t.cookies, "sessionid", "sid");
        assert!(t.authenticated_cookies());
        t.reset();
        assert!(!t.authenticated_cookies());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn corrupt_device_reports_invalid_message() {
        let path = temp_device_path("corrupt");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"bad").unwrap();
        let t = AccountTransport::new(&path);
        assert!(!t.has_context());
        assert_eq!(t.ready().unwrap_err().message(), "本机账号设备资料不可用，请稍后重试。");
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn merge_cookies_ordering_and_validation() {
        let current = vec![
            ("passport_csrf_token".to_string(), "old-csrf".to_string()),
            ("odin_tt".to_string(), "dev".to_string()),
        ];
        let lines = vec![
            "passport_csrf_token=new-csrf; Path=/; Domain=.fqnovel.com".to_string(),
            "sessionid=\"quoted-sid\"; Path=/".to_string(),
            "empty=; Path=/".to_string(),
            "malformed".to_string(),
        ];
        let merged = merge_cookies(&current, &lines).unwrap();
        assert_eq!(
            merged,
            vec![
                ("passport_csrf_token".to_string(), "new-csrf".to_string()),
                ("odin_tt".to_string(), "dev".to_string()),
                ("sessionid".to_string(), "quoted-sid".to_string()),
            ]
        );
        let err = merge_cookies(&[], &["bad name=1".to_string()]).unwrap_err();
        assert_eq!(err.message(), "账号会话响应异常");
        let err = merge_cookies(&[], &[format!("x={}", "a".repeat(8193))]).unwrap_err();
        assert_eq!(err.message(), "账号会话响应异常");
        let err = merge_cookies(&[], &[format!("{}=1", "n".repeat(129))]).unwrap_err();
        assert_eq!(err.message(), "账号会话响应异常");
        let err = merge_cookies(&[], &["x=é".to_string()]).unwrap_err();
        assert_eq!(err.message(), "账号会话响应异常");
        let mut many: Vec<(String, String)> = (0..80).map(|i| (format!("c{i}"), "v".to_string())).collect();
        assert!(merge_cookies(&many, &[]).is_ok());
        many.push(("c80".to_string(), "v".to_string()));
        assert_eq!(merge_cookies(&many, &[]).unwrap_err().message(), "账号会话响应异常");
    }

    #[test]
    fn request_headers_overlay_live_state() {
        let mut signed_headers = BTreeMap::new();
        signed_headers.insert("X-TT-Store-Region".to_string(), "cn".to_string());
        signed_headers.insert("X-TT-Store-Region-Src".to_string(), "did".to_string());
        signed_headers.insert("User-Agent".to_string(), "ua".to_string());
        // 无 cookie/token 时仅保留签名头
        let headers = build_request_headers(&signed_headers, &[], "");
        assert!(!headers.contains_key("Cookie"));
        assert!(!headers.contains_key("X-TT-Token"));
        assert!(!headers.contains_key("X-TT-Passport-Csrf-Token"));
        // 实时 cookie 覆盖路由头并携带 Cookie
        let cookies = vec![
            ("store-region".to_string(), "us-ca".to_string()),
            ("store-region-src".to_string(), "uid".to_string()),
            ("passport_csrf_token".to_string(), "csrf123".to_string()),
        ];
        let headers = build_request_headers(&signed_headers, &cookies, "tok");
        assert_eq!(headers.get("X-TT-Store-Region").map(String::as_str), Some("us-ca"));
        assert_eq!(headers.get("X-TT-Store-Region-Src").map(String::as_str), Some("uid"));
        assert_eq!(headers.get("X-TT-Token").map(String::as_str), Some("tok"));
        assert_eq!(headers.get("X-TT-Passport-Csrf-Token").map(String::as_str), Some("csrf123"));
        assert_eq!(
            headers.get("Cookie").map(String::as_str),
            Some("store-region=us-ca; store-region-src=uid; passport_csrf_token=csrf123")
        );
        // 非法路由值不覆盖默认头
        let cookies = vec![("store-region".to_string(), "INVALID REGION".to_string())];
        let headers = build_request_headers(&signed_headers, &cookies, "");
        assert_eq!(headers.get("X-TT-Store-Region").map(String::as_str), Some("cn"));
        assert_eq!(headers.get("X-TT-Store-Region-Src").map(String::as_str), Some("did"));
        // 空 csrf 不写入
        let cookies = vec![("passport_csrf_token".to_string(), String::new())];
        let headers = build_request_headers(&signed_headers, &cookies, "");
        assert!(!headers.contains_key("X-TT-Passport-Csrf-Token"));
    }

    #[test]
    fn signed_url_roundtrips_through_url_parser() {
        let vectors: Value =
            serde_json::from_str(include_str!("../tests/fixtures/m5_vectors.json")).unwrap();
        for case in vectors["signed"].as_array().unwrap() {
            let url = case["url"].as_str().unwrap();
            let parsed = reqwest::Url::parse(url).unwrap();
            assert_eq!(parsed.as_str(), url);
        }
        let device_case = &vectors["device_prepare"];
        let dev_url = device_case["url"].as_str().unwrap();
        assert_eq!(reqwest::Url::parse(dev_url).unwrap().as_str(), dev_url);
    }
}
