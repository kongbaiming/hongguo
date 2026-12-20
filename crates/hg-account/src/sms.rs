//! 手机号短信登录状态机（对照旧 `phone_account_flow.py`）。
//!
//! 约束：
//! - 每个用户动作最多触发一次短信/登录/验证请求，不做自动轮询或自动重试；
//! - 仅固定、无凭据错误文案可到达 UI；不记录手机号、验证码或挑战内容；
//! - 传输层负责已签名的独立账号会话（[`SmsTransport`]）。

use crate::sign::{LOGIN_PATH, SEND_PATH, VERIFY_PATH};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

pub use crate::sign::{LOGIN_PATH as LOGIN, SEND_PATH as SEND, USER_PATH as USER, VERIFY_PATH as VERIFY};

/// 固定的账号流程错误文案与可选安全业务码。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SmsError {
    message: String,
    code: Option<String>,
}

impl SmsError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self { message: message.into(), code: None }
    }

    pub(crate) fn with_code(message: impl Into<String>, code: Option<String>) -> Self {
        Self { message: message.into(), code }
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    /// 仅短数字业务码会保留。
    pub fn code(&self) -> Option<&str> {
        self.code.as_deref()
    }
}

impl std::fmt::Display for SmsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SmsError {}

/// 状态机依赖的最小账号传输接口。
pub trait SmsTransport {
    fn ready(&self) -> Result<(), SmsError>;
    fn reset(&mut self);
    fn request(&mut self, path: &str, form: Option<&BTreeMap<String, String>>) -> Result<Value, SmsError>;
    fn authenticated_cookies(&self) -> bool;
}

fn now_unix() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// 旧协议的简单混淆：每个字节 XOR 5 后转十六进制。
pub fn mixed(value: &str) -> String {
    let bytes: Vec<u8> = value.bytes().map(|b| b ^ 5).collect();
    hex::encode(bytes)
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

fn py_or<'a>(first: Option<&'a Value>, second: Option<&'a Value>) -> Option<&'a Value> {
    if py_truthy(first) { first } else { second }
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

fn is_ascii_digits(s: &str, min: usize, max: usize) -> bool {
    let b = s.as_bytes();
    (min..=max).contains(&b.len()) && b.iter().all(|c| c.is_ascii_digit())
}

fn nonzero_digits(s: &str) -> bool {
    s.bytes().any(|c| c != b'0')
}

/// 账号/用户标识：字符串或整数（非 bool），纯数字 5..=30 位且大于 0。
pub fn identifier(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => {
            if is_ascii_digits(s, 5, 30) && nonzero_digits(s) {
                s.clone()
            } else {
                String::new()
            }
        }
        Some(Value::Number(n)) => {
            if n.is_f64() {
                return String::new();
            }
            let s = n.to_string();
            if is_ascii_digits(&s, 5, 30) && nonzero_digits(&s) {
                s
            } else {
                String::new()
            }
        }
        _ => String::new(),
    }
}

fn short_text(value: Option<&Value>, maximum: usize) -> String {
    match value {
        Some(Value::String(s)) if !s.is_empty() && s.chars().count() <= maximum => s.clone(),
        _ => String::new(),
    }
}

fn is_business_code(s: &str) -> bool {
    let b = s.as_bytes();
    if b.is_empty() {
        return false;
    }
    let digits = if b[0] == b'-' { &b[1..] } else { b };
    (1..=6).contains(&digits.len()) && digits.iter().all(|c| c.is_ascii_digit())
}

/// 校验账号响应并返回 `data` 对象；错误只暴露固定文案与安全业务码。
pub(crate) fn checked<'a>(root: &'a Value, stage: &str) -> Result<&'a Map<String, Value>, SmsError> {
    let Some(root_map) = root.as_object() else {
        return Err(SmsError::new("账号响应格式异常"));
    };
    let data_value = root_map.get("data");
    let mut codes: Vec<&Value> = Vec::new();
    if let Some(Value::Object(data)) = data_value {
        if let Some(v) = data.get("error_code") {
            if !v.is_null() {
                codes.push(v);
            }
        }
    }
    if let Some(v) = root_map.get("error_code") {
        if !v.is_null() {
            codes.push(v);
        }
    }
    if let Some(v) = root_map.get("code") {
        if !v.is_null() {
            codes.push(v);
        }
    }
    let code: Option<&Value> = codes
        .iter()
        .copied()
        .find(|v| py_str(v) != "0")
        .or_else(|| codes.first().copied());
    let message = root_map.get("message").and_then(Value::as_str).unwrap_or("");
    let code_is_zero = code.map(|c| py_str(c) == "0").unwrap_or(false);
    let success_without_code = code.is_none() && message == "success";
    if message == "error" || (!code_is_zero && !success_without_code) {
        let mut safe_code: Option<String> = None;
        if let Some(value) = code {
            match value {
                Value::String(s) if is_business_code(s) => safe_code = Some(s.clone()),
                Value::Number(n) if !n.is_f64() => {
                    let s = n.to_string();
                    if is_business_code(&s) {
                        safe_code = Some(s);
                    }
                }
                _ => {}
            }
        }
        let mut text = match safe_code.as_deref() {
            Some("7") => "红果暂时拒绝此次请求，请勿连续重试",
            Some("14") => "账号签名或客户端参数未被红果接受",
            Some("2003") => "验证码无效或已过期，请核对后重试",
            Some("1009") => "账号会话已过期，请重新登录",
            _ => "红果未接受此次账号操作",
        }
        .to_string();
        if stage == "verify" && safe_code.as_deref() == Some("1045") {
            text = "红果尚未确认手机验证；如已发送，请勿重复发短信，稍后再确认".to_string();
        }
        let label = match stage {
            "send" => "获取验证码",
            "login" => "验证码登录",
            "verify" => "确认手机验证",
            "resume" => "验证后登录",
            "profile" => "核对登录账号",
            _ => "账号操作",
        };
        let detail = match safe_code.as_deref() {
            Some(c) => format!("{label}；错误码 {c}"),
            None => format!("{label}；未提供有效错误码"),
        };
        return Err(SmsError::with_code(format!("{text}（{detail}）"), safe_code));
    }
    let Some(Value::Object(data)) = data_value else {
        return Err(SmsError::new("账号响应缺少资料"));
    };
    Ok(data)
}

#[derive(Clone)]
struct Challenge {
    encrypt_uid: String,
    sms_code_key: String,
    #[allow(dead_code)]
    mobile_ticket: String,
    log_id: String,
    destination: String,
    sms_content: String,
    expires: f64,
}

impl std::fmt::Debug for Challenge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Challenge")
            .field("destination", &"<已隐藏>")
            .field("sms_content", &"<已隐藏>")
            .field("expires", &self.expires)
            .finish()
    }
}

fn valid_destination(s: &str) -> bool {
    let rest = s.strip_prefix('+').unwrap_or(s);
    is_ascii_digits(rest, 3, 20)
}

fn parse_challenge(root: &Value, now: f64) -> Result<Option<Challenge>, SmsError> {
    let Some(root_map) = root.as_object() else {
        return Ok(None);
    };
    let Some(Value::Object(data)) = root_map.get("data") else {
        return Ok(None);
    };
    let uid = short_text(data.get("encrypt_uid"), 4096);
    let key = short_text(data.get("sms_code_key"), 4096);
    if uid.is_empty() || key.is_empty() {
        return Ok(None);
    }
    let Some(Value::Array(ways)) = data.get("verify_ways") else {
        return Err(SmsError::new("红果要求额外验证，但未提供可用的验证方式"));
    };
    if ways.len() > 10 {
        return Err(SmsError::new("红果要求额外验证，但未提供可用的验证方式"));
    }
    for way in ways {
        let Some(way_map) = way.as_object() else {
            continue;
        };
        if !way_map.contains_key("channel_mobile") || !way_map.contains_key("sms_content") {
            continue;
        }
        let mut destination_value = way_map.get("channel_mobile");
        if let Some(Value::Array(list)) = destination_value {
            if let Some(first) = list.first() {
                destination_value = Some(first);
            }
        }
        let destination = match destination_value {
            Some(Value::String(s)) if valid_destination(s) => s.clone(),
            _ => return Err(SmsError::new("红果的手机验证指引不完整，请重新登录")),
        };
        let content = short_text(way_map.get("sms_content"), 500);
        if content.is_empty() {
            return Err(SmsError::new("红果的手机验证指引不完整，请重新登录"));
        }
        let log_id = match data.get("event_params") {
            None => String::new(),
            Some(Value::String(s)) => {
                if s.chars().count() <= 8192 {
                    match serde_json::from_str::<Value>(s) {
                        Ok(Value::Object(m)) => short_text(m.get("log_id"), 4096),
                        _ => String::new(),
                    }
                } else {
                    String::new()
                }
            }
            Some(Value::Object(m)) => short_text(m.get("log_id"), 4096),
            Some(_) => String::new(),
        };
        return Ok(Some(Challenge {
            encrypt_uid: uid,
            sms_code_key: key,
            mobile_ticket: short_text(data.get("mobile_ticket"), 4096),
            log_id,
            destination,
            sms_content: content,
            expires: now + 300.0,
        }));
    }
    Err(SmsError::new("红果要求的验证方式尚不支持，请在手机红果检查账号状态"))
}

/// 展示给 UI 的手机验证指引（仅用于界面展示，不写入日志）。
#[derive(Clone, PartialEq, Eq)]
pub struct Verification {
    pub kind: String,
    pub destination: String,
    pub content: String,
    pub expires_in: u32,
}

impl std::fmt::Debug for Verification {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Verification")
            .field("kind", &self.kind)
            .field("destination", &"<已隐藏>")
            .field("content", &"<已隐藏>")
            .field("expires_in", &self.expires_in)
            .finish()
    }
}

/// 登录流程状态快照。
#[derive(Clone, PartialEq, Eq)]
pub struct SmsStatus {
    pub authenticated: bool,
    pub phase: String,
    pub display_name: String,
    pub retry_after: u32,
    pub verification: Option<Verification>,
}

impl std::fmt::Debug for SmsStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SmsStatus")
            .field("authenticated", &self.authenticated)
            .field("phase", &self.phase)
            .field("display_name_chars", &self.display_name.chars().count())
            .field("retry_after", &self.retry_after)
            .field("verification", &self.verification.is_some())
            .finish()
    }
}

fn countdown(value: f64) -> u32 {
    if !value.is_finite() {
        return 0;
    }
    let truncated = value.trunc();
    if truncated <= 0.0 {
        0
    } else if truncated >= u32::MAX as f64 {
        u32::MAX
    } else {
        truncated as u32
    }
}

/// 手机号短信登录状态机（每个用户动作最多一次网络请求）。
pub struct AccountFlow<T: SmsTransport> {
    transport: T,
    clock: Box<dyn Fn() -> f64 + Send>,
    phase: &'static str,
    phone: String,
    code: String,
    uid: String,
    name: String,
    next_send: f64,
    next_verify: f64,
    code_expires: f64,
    challenge: Option<Challenge>,
    mobile_ticket: String,
}

impl<T: SmsTransport> AccountFlow<T> {
    pub fn new(transport: T) -> Self {
        Self::with_clock(transport, Box::new(now_unix))
    }

    pub(crate) fn with_clock(transport: T, clock: Box<dyn Fn() -> f64 + Send>) -> Self {
        Self {
            transport,
            clock,
            phase: "idle",
            phone: String::new(),
            code: String::new(),
            uid: String::new(),
            name: String::new(),
            next_send: 0.0,
            next_verify: 0.0,
            code_expires: 0.0,
            challenge: None,
            mobile_ticket: String::new(),
        }
    }

    pub fn transport(&self) -> &T {
        &self.transport
    }

    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    pub fn uid(&self) -> &str {
        &self.uid
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    fn now(&self) -> f64 {
        (self.clock)()
    }

    fn clear_pending(&mut self) {
        self.phone.clear();
        self.code.clear();
        self.mobile_ticket.clear();
        self.code_expires = 0.0;
        self.challenge = None;
    }

    pub fn status(&mut self) -> SmsStatus {
        let now = self.now();
        if let Some(ch) = &self.challenge {
            if now >= ch.expires.min(self.code_expires) {
                self.clear_pending();
                self.phase = "expired";
            }
        }
        let retry_after = countdown(self.next_send - now + 0.999);
        let verification = self.challenge.as_ref().map(|ch| Verification {
            kind: "upsms".to_string(),
            destination: ch.destination.clone(),
            content: ch.sms_content.clone(),
            expires_in: countdown(ch.expires.min(self.code_expires) - now),
        });
        SmsStatus {
            authenticated: !self.uid.is_empty(),
            phase: self.phase.to_string(),
            display_name: self.name.clone(),
            retry_after,
            verification,
        }
    }

    /// 取消当前流程（保留短信冷却时间）。
    pub fn cancel(&mut self) -> SmsStatus {
        self.clear_pending();
        self.uid.clear();
        self.name.clear();
        self.transport.reset();
        self.phase = "idle";
        self.status()
    }

    pub fn send_code(&mut self, phone: &str) -> Result<SmsStatus, SmsError> {
        if !(phone.len() == 11 && phone.starts_with('1') && phone.bytes().skip(1).all(|b| b.is_ascii_digit())) {
            return Err(SmsError::new("请输入中国大陆 11 位手机号"));
        }
        self.transport.ready()?;
        if !self.uid.is_empty() {
            return Err(SmsError::new("请先退出当前账号"));
        }
        let now = self.now();
        if now < self.next_send {
            return Err(SmsError::new("请等待倒计时结束再获取验证码"));
        }
        self.clear_pending();
        self.transport.reset();
        self.phone = phone.to_string();
        self.next_send = now + 60.0;
        self.phase = "sending";
        let mut form = BTreeMap::new();
        form.insert("auto_read".to_string(), "0".to_string());
        form.insert("account_sdk_source".to_string(), "app".to_string());
        form.insert("passport_support_flow".to_string(), "captcha,verify".to_string());
        form.insert("unbind_exist".to_string(), mixed("1"));
        form.insert("mix_mode".to_string(), "1".to_string());
        form.insert("mobile".to_string(), mixed(&format!("+86{phone}")));
        form.insert("type".to_string(), mixed("24"));
        let exchange: Result<(String, i64), SmsError> = (|| {
            let root = self.transport.request(SEND_PATH, Some(&form))?;
            let data = checked(&root, "send")?;
            let ticket = short_text(data.get("mobile_ticket"), 4096);
            let retry: i64 = match data.get("retry_time") {
                None => 60,
                Some(Value::Number(n)) if !n.is_f64() => {
                    if let Some(i) = n.as_i64() {
                        i
                    } else if let Some(u) = n.as_u64() {
                        if u > i64::MAX as u64 { 600 } else { u as i64 }
                    } else {
                        60
                    }
                }
                Some(_) => 60,
            };
            Ok((ticket, retry))
        })();
        match exchange {
            Ok((ticket, retry)) => {
                self.mobile_ticket = ticket;
                let cooldown = retry.clamp(60, 600);
                self.next_send = now + cooldown as f64;
                self.code_expires = now + 300.0;
                self.phase = "code_sent";
                Ok(self.status())
            }
            Err(e) => {
                self.clear_pending();
                self.phase = "send_failed_or_unknown";
                Err(e)
            }
        }
    }

    pub fn login(&mut self, phone: &str, code: &str) -> Result<SmsStatus, SmsError> {
        self.transport.ready()?;
        let now = self.now();
        if self.phase != "code_sent" || phone != self.phone {
            return Err(SmsError::new("请先成功获取此手机号的验证码"));
        }
        if now >= self.code_expires {
            self.clear_pending();
            self.phase = "expired";
            return Err(SmsError::new("验证码已过期，请重新获取"));
        }
        if !is_ascii_digits(code, 4, 8) {
            return Err(SmsError::new("请输入 4–8 位短信验证码"));
        }
        if now < self.next_verify {
            return Err(SmsError::new("请稍后再验证，避免重复提交"));
        }
        self.code = code.to_string();
        self.next_verify = now + 5.0;
        match self.login_exchange(false) {
            Ok(status) => Ok(status),
            Err(e) => {
                self.code.clear();
                Err(e)
            }
        }
    }

    fn login_exchange(&mut self, retry: bool) -> Result<SmsStatus, SmsError> {
        let mut form = BTreeMap::new();
        form.insert("account_sdk_source".to_string(), "app".to_string());
        form.insert("passport_support_flow".to_string(), "captcha,verify".to_string());
        form.insert("mix_mode".to_string(), "1".to_string());
        form.insert("mobile".to_string(), mixed(&format!("+86{}", self.phone)));
        form.insert("code".to_string(), mixed(&self.code));
        if retry {
            let Some(challenge) = &self.challenge else {
                return Err(SmsError::new("验证会话已失效"));
            };
            form.insert("passport_mfa_retry_tag".to_string(), "1".to_string());
            form.insert("sms_code_key".to_string(), mixed(&challenge.sms_code_key));
        }
        let root = self.transport.request(LOGIN_PATH, Some(&form))?;
        let now = self.now();
        if let Some(challenge) = parse_challenge(&root, now)? {
            self.challenge = Some(challenge);
            self.phase = "verification_required";
            return Ok(self.status());
        }
        let data = checked(&root, if retry { "resume" } else { "login" })?;
        let selected = py_or(data.get("user_id_str"), data.get("user_id"));
        let uid = identifier(selected);
        if uid.is_empty() || !self.transport.authenticated_cookies() {
            return Err(SmsError::new("红果尚未返回完整的登录会话"));
        }
        if let (Some(a), Some(b)) = (data.get("user_id_str"), data.get("user_id")) {
            if identifier(Some(a)) != identifier(Some(b)) {
                return Err(SmsError::new("登录响应的账号身份不一致"));
            }
        }
        let name_selected = py_or(data.get("screen_name"), data.get("name"));
        let name = short_text(name_selected, 100);
        let display = if name.is_empty() { "红果账号".to_string() } else { name };
        self.uid = uid;
        self.name = display;
        self.clear_pending();
        self.phase = "authenticated";
        Ok(self.status())
    }

    pub fn continue_verification(&mut self) -> Result<SmsStatus, SmsError> {
        self.transport.ready()?;
        let now = self.now();
        let Some(challenge) = self.challenge.clone() else {
            return Err(SmsError::new("没有待续接的手机验证"));
        };
        if self.phase != "verification_required" {
            return Err(SmsError::new("没有待续接的手机验证"));
        }
        if now >= challenge.expires.min(self.code_expires) {
            self.clear_pending();
            self.phase = "expired";
            return Err(SmsError::new("验证已过期，请重新登录"));
        }
        if now < self.next_verify {
            return Err(SmsError::new("请稍后再确认手机验证"));
        }
        self.next_verify = now + 5.0;
        let mut form = BTreeMap::new();
        let mut put = |k: &str, v: &str| {
            form.insert(k.to_string(), v.to_string());
        };
        put("verify_ticket", "");
        put("new_verify_flow", "");
        put("verify_scene", "sms_login");
        put("verify_reason", "ato");
        put("copywriting_key", "sms_login");
        put("ies_safety_diversion_tag", "mfa");
        put("new_authn_sdk_version", "1.1.31");
        put("new_authn_sdk_verify_reason", "ato");
        put("new_authn_sdk_verify_scene", "sms_login");
        put("request_tag_from", "h5");
        put("encrypt_uid", &challenge.encrypt_uid);
        let biz_params = format!(
            "{{\"passport_mfa_retry_tag\":\"1\",\"sms_code_key\":{}}}",
            python_json_string(&challenge.sms_code_key)
        );
        put("biz_params", &biz_params);
        put("new_authn_sdk_log_id", &challenge.log_id);
        let root = self.transport.request(VERIFY_PATH, Some(&form))?;
        let data = checked(&root, "verify")?;
        let ticket_selected = py_or(data.get("ticket"), data.get("verify_ticket"));
        if short_text(ticket_selected, 4096).is_empty() {
            return Err(SmsError::new("红果尚未确认手机验证，请完成后再点继续"));
        }
        self.login_exchange(true)
    }
}

/// 对齐 Python `json.dumps(s, ensure_ascii=True)` 的字符串字面量（含代理对）。
fn python_json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c if (c as u32) < 0x7f => out.push(c),
            c if (c as u32) <= 0xffff => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => {
                let v = c as u32 - 0x10000;
                let hi = 0xd800 + (v >> 10);
                let lo = 0xdc00 + (v & 0x3ff);
                out.push_str(&format!("\\u{hi:04x}\\u{lo:04x}"));
            }
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    #[derive(Default)]
    struct FakeTransport {
        ready: bool,
        auth: bool,
        calls: Vec<(String, BTreeMap<String, String>)>,
        responses: std::collections::VecDeque<Result<Value, SmsError>>,
        resets: usize,
        auto_auth_on_login: bool,
    }

    impl SmsTransport for FakeTransport {
        fn ready(&self) -> Result<(), SmsError> {
            if self.ready { Ok(()) } else { Err(SmsError::new("账号设备尚未准备好，请稍后重试")) }
        }
        fn reset(&mut self) {
            self.resets += 1;
            self.auth = false;
        }
        fn request(&mut self, path: &str, form: Option<&BTreeMap<String, String>>) -> Result<Value, SmsError> {
            self.calls.push((path.to_string(), form.cloned().unwrap_or_default()));
            if self.auto_auth_on_login && path == LOGIN_PATH {
                self.auth = true;
            }
            self.responses.pop_front().unwrap_or_else(|| Err(SmsError::new("unexpected request")))
        }
        fn authenticated_cookies(&self) -> bool {
            self.auth
        }
    }

    fn clock_pair() -> (Arc<AtomicU64>, Box<dyn Fn() -> f64 + Send>) {
        let millis = Arc::new(AtomicU64::new(1_700_000_000_000));
        let c = millis.clone();
        let f = Box::new(move || (c.load(Ordering::SeqCst) as f64) / 1000.0);
        (millis, f)
    }

    fn set_clock(millis: &Arc<AtomicU64>, unix: f64) {
        millis.store((unix * 1000.0) as u64, Ordering::SeqCst);
    }

    fn flow_with(
        responses: Vec<Result<Value, SmsError>>,
    ) -> (AccountFlow<FakeTransport>, Arc<AtomicU64>) {
        let (clock, f) = clock_pair();
        let mut t = FakeTransport { ready: true, auto_auth_on_login: true, ..Default::default() };
        t.responses = responses.into();
        (AccountFlow::with_clock(t, f), clock)
    }

    #[test]
    fn mixed_matches_obfuscation() {
        assert_eq!(mixed("1"), "34");
        assert_eq!(mixed("24"), "3731");
        assert_eq!(mixed("+86"), "2e3d33");
        assert_eq!(mixed("13800138000"), "34363d353534363d353535");
    }

    #[test]
    fn identifier_rules() {
        assert_eq!(identifier(Some(&json!("123456789"))), "123456789");
        assert_eq!(identifier(Some(&json!(123456789))), "123456789");
        assert_eq!(identifier(Some(&json!(1234))), "");
        assert_eq!(identifier(Some(&json!("00000"))), "");
        assert_eq!(identifier(Some(&json!(true))), "");
        assert_eq!(identifier(Some(&json!(null))), "");
        assert_eq!(identifier(None), "");
    }

    #[test]
    fn checked_error_mapping_and_codes() {
        let err = checked(&json!({"message":"error","code":7,"data":{}}), "send").unwrap_err();
        assert_eq!(err.message(), "红果暂时拒绝此次请求，请勿连续重试（获取验证码；错误码 7）");
        assert_eq!(err.code(), Some("7"));
        let err = checked(&json!({"data":{"error_code":"1045"},"message":"error"}), "verify").unwrap_err();
        assert_eq!(
            err.message(),
            "红果尚未确认手机验证；如已发送，请勿重复发短信，稍后再确认（确认手机验证；错误码 1045）"
        );
        assert_eq!(err.code(), Some("1045"));
        let err = checked(&json!({"message":"error","code":"abc"}), "login").unwrap_err();
        assert_eq!(err.message(), "红果未接受此次账号操作（验证码登录；未提供有效错误码）");
        assert_eq!(err.code(), None);
        let err = checked(&json!({"message":"weird","data":{}}), "profile").unwrap_err();
        assert_eq!(err.message(), "红果未接受此次账号操作（核对登录账号；未提供有效错误码）");
        assert_eq!(checked(&json!([]), "send").unwrap_err().message(), "账号响应格式异常");
        assert_eq!(
            checked(&json!({"message":"success","code":0}), "send").unwrap_err().message(),
            "账号响应缺少资料"
        );
        let root = json!({"message":"success","code":0,"data":{"x":1}});
        let ok = checked(&root, "send").unwrap();
        assert_eq!(ok.get("x"), Some(&json!(1)));
        // 无 code 且 message=success 也视为成功
        assert!(checked(&json!({"message":"success","data":{}}), "send").is_ok());
    }

    #[test]
    fn parse_challenge_variants() {
        assert!(parse_challenge(&json!({"data":{"encrypt_uid":"u"}}), 0.0).unwrap().is_none());
        assert!(parse_challenge(&json!([]), 0.0).unwrap().is_none());
        let err = parse_challenge(
            &json!({"data":{"encrypt_uid":"u","sms_code_key":"k","verify_ways":"bad"}}),
            0.0,
        )
        .unwrap_err();
        assert_eq!(err.message(), "红果要求额外验证，但未提供可用的验证方式");
        let many: Vec<Value> = (0..11).map(|i| json!({"channel_mobile":"+8613800138000","sms_content":"x","i":i})).collect();
        let err = parse_challenge(
            &json!({"data":{"encrypt_uid":"u","sms_code_key":"k","verify_ways":many}}),
            0.0,
        )
        .unwrap_err();
        assert_eq!(err.message(), "红果要求额外验证，但未提供可用的验证方式");
        let err = parse_challenge(
            &json!({"data":{"encrypt_uid":"u","sms_code_key":"k","verify_ways":[{"channel_mobile":"12","sms_content":"x"}]}}),
            0.0,
        )
        .unwrap_err();
        assert_eq!(err.message(), "红果的手机验证指引不完整，请重新登录");
        let err = parse_challenge(
            &json!({"data":{"encrypt_uid":"u","sms_code_key":"k","verify_ways":[{"channel_mobile":"+86","sms_content":"x"}]}}),
            0.0,
        )
        .unwrap_err();
        assert_eq!(err.message(), "红果的手机验证指引不完整，请重新登录");
        let none = parse_challenge(
            &json!({"data":{"encrypt_uid":"u","sms_code_key":"k","verify_ways":[{"channel_mobile":"+8613800138000"}]}}),
            0.0,
        )
        .unwrap_err();
        assert_eq!(none.message(), "红果要求的验证方式尚不支持，请在手机红果检查账号状态");
        let ch = parse_challenge(
            &json!({"data":{
                "encrypt_uid":"u","sms_code_key":"k","mobile_ticket":"mt",
                "verify_ways":[{"skip":1},{"channel_mobile":["+8613800138000","x"],"sms_content":"请发送短信 ABC"}],
                "event_params":"{\"log_id\":\"L1\"}"
            }}),
            10.0,
        )
        .unwrap()
        .unwrap();
        assert_eq!(ch.destination, "+8613800138000");
        assert_eq!(ch.sms_content, "请发送短信 ABC");
        assert_eq!(ch.log_id, "L1");
        assert_eq!(ch.expires, 310.0);
        // event_params 过长字符串不解析
        let long = format!("{{\"log_id\":\"{}\"}}", "a".repeat(8200));
        let ch = parse_challenge(
            &json!({"data":{
                "encrypt_uid":"u","sms_code_key":"k",
                "verify_ways":[{"channel_mobile":"13800138000","sms_content":"内容"}],
                "event_params": long
            }}),
            0.0,
        )
        .unwrap()
        .unwrap();
        assert_eq!(ch.log_id, "");
    }

    #[test]
    fn send_login_flow_and_cooldown() {
        let (mut flow, clock) = flow_with(vec![
            Ok(json!({"message":"success","data":{"mobile_ticket":"mt","retry_time":90}})),
            Ok(json!({"message":"success","data":{"user_id_str":"123456789","user_id":123456789,"screen_name":"小红果"}})),
        ]);
        let err = flow.send_code("12345").unwrap_err();
        assert_eq!(err.message(), "请输入中国大陆 11 位手机号");
        assert!(flow.transport().calls.is_empty());

        let status = flow.send_code("13800138000").unwrap();
        assert_eq!(status.phase, "code_sent");
        assert_eq!(status.display_name, "");
        assert!(!status.authenticated);
        assert_eq!(status.retry_after, 90);
        assert!(status.verification.is_none());
        let (path, form) = &flow.transport().calls[0];
        assert_eq!(path, SEND_PATH);
        let expected_mobile = format!("2e3d33{}", mixed("13800138000"));
        assert_eq!(form.get("mobile").map(String::as_str), Some(expected_mobile.as_str()));
        assert_eq!(form.get("type").map(String::as_str), Some("3731"));
        assert_eq!(form.get("unbind_exist").map(String::as_str), Some("34"));
        assert_eq!(form.get("auto_read").map(String::as_str), Some("0"));
        assert_eq!(form.get("account_sdk_source").map(String::as_str), Some("app"));
        assert_eq!(form.get("passport_support_flow").map(String::as_str), Some("captcha,verify"));
        assert_eq!(form.get("mix_mode").map(String::as_str), Some("1"));
        assert_eq!(flow.transport().resets, 1);

        // 冷却期内再次发送被拒绝
        let err = flow.send_code("13800138000").unwrap_err();
        assert_eq!(err.message(), "请等待倒计时结束再获取验证码");

        // 错误手机号/阶段
        let err = flow.login("13900139000", "1234").unwrap_err();
        assert_eq!(err.message(), "请先成功获取此手机号的验证码");
        let err = flow.login("13800138000", "12").unwrap_err();
        assert_eq!(err.message(), "请输入 4–8 位短信验证码");
        let status = flow.login("13800138000", "123456").unwrap();
        assert!(status.authenticated);
        assert_eq!(status.phase, "authenticated");
        assert_eq!(status.display_name, "小红果");
        assert_eq!(flow.uid(), "123456789");
        let (path, form) = &flow.transport().calls[1];
        assert_eq!(path, LOGIN_PATH);
        assert_eq!(form.get("code").map(String::as_str), Some(mixed("123456").as_str()));
        let expected_mobile = format!("2e3d33{}", mixed("13800138000"));
        assert_eq!(form.get("mobile").map(String::as_str), Some(expected_mobile.as_str()));
        assert_eq!(form.get("account_sdk_source").map(String::as_str), Some("app"));
        // 已登录时再次发送被拒绝
        set_clock(&clock, 1_700_000_300.0);
        let err = flow.send_code("13800138000").unwrap_err();
        assert_eq!(err.message(), "请先退出当前账号");
    }

    #[test]
    fn retry_time_clamped_and_failure_state() {
        let (mut flow, clock) = flow_with(vec![
            Ok(json!({"message":"success","data":{"retry_time":5}})),
            Ok(json!({"message":"error","code":2003,"data":{}})),
            Ok(json!({"message":"success","data":{"retry_time":900}})),
        ]);
        let s = flow.send_code("13800138000").unwrap();
        assert_eq!(s.retry_after, 60);
        let base = 1_700_000_000.0;
        set_clock(&clock, base + 61.0);
        let err = flow.login("13800138000", "1234").unwrap_err();
        assert_eq!(err.message(), "验证码无效或已过期，请核对后重试（验证码登录；错误码 2003）");
        assert_eq!(flow.status().phase, "code_sent");
        // 5 秒内再次登录被限速
        let err = flow.login("13800138000", "1234").unwrap_err();
        assert_eq!(err.message(), "请稍后再验证，避免重复提交");
        set_clock(&clock, base + 70.0);
        let s = flow.send_code("13800138000").unwrap();
        assert_eq!(s.retry_after, 600);
    }

    #[test]
    fn send_failure_sets_unknown_and_preserves_cooldown() {
        let (mut flow, clock) = flow_with(vec![Err(SmsError::new("账号请求超时，结果尚未确认；请勿连续重复发送"))]);
        let err = flow.send_code("13800138000").unwrap_err();
        assert_eq!(err.message(), "账号请求超时，结果尚未确认；请勿连续重复发送");
        let status = flow.status();
        assert_eq!(status.phase, "send_failed_or_unknown");
        assert_eq!(status.retry_after, 60);
        let err = flow.send_code("13800138000").unwrap_err();
        assert_eq!(err.message(), "请等待倒计时结束再获取验证码");
        set_clock(&clock, 1_700_000_060.0);
        assert_eq!(flow.status().retry_after, 0);
    }

    #[test]
    fn expired_code_and_cancel_patterns() {
        let (mut flow, clock) = flow_with(vec![Ok(json!({"message":"success","data":{}}))]);
        flow.send_code("13800138000").unwrap();
        set_clock(&clock, 1_700_000_300.0);
        let err = flow.login("13800138000", "1234").unwrap_err();
        assert_eq!(err.message(), "验证码已过期，请重新获取");
        assert_eq!(flow.status().phase, "expired");
        // cancel 保留 next_send 冷却
        set_clock(&clock, 1_700_000_000.0 + 10.0);
        let (mut flow2, clock2) = flow_with(vec![Ok(json!({"message":"success","data":{}}))]);
        set_clock(&clock2, 1_700_000_000.0);
        flow2.send_code("13800138000").unwrap();
        set_clock(&clock2, 1_700_000_010.0);
        let s = flow2.cancel();
        assert_eq!(s.phase, "idle");
        assert_eq!(s.retry_after, 50);
        assert_eq!(flow2.transport().resets, 2);
        let err = flow2.send_code("13800138000").unwrap_err();
        assert_eq!(err.message(), "请等待倒计时结束再获取验证码");
    }

    #[test]
    fn challenge_verify_and_resume_flow() {
        let challenge = json!({
            "message":"success",
            "data":{
                "encrypt_uid":"U1","sms_code_key":"K1","mobile_ticket":"MT",
                "verify_ways":[{"channel_mobile":"+8613800138000","sms_content":"请发送短信至 10086"}],
                "event_params":{"log_id":"LOG1"}
            }
        });
        let (mut flow, clock) = flow_with(vec![
            Ok(json!({"message":"success","data":{}})),
            Ok(challenge),
            Ok(json!({"message":"success","data":{"ticket":"TK","verify_ticket":"TK2"}})),
            Ok(json!({"message":"success","data":{"user_id_str":"987654321","name":"续接昵称"}})),
        ]);
        flow.send_code("13800138000").unwrap();
        let status = flow.login("13800138000", "123456").unwrap();
        assert_eq!(status.phase, "verification_required");
        assert!(!status.authenticated);
        let verification = status.verification.unwrap();
        assert_eq!(verification.kind, "upsms");
        assert_eq!(verification.destination, "+8613800138000");
        assert_eq!(verification.content, "请发送短信至 10086");
        assert_eq!(verification.expires_in, 300);

        // 登录请求已预占 5 秒验证限速，稍后再确认手机验证
        set_clock(&clock, 1_700_000_005.0);
        let status = flow.continue_verification().unwrap();
        assert!(status.authenticated);
        assert_eq!(status.phase, "authenticated");
        assert_eq!(flow.uid(), "987654321");
        assert_eq!(flow.name(), "续接昵称");
        let calls = flow.transport().calls.clone();
        assert_eq!(calls.len(), 4);
        assert_eq!(calls[1].0, LOGIN_PATH);
        assert_eq!(calls[2].0, VERIFY_PATH);
        let verify_form = &calls[2].1;
        assert_eq!(verify_form.get("verify_ticket").map(String::as_str), Some(""));
        assert_eq!(verify_form.get("new_verify_flow").map(String::as_str), Some(""));
        assert_eq!(verify_form.get("verify_scene").map(String::as_str), Some("sms_login"));
        assert_eq!(verify_form.get("verify_reason").map(String::as_str), Some("ato"));
        assert_eq!(verify_form.get("copywriting_key").map(String::as_str), Some("sms_login"));
        assert_eq!(verify_form.get("ies_safety_diversion_tag").map(String::as_str), Some("mfa"));
        assert_eq!(verify_form.get("new_authn_sdk_version").map(String::as_str), Some("1.1.31"));
        assert_eq!(verify_form.get("new_authn_sdk_verify_reason").map(String::as_str), Some("ato"));
        assert_eq!(verify_form.get("new_authn_sdk_verify_scene").map(String::as_str), Some("sms_login"));
        assert_eq!(verify_form.get("request_tag_from").map(String::as_str), Some("h5"));
        assert_eq!(verify_form.get("encrypt_uid").map(String::as_str), Some("U1"));
        assert_eq!(
            verify_form.get("biz_params").map(String::as_str),
            Some("{\"passport_mfa_retry_tag\":\"1\",\"sms_code_key\":\"K1\"}")
        );
        assert_eq!(verify_form.get("new_authn_sdk_log_id").map(String::as_str), Some("LOG1"));
        assert_eq!(calls[3].0, LOGIN_PATH);
        let retry_form = &calls[3].1;
        assert_eq!(retry_form.get("passport_mfa_retry_tag").map(String::as_str), Some("1"));
        assert_eq!(retry_form.get("sms_code_key").map(String::as_str), Some(mixed("K1").as_str()));
        assert_eq!(retry_form.get("code").map(String::as_str), Some(mixed("123456").as_str()));
    }

    #[test]
    fn challenge_expiry_verify_errors_and_guards() {
        let challenge = json!({
            "message":"success",
            "data":{
                "encrypt_uid":"U1","sms_code_key":"K1",
                "verify_ways":[{"channel_mobile":"13800138000","sms_content":"内容"}],
                "event_params":{"log_id":"L"}
            }
        });
        let (mut flow, clock) = flow_with(vec![
            Ok(json!({"message":"success","data":{}})),
            Ok(challenge),
            Ok(json!({"message":"error","error_code":"1045","data":{}})),
            Ok(json!({"message":"success","data":{"ticket":"TK"}})),
            Ok(json!({"message":"success","data":{"user_id":"123456789"}})),
        ]);
        // 无挑战时继续 → 拒绝
        let err = flow.continue_verification().unwrap_err();
        assert_eq!(err.message(), "没有待续接的手机验证");
        flow.send_code("13800138000").unwrap();
        flow.login("13800138000", "123456").unwrap();
        // 5 秒内确认 → 限速
        let err = flow.continue_verification().unwrap_err();
        assert_eq!(err.message(), "请稍后再确认手机验证");
        set_clock(&clock, 1_700_000_005.0);
        let err = flow.continue_verification().unwrap_err();
        assert_eq!(
            err.message(),
            "红果尚未确认手机验证；如已发送，请勿重复发短信，稍后再确认（确认手机验证；错误码 1045）"
        );
        assert_eq!(err.code(), Some("1045"));
        // 继续处于限速；推进后成功
        set_clock(&clock, 1_700_000_011.0);
        let status = flow.continue_verification().unwrap();
        assert!(status.authenticated);
        assert_eq!(status.display_name, "红果账号");

        // 挑战过期
        let challenge = json!({
            "message":"success",
            "data":{
                "encrypt_uid":"U1","sms_code_key":"K1",
                "verify_ways":[{"channel_mobile":"13800138000","sms_content":"内容"}]
            }
        });
        let (mut flow, clock) = flow_with(vec![
            Ok(json!({"message":"success","data":{}})),
            Ok(challenge),
        ]);
        flow.send_code("13800138000").unwrap();
        flow.login("13800138000", "123456").unwrap();
        set_clock(&clock, 1_700_000_301.0);
        let status = flow.status();
        assert_eq!(status.phase, "expired");
        assert!(status.verification.is_none());
        set_clock(&clock, 1_700_000_302.0);
        let err = flow.continue_verification().unwrap_err();
        assert_eq!(err.message(), "没有待续接的手机验证");
    }

    #[test]
    fn login_identity_checks() {
        // 身份不一致
        let (mut flow, _) = flow_with(vec![
            Ok(json!({"message":"success","data":{}})),
            Ok(json!({"message":"error","code":7,"data":{}})),
        ]);
        flow.send_code("13800138000").unwrap();
        let _ = flow.login("13800138000", "1234").unwrap_err();
        // 重新发送并测试缺 ID / 不一致 / 缺认证 cookie
        let (mut flow, clock) = flow_with(vec![
            Ok(json!({"message":"success","data":{}})),
            Ok(json!({"message":"success","data":{"screen_name":"x"}})),
        ]);
        flow.send_code("13800138000").unwrap();
        let err = flow.login("13800138000", "123456").unwrap_err();
        assert_eq!(err.message(), "红果尚未返回完整的登录会话");
        set_clock(&clock, 1_700_000_006.0);
        let (mut flow2, _) = flow_with(vec![
            Ok(json!({"message":"success","data":{}})),
            Ok(json!({"message":"success","data":{"user_id_str":"123456789","user_id":"987654321"}})),
        ]);
        flow2.send_code("13800138000").unwrap();
        let err = flow2.login("13800138000", "123456").unwrap_err();
        assert_eq!(err.message(), "登录响应的账号身份不一致");
        let (mut flow3, _) = flow_with(vec![
            Ok(json!({"message":"success","data":{}})),
            Ok(json!({"message":"success","data":{"user_id_str":"123456789"}})),
        ]);
        flow3.transport_mut().auto_auth_on_login = false;
        flow3.send_code("13800138000").unwrap();
        let err = flow3.login("13800138000", "123456").unwrap_err();
        assert_eq!(err.message(), "红果尚未返回完整的登录会话");
    }
}
