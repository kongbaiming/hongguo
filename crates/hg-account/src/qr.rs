//! 红果 Web 扫码登录状态机（对应旧 `phone_account_qr.py` 的纯 Rust 实现）。
//!
//! 设计要点：
//! - 仅访问固定来源 `https://hongguoduanju.com` 的 Web 接口；扫码会话的 cookie 只保存在
//!   本次匿名会话内，不读取本机任何已有凭据。
//! - 手机确认后的身份只由 Passport `account/info/v2` 响应确认，二维码轮询载荷里的昵称不采信。
//! - 所有对 UI 暴露的错误文案均为固定中文消息，不回显服务端响应文本、token、cookie 或重定向地址。
//! - 网络层通过 `QrTransport` 抽象注入，单元测试可用假实现完整走通状态机。

use serde_json::Value;
use std::collections::HashSet;
use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub const ORIGIN: &str = "https://hongguoduanju.com";
pub const START_PATH: &str = "/passport/web/get_qrcode/";
pub const POLL_PATH: &str = "/passport/web/check_qrconnect/";
pub const IDENTITY_PATH: &str = "/passport/account/info/v2/";
pub const MAX_BODY: usize = 256 * 1024;
pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/130.0.0.0 Safari/537.36";
pub const LOGIN_COOKIE_NAMES: [&str; 8] = [
    "sessionid",
    "sessionid_ss",
    "sid_tt",
    "sid_guard",
    "uid_tt",
    "uid_tt_ss",
    "passport_csrf_token",
    "passport_csrf_token_default",
];

const MAX_SECRET: usize = 8192;
const POLL_INTERVAL_SECS: f64 = 2.0;
const POLL_LIMIT: u32 = 300;
const HANDOFF_SECS: f64 = 300.0;
const MAX_POLL_TRANSIENT: u32 = 3;

/// 固定文案错误：不携带服务端文本或任何凭据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrError(pub String);

impl std::fmt::Display for QrError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for QrError {}

pub(crate) fn fail(msg: &str) -> QrError {
    QrError(msg.to_string())
}

/// 单调时钟 + 墙上时钟抽象，便于测试过期/重试节奏。
pub trait Clock: Send {
    fn unix(&self) -> f64;
    fn mono(&self) -> f64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn unix(&self) -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)
    }

    fn mono(&self) -> f64 {
        static START: OnceLock<Instant> = OnceLock::new();
        START.get_or_init(Instant::now).elapsed().as_secs_f64()
    }
}

/// 手机确认后换取的登录会话材料（不实现 Debug 输出明文）。
#[derive(Clone, PartialEq, Eq)]
pub struct QrCredentials {
    pub cookies: Vec<(String, String)>,
    pub token: String,
}

impl std::fmt::Debug for QrCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QrCredentials")
            .field("cookies", &format_args!("<{} 项已隐藏>", self.cookies.len()))
            .field("token", &format_args!("<已隐藏>"))
            .finish()
    }
}

/// Passport 核验后的账号身份 + 同一隔离会话的当前凭据。
#[derive(Clone)]
pub struct QrAccount {
    pub uid: String,
    pub name: String,
    pub credentials: QrCredentials,
}

impl std::fmt::Debug for QrAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QrAccount")
            .field("uid", &"<已隐藏>")
            .field("name", &self.name)
            .field("credentials", &self.credentials)
            .finish()
    }
}

/// 一次二维码挑战（`text` 为二维码载荷，不在日志中输出）。
#[derive(Clone)]
pub struct QrChallenge {
    pub text: String,
    pub expires_at: f64,
}

impl std::fmt::Debug for QrChallenge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QrChallenge")
            .field("text", &"<二维码载荷已隐藏>")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum QrPhase {
    Idle,
    Creating,
    WaitingScan,
    WaitingConfirm,
    Confirming,
    Exchanging,
    Verifying,
    Verified,
    Expired,
    Cancelled,
    Error,
}

impl QrPhase {
    pub fn key(self) -> &'static str {
        match self {
            QrPhase::Idle => "idle",
            QrPhase::Creating => "creating",
            QrPhase::WaitingScan => "waiting-for-scan",
            QrPhase::WaitingConfirm => "waiting-for-confirmation",
            QrPhase::Confirming => "confirmation-received",
            QrPhase::Exchanging => "exchanging",
            QrPhase::Verifying => "verifying-identity",
            QrPhase::Verified => "identity-verified",
            QrPhase::Expired => "expired",
            QrPhase::Cancelled => "cancelled",
            QrPhase::Error => "error",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, QrPhase::Expired | QrPhase::Cancelled | QrPhase::Error)
    }
}

/// 可安全展示给 UI 的会话快照。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QrSnapshot {
    pub phase: QrPhase,
    pub expires_in: u32,
    pub retry_after_ms: u32,
    pub pending: bool,
    pub message: String,
    pub identity_verified: bool,
    pub display_name: String,
}

/// 一次状态轮询的结果：JSON（需进一步校验）或已知的临时连接失败。
pub enum PollOutcome {
    Value(Value),
    Transient,
}

/// 网络传输抽象：真实实现见 [`crate::HttpTransport`]。
pub trait QrTransport: Send {
    fn start(&mut self, params: &[(String, String)]) -> Result<Value, QrError>;
    fn poll(&mut self, params: &[(String, String)]) -> Result<PollOutcome, QrError>;
    fn exchange(&mut self, redirect_url: &str) -> Result<QrCredentials, QrError>;
    fn verify(&mut self, params: &[(String, String)], credentials: &QrCredentials) -> Result<QrAccount, QrError>;
    fn close(&mut self);
}

#[derive(Clone)]
struct Challenge {
    token: String,
    expires_at: f64,
}

#[derive(Clone)]
struct Confirmation {
    redirect_url: String,
}

/// 单个二维码挑战的完整状态机。
pub struct QrSession {
    transport: Box<dyn QrTransport>,
    clock: Box<dyn Clock>,
    phase: QrPhase,
    terminal: Option<QrPhase>,
    closed: bool,
    start_claimed: bool,
    challenge: Option<Challenge>,
    confirmation: Option<Confirmation>,
    credentials: Option<QrCredentials>,
    account: Option<QrAccount>,
    next_poll: f64,
    polls: u32,
    transient_failures: u32,
    notice: String,
    exchange_attempted: bool,
    verify_attempted: bool,
    handoff_deadline: Option<f64>,
}

impl QrSession {
    pub fn new(transport: Box<dyn QrTransport>) -> Self {
        Self::with_clock(transport, Box::new(SystemClock))
    }

    pub fn with_clock(transport: Box<dyn QrTransport>, clock: Box<dyn Clock>) -> Self {
        Self {
            transport,
            clock,
            phase: QrPhase::Idle,
            terminal: None,
            closed: false,
            start_claimed: false,
            challenge: None,
            confirmation: None,
            credentials: None,
            account: None,
            next_poll: 0.0,
            polls: 0,
            transient_failures: 0,
            notice: String::new(),
            exchange_attempted: false,
            verify_attempted: false,
            handoff_deadline: None,
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn phase(&self) -> QrPhase {
        if self.closed {
            self.terminal.unwrap_or(self.phase)
        } else {
            self.phase
        }
    }

    pub fn account(&self) -> Option<&QrAccount> {
        self.account.as_ref()
    }

    /// 发起一次二维码创建（重复调用会报错，不会重复请求）。
    pub fn start(&mut self) -> Result<QrChallenge, QrError> {
        if self.closed || self.start_claimed {
            return Err(fail("请使用当前二维码，或取消后重新获取。"));
        }
        self.start_claimed = true;
        self.phase = QrPhase::Creating;
        let now = self.clock.unix();
        let params = start_parameters(now);
        let value = match self.transport.start(&params) {
            Ok(v) => v,
            Err(e) => {
                if !self.closed {
                    self.finish(QrPhase::Error, &e.0);
                }
                return Err(e);
            }
        };
        if self.closed {
            self.transport.close();
            return Err(fail("二维码会话已取消。"));
        }
        match parse_start_value(&value, now) {
            Ok((token, text, duration)) => {
                let expires_at = now + duration as f64;
                self.challenge = Some(Challenge { token, expires_at });
                self.phase = QrPhase::WaitingScan;
                Ok(QrChallenge { text, expires_at })
            }
            Err(e) => {
                if !self.closed {
                    self.finish(QrPhase::Error, &e.0);
                }
                Err(e)
            }
        }
    }

    /// 推进状态机：到期检查 → 轮询（每 2s）→ 兑换凭据 → 核验身份。
    /// 网络 I/O 只在内部节奏到期时发生；可在后台线程每 ~100ms 调用一次。
    pub fn advance(&mut self) -> QrSnapshot {
        self.state();
        if !self.closed
            && self.confirmation.is_none()
            && self.challenge.is_some()
            && self.clock.mono() >= self.next_poll
        {
            self.do_poll();
        }
        if !self.closed && self.confirmation.is_some() && !self.exchange_attempted {
            self.do_exchange();
        }
        if !self.closed && self.credentials.is_some() && !self.verify_attempted {
            self.do_verify();
        }
        self.snapshot()
    }

    pub fn snapshot(&mut self) -> QrSnapshot {
        let phase = self.state();
        let expires_in = if self.closed {
            0
        } else {
            self.challenge
                .as_ref()
                .map(|c| (c.expires_at - self.clock.unix()).max(0.0) as u32)
                .unwrap_or(0)
        };
        let retry_after_ms = ((self.next_poll - self.clock.mono()) * 1000.0).max(0.0) as u32;
        QrSnapshot {
            phase,
            expires_in,
            retry_after_ms,
            pending: matches!(phase, QrPhase::Confirming | QrPhase::Exchanging | QrPhase::Verifying),
            message: self.notice.clone(),
            identity_verified: self.account.is_some(),
            display_name: self.account.as_ref().map(|a| a.name.clone()).unwrap_or_default(),
        }
    }

    pub fn cancel(&mut self) {
        if !self.closed {
            self.finish(QrPhase::Cancelled, "");
        }
    }

    /// 到期/终止检查；返回当前对外阶段。
    pub fn state(&mut self) -> QrPhase {
        if !self.closed {
            if let Some(deadline) = self.handoff_deadline {
                if self.clock.mono() >= deadline {
                    self.finish(QrPhase::Expired, "扫码会话已过期，原登录已保留。");
                }
                return self.phase;
            }
        }
        let base = self.base_state();
        if self.closed {
            if let Some(t) = self.terminal {
                self.phase = t;
                self.confirmation = None;
                self.credentials = None;
                self.account = None;
                return t;
            }
            return base;
        }
        self.phase
    }

    fn base_state(&mut self) -> QrPhase {
        if self.closed {
            return self.terminal.unwrap_or(self.phase);
        }
        match &self.challenge {
            None => QrPhase::Idle,
            Some(c) => {
                if self.clock.unix() >= c.expires_at {
                    self.challenge = None;
                    self.transport.close();
                    self.closed = true;
                    self.terminal = Some(QrPhase::Expired);
                    self.phase = QrPhase::Expired;
                    self.confirmation = None;
                    self.credentials = None;
                    self.account = None;
                    QrPhase::Expired
                } else {
                    QrPhase::WaitingScan
                }
            }
        }
    }

    fn finish(&mut self, phase: QrPhase, notice: &str) {
        self.phase = phase;
        self.terminal = Some(phase);
        self.notice = notice.to_string();
        self.closed = true;
        self.challenge = None;
        self.confirmation = None;
        self.credentials = None;
        self.account = None;
        self.transport.close();
    }

    fn do_poll(&mut self) {
        let Some(challenge) = self.challenge.clone() else { return };
        if self.polls >= POLL_LIMIT {
            self.finish(QrPhase::Expired, "二维码已失效，请重新获取。");
            return;
        }
        self.polls += 1;
        self.next_poll = self.clock.mono() + POLL_INTERVAL_SECS;
        let mut params = start_parameters(self.clock.unix());
        params.push(("token".to_string(), challenge.token.clone()));
        let outcome = self.transport.poll(&params);
        // 网络调用期间可能已到期：到期优先
        self.state();
        if self.closed {
            return;
        }
        match outcome {
            Ok(PollOutcome::Value(value)) => {
                if self.receive(value).is_err() {
                    if !self.closed {
                        self.finish(QrPhase::Error, "二维码状态查询失败，请重新获取。");
                    }
                } else if !self.closed {
                    self.transient_failures = 0;
                    self.notice.clear();
                }
            }
            Ok(PollOutcome::Transient) => {
                self.transient_failures += 1;
                if self.transient_failures >= MAX_POLL_TRANSIENT {
                    self.finish(QrPhase::Error, "扫码查询连续失败，请稍后重新获取二维码。");
                } else {
                    self.next_poll = self.clock.mono() + 5.0 * self.transient_failures as f64;
                    self.notice = "扫码查询连接暂时中断，正在保留当前二维码重试。".to_string();
                }
            }
            Err(_) => {
                self.finish(QrPhase::Error, "二维码状态查询失败，请重新获取。");
            }
        }
    }

    fn receive(&mut self, value: Value) -> Result<(), ()> {
        if self.closed {
            return Ok(());
        }
        let data = value.get("data").cloned().ok_or(())?;
        if value.get("message").and_then(Value::as_str) != Some("success") || !data.is_object() {
            return Err(());
        }
        if let Some(code) = data.get("error_code") {
            if !is_zero_int(code) {
                return Err(());
            }
        }
        let status = data.get("status").and_then(Value::as_str).ok_or(())?;
        match status {
            "new" => {
                if self.phase != QrPhase::WaitingConfirm {
                    self.phase = QrPhase::WaitingScan;
                }
            }
            "scanned" => self.phase = QrPhase::WaitingConfirm,
            "expired" => self.finish(QrPhase::Expired, "二维码已失效，请重新获取。"),
            "confirmed" => {
                let raw = data.get("redirect_url").and_then(Value::as_str).ok_or(())?;
                let address = callback_address(raw).map_err(|_| ())?;
                self.confirmation = Some(Confirmation { redirect_url: address });
                self.phase = QrPhase::Confirming;
            }
            _ => return Err(()),
        }
        Ok(())
    }

    fn do_exchange(&mut self) {
        let Some(conf) = self.confirmation.clone() else { return };
        if self.exchange_attempted {
            return;
        }
        self.exchange_attempted = true;
        self.phase = QrPhase::Exchanging;
        match self.transport.exchange(&conf.redirect_url) {
            Ok(creds) => {
                self.state();
                if self.closed {
                    return;
                }
                if !valid_credentials(&creds) {
                    self.finish(QrPhase::Error, "手机确认续接未完成，原账号已保留。");
                    return;
                }
                self.credentials = Some(creds);
                self.handoff_deadline = Some(self.clock.mono() + HANDOFF_SECS);
                self.phase = QrPhase::Verifying;
            }
            Err(_) => {
                if !self.closed {
                    self.finish(QrPhase::Error, "手机确认续接未完成，原账号已保留。");
                }
            }
        }
    }

    fn do_verify(&mut self) {
        if self.verify_attempted || self.confirmation.is_none() {
            return;
        }
        let Some(creds) = self.credentials.clone() else { return };
        self.verify_attempted = true;
        self.phase = QrPhase::Verifying;
        let params = start_parameters(self.clock.unix());
        match self.transport.verify(&params, &creds) {
            Ok(mut acct) => {
                self.state();
                if self.closed {
                    return;
                }
                if !valid_credentials(&acct.credentials) || acct.credentials != creds {
                    self.finish(QrPhase::Error, "扫码账号身份尚未确认，原登录已保留。");
                    return;
                }
                if !verify_uid(&acct.uid) {
                    self.finish(QrPhase::Error, "扫码账号身份无效，原登录已保留。");
                    return;
                }
                acct.credentials = creds.clone();
                self.account = Some(acct);
                self.credentials = Some(creds);
                self.phase = QrPhase::Verified;
                self.notice.clear();
            }
            Err(_) => {
                if !self.closed {
                    self.finish(QrPhase::Error, "扫码身份核对未完成，原登录已保留。");
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 协议辅助函数
// ---------------------------------------------------------------------------

fn is_zero_int(v: &Value) -> bool {
    v.as_i64() == Some(0) || v.as_u64() == Some(0)
}

/// 网页端开始/轮询/核验共用的固定参数集合（与旧协议一致）。
pub fn start_parameters(now: f64) -> Vec<(String, String)> {
    let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
    vec![
        pair("aid", "513755"),
        pair("language", "zh"),
        pair("account_sdk_source", "web"),
        pair("is_from_ttaccountsdk", "1"),
        pair("passport_jssdk_version", "2.4.13"),
        pair("passport_jssdk_type", "normal"),
        pair("p_js_v", "2.4.13"),
        pair("p_js_t", "pro"),
        pair("p_zt", "3.3.5"),
        pair("p_ver", "1.0.29"),
        pair("p_bd", "1.0.1.20"),
        pair("request_host", ORIGIN),
        pair("next", ORIGIN),
        pair("ts", &((now * 1000.0) as i64).to_string()),
    ]
}

/// 校验手机确认回跳地址：仅允许固定来源的 https 443，且不含用户信息/片段/控制字符。
pub fn callback_address(address: &str) -> Result<String, QrError> {
    let bad = fail("手机确认地址不可用，请重新获取二维码。");
    if address.is_empty() || address.len() > 8192 || address.chars().any(|c| (c as u32) < 33) {
        return Err(bad);
    }
    let url = reqwest::Url::parse(address).map_err(|_| bad.clone())?;
    let ok = url.scheme() == "https"
        && url.host_str() == Some("hongguoduanju.com")
        && matches!(url.port(), None | Some(443))
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none();
    if !ok {
        return Err(bad);
    }
    Ok(address.to_string())
}

/// 解析二维码创建响应：只接受固定结构，返回（token、二维码载荷、有效秒数）。
pub fn parse_start_value(value: &Value, now: f64) -> Result<(String, String, i64), QrError> {
    let bad = fail("二维码响应不可用，请稍后重试。");
    let data = value.get("data").filter(|d| d.is_object()).ok_or_else(|| bad.clone())?;
    if value.get("message").and_then(Value::as_str) != Some("success") {
        return Err(bad);
    }
    if let Some(code) = data.get("error_code") {
        if !is_zero_int(code) {
            return Err(bad);
        }
    }
    let invalid = fail("服务暂未提供可用二维码，请稍后重试。");
    let text_ok = |s: &str| !s.is_empty() && s.len() <= MAX_SECRET && !s.chars().any(|c| (c as u32) < 32);
    let token = data.get("token").and_then(Value::as_str).unwrap_or("");
    let code = data.get("qrcode_index_url").and_then(Value::as_str).unwrap_or("");
    if !text_ok(token) || !text_ok(code) {
        return Err(invalid);
    }
    let url = reqwest::Url::parse(code).map_err(|_| fail("二维码地址不可用，请重新获取。"))?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(fail("二维码地址不可用，请重新获取。"));
    }
    let mut duration: i64 = match data.get("expire_time") {
        None => 180,
        Some(v) => {
            if let Some(n) = v.as_i64() {
                n
            } else if let Some(n) = v.as_u64() {
                if n > i64::MAX as u64 {
                    return Err(fail("二维码有效期不可用，请重新获取。"));
                }
                n as i64
            } else {
                return Err(fail("二维码有效期不可用，请重新获取。"));
            }
        }
    };
    if duration > 1_000_000_000 {
        duration -= now as i64;
    }
    if !(1..=600).contains(&duration) {
        return Err(fail("二维码有效期不可用，请重新获取。"));
    }
    Ok((token.to_string(), code.to_string(), duration))
}

/// 原始响应体解析：必须是非空且不超过上限的 JSON 对象。
pub fn parse_response(raw: &[u8]) -> Result<Value, QrError> {
    let bad = fail("二维码响应不可用，请稍后重试。");
    if raw.is_empty() || raw.len() > MAX_BODY {
        return Err(bad);
    }
    let value: Value = serde_json::from_slice(raw).map_err(|_| bad.clone())?;
    if !value.is_object() {
        return Err(bad);
    }
    Ok(value)
}

/// 仅由 Passport 响应确认账号身份：`message=="success"`、错误码为 0、uid 一致且合法。
pub fn parse_account_identity(value: &Value) -> Result<(String, String), QrError> {
    let bad = fail("扫码账号身份尚未确认，原登录已保留。");
    if value.get("message").and_then(Value::as_str) != Some("success") {
        return Err(bad);
    }
    let data = value.get("data").filter(|d| d.is_object()).ok_or_else(|| fail("扫码账号资料不完整，原登录已保留。"))?;
    for obj in [value, data] {
        for key in ["error_code", "code"] {
            if let Some(v) = obj.get(key) {
                if !is_zero_int(v) {
                    return Err(fail("扫码账号身份尚未确认，原登录已保留。"));
                }
            }
        }
    }
    let mut ids: Vec<String> = Vec::new();
    for key in ["user_id_str", "user_id"] {
        if let Some(v) = data.get(key) {
            let raw = match v {
                Value::String(s) => s.clone(),
                Value::Number(n) if n.is_i64() || n.is_u64() => n.to_string(),
                _ => return Err(fail("扫码账号身份无效，原登录已保留。")),
            };
            if !verify_uid(&raw) {
                return Err(fail("扫码账号身份无效，原登录已保留。"));
            }
            ids.push(raw);
        }
    }
    if ids.is_empty() || ids.iter().collect::<HashSet<_>>().len() != 1 {
        return Err(fail("扫码账号身份不一致，原登录已保留。"));
    }
    let screen = data.get("screen_name");
    let chosen = match screen {
        Some(Value::String(s)) if !s.is_empty() => Some(s.as_str()),
        Some(Value::Null) | Some(Value::Bool(false)) | None => data.get("name").and_then(Value::as_str),
        Some(Value::String(_)) => data.get("name").and_then(Value::as_str),
        Some(_) => None,
    };
    let name = match chosen {
        Some(s) if !s.is_empty() && s.chars().count() <= 100 && !s.chars().any(|c| (c as u32) < 32) => s.to_string(),
        _ => "红果账号".to_string(),
    };
    Ok((ids[0].clone(), name))
}

/// 核验路径的 uid 规则：5–30 位数字且首位非 0。
pub(crate) fn verify_uid(s: &str) -> bool {
    let b = s.as_bytes();
    (5..=30).contains(&b.len()) && b[0].is_ascii_digit() && b[0] != b'0' && b.iter().all(|c| c.is_ascii_digit())
}

/// 凭据字符串规则：可打印 ASCII（33..=126）且不含 `;`；空串视作合法（由调用方判空）。
pub(crate) fn valid_secret(s: &str) -> bool {
    s.bytes().all(|b| (33..=126).contains(&b) && b != b';')
}

/// cookie 名称规则：`[A-Za-z0-9_-]{1,128}`。
pub(crate) fn valid_cookie_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// 校验兑换得到的会话凭据：仅登录 cookie 名、值合法且至少包含一个会话 cookie。
pub fn valid_credentials(creds: &QrCredentials) -> bool {
    if creds.token.len() > MAX_SECRET || !valid_secret(&creds.token) {
        return false;
    }
    let mut seen: HashSet<&str> = HashSet::new();
    let mut has_session = false;
    for (name, value) in &creds.cookies {
        if !LOGIN_COOKIE_NAMES.contains(&name.as_str()) || !seen.insert(name.as_str()) {
            return false;
        }
        if value.len() > MAX_SECRET || !valid_secret(value) {
            return false;
        }
        if matches!(name.as_str(), "sessionid" | "sessionid_ss" | "sid_tt") && !value.is_empty() {
            has_session = true;
        }
    }
    has_session
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    struct TestClock(Arc<Mutex<(f64, f64)>>);
    impl Clock for TestClock {
        fn unix(&self) -> f64 {
            self.0.lock().unwrap().0
        }
        fn mono(&self) -> f64 {
            self.0.lock().unwrap().1
        }
    }

    struct MockTransport {
        start: Result<Value, QrError>,
        polls: VecDeque<Result<PollOutcome, QrError>>,
        exchange: Result<QrCredentials, QrError>,
        verify: Result<(String, String), QrError>,
        closed: Arc<Mutex<u32>>,
        exchange_calls: Arc<Mutex<u32>>,
        verify_calls: Arc<Mutex<u32>>,
    }

    impl Default for MockTransport {
        fn default() -> Self {
            let creds = QrCredentials {
                cookies: vec![
                    ("sessionid".into(), "abc123".into()),
                    ("sid_tt".into(), "def456".into()),
                ],
                token: "tok-1".into(),
            };
            Self {
                start: Ok(json!({
                    "message": "success",
                    "data": {
                        "error_code": 0,
                        "token": "challenge-token",
                        "qrcode_index_url": "https://hongguoduanju.com/qr?x=1",
                        "expire_time": 120
                    }
                })),
                polls: VecDeque::new(),
                exchange: Ok(creds),
                verify: Ok(("123456789".into(), "小红果".into())),
                closed: Arc::new(Mutex::new(0)),
                exchange_calls: Arc::new(Mutex::new(0)),
                verify_calls: Arc::new(Mutex::new(0)),
            }
        }
    }

    impl QrTransport for MockTransport {
        fn start(&mut self, _params: &[(String, String)]) -> Result<Value, QrError> {
            self.start.clone()
        }
        fn poll(&mut self, _params: &[(String, String)]) -> Result<PollOutcome, QrError> {
            self.polls.pop_front().unwrap_or(Ok(PollOutcome::Transient))
        }
        fn exchange(&mut self, _redirect_url: &str) -> Result<QrCredentials, QrError> {
            *self.exchange_calls.lock().unwrap() += 1;
            self.exchange.clone()
        }
        fn verify(&mut self, _params: &[(String, String)], credentials: &QrCredentials) -> Result<QrAccount, QrError> {
            *self.verify_calls.lock().unwrap() += 1;
            let (uid, name) = self.verify.clone()?;
            Ok(QrAccount { uid, name, credentials: credentials.clone() })
        }
        fn close(&mut self) {
            *self.closed.lock().unwrap() += 1;
        }
    }

    fn poll_value(status: &str) -> Result<PollOutcome, QrError> {
        let mut data = json!({ "error_code": 0, "status": status });
        if status == "confirmed" {
            data["redirect_url"] = json!("https://hongguoduanju.com/passport/web/qr_confirm?code=ok");
        }
        Ok(PollOutcome::Value(json!({ "message": "success", "data": data })))
    }

    #[test]
    fn callback_address_is_locked_to_origin() {
        assert!(callback_address("https://hongguoduanju.com/a/b?x=1").is_ok());
        for bad in [
            "http://hongguoduanju.com/a",
            "https://evil.example/a",
            "https://user@hongguoduanju.com/a",
            "https://hongguoduanju.com:8443/a",
            "https://hongguoduanju.com/a#frag",
            "https://hongguoduanju.com/a b",
            "",
        ] {
            assert!(callback_address(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn identity_parsing_requires_passport_success_and_consistent_ids() {
        let ok = json!({"message":"success","data":{"user_id":123456789,"user_id_str":"123456789","screen_name":"小红果"}});
        assert_eq!(parse_account_identity(&ok).unwrap(), ("123456789".into(), "小红果".into()));
        let fallback = json!({"message":"success","data":{"user_id_str":"123456789","screen_name":"<bad>"}});
        // 控制字符/非字符串昵称回退默认名
        let control = json!({"message":"success","data":{"user_id_str":"123456789","screen_name":"a\u{1}b"}});
        assert_eq!(parse_account_identity(&control).unwrap().1, "红果账号");
        assert_eq!(parse_account_identity(&fallback).unwrap().1, "<bad>");
        let mismatch = json!({"message":"success","data":{"user_id":123456789,"user_id_str":"123456788"}});
        assert!(parse_account_identity(&mismatch).is_err());
        let zero = json!({"message":"success","error_code":1,"data":{"user_id_str":"123456789"}});
        assert!(parse_account_identity(&zero).is_err());
        let bad_uid = json!({"message":"success","data":{"user_id_str":"012345"}});
        assert!(parse_account_identity(&bad_uid).is_err());
        assert!(parse_account_identity(&json!({"data":{}})).is_err());
    }

    #[test]
    fn full_qr_flow_walks_to_verified_account() {
        let mut t = MockTransport::default();
        t.polls.push_back(Ok(PollOutcome::Value(json!({
            "message":"success","data":{"error_code":0,"status":"new"}
        }))));
        t.polls.push_back(poll_value("scanned"));
        t.polls.push_back(poll_value("confirmed"));
        let clock = Arc::new(Mutex::new((1_700_000_000.0f64, 0.0f64)));
        let transport = t;
        let mut s = QrSession::with_clock(Box::new(transport), Box::new(TestClock(clock.clone())));
        let ch = s.start().unwrap();
        assert!(ch.text.starts_with("https://hongguoduanju.com/"));
        assert_eq!(s.snapshot().phase, QrPhase::WaitingScan);

        let snap = s.advance();
        assert_eq!(snap.phase, QrPhase::WaitingScan);

        // 2s 内重复 advance 不轮询
        clock.lock().unwrap().1 += 1.0;
        assert_eq!(s.advance().phase, QrPhase::WaitingScan);
        clock.lock().unwrap().1 += 1.5;
        let snap = s.advance();
        assert_eq!(snap.phase, QrPhase::WaitingConfirm);

        clock.lock().unwrap().1 += 2.0;
        let snap = s.advance();
        assert_eq!(snap.phase, QrPhase::Verified);
        assert!(snap.identity_verified);
        assert_eq!(snap.display_name, "小红果");
        let acct = s.account().unwrap();
        assert_eq!(acct.uid, "123456789");
        assert_eq!(acct.credentials.token, "tok-1");
        assert_eq!(acct.credentials.cookies.len(), 2);
    }

    #[test]
    fn transient_poll_failures_backoff_then_error_after_three() {
        let mut t = MockTransport::default();
        t.polls.push_back(Ok(PollOutcome::Transient));
        t.polls.push_back(Ok(PollOutcome::Transient));
        t.polls.push_back(Ok(PollOutcome::Transient));
        let clock = Arc::new(Mutex::new((1_700_000_000.0f64, 0.0f64)));
        let mut s = QrSession::with_clock(Box::new(t), Box::new(TestClock(clock.clone())));
        s.start().unwrap();
        let snap = s.advance();
        assert_eq!(snap.phase, QrPhase::WaitingScan);
        assert_eq!(snap.message, "扫码查询连接暂时中断，正在保留当前二维码重试。");
        assert!(snap.retry_after_ms >= 4900);

        clock.lock().unwrap().1 += 5.1;
        let snap = s.advance();
        assert!(snap.retry_after_ms >= 9900);

        clock.lock().unwrap().1 += 10.1;
        let snap = s.advance();
        assert_eq!(snap.phase, QrPhase::Error);
        assert_eq!(snap.message, "扫码查询连续失败，请稍后重新获取二维码。");
    }

    #[test]
    fn expired_status_and_handoff_deadline() {
        let mut t = MockTransport::default();
        t.polls.push_back(poll_value("expired"));
        let clock = Arc::new(Mutex::new((1_700_000_000.0f64, 0.0f64)));
        let mut s = QrSession::with_clock(Box::new(t), Box::new(TestClock(clock.clone())));
        s.start().unwrap();
        let snap = s.advance();
        assert_eq!(snap.phase, QrPhase::Expired);
        assert_eq!(snap.message, "二维码已失效，请重新获取。");
        assert_eq!(snap.expires_in, 0);

        // 本地到期：超过 120 秒未轮询
        let mut t = MockTransport::default();
        t.polls.push_back(Ok(PollOutcome::Value(json!({"message":"success","data":{"status":"new"}}))));
        let clock = Arc::new(Mutex::new((1_700_000_000.0f64, 0.0f64)));
        let mut s = QrSession::with_clock(Box::new(t), Box::new(TestClock(clock.clone())));
        s.start().unwrap();
        let snap = s.advance();
        assert_eq!(snap.phase, QrPhase::WaitingScan);
        clock.lock().unwrap().0 += 121.0;
        let snap = s.advance();
        assert_eq!(snap.phase, QrPhase::Expired);

        // 已扫码后兑换成功但身份核验失败 → Error 并保留原登录
        let mut t = MockTransport::default();
        t.polls.push_back(poll_value("confirmed"));
        t.verify = Err(fail("x"));
        let clock = Arc::new(Mutex::new((1_700_000_000.0f64, 0.0f64)));
        let mut s = QrSession::with_clock(Box::new(t), Box::new(TestClock(clock)));
        s.start().unwrap();
        let snap = s.advance();
        assert_eq!(snap.phase, QrPhase::Error);
        assert_eq!(snap.message, "扫码身份核对未完成，原登录已保留。");
        assert!(!snap.identity_verified);
    }

    #[test]
    fn start_validation_rejects_bad_payloads() {
        let now = 1_700_000_000.0;
        assert!(parse_start_value(&json!({"message":"success","data":{"token":"t","qrcode_index_url":"https://hongguoduanju.com/qr","expire_time":120}}), now).is_ok());
        assert!(parse_start_value(&json!({"message":"fail","data":{}}), now).is_err());
        assert!(parse_start_value(&json!({"message":"success","data":{"token":"t","qrcode_index_url":"http://hongguoduanju.com/qr"}}), now).is_err());
        assert!(parse_start_value(&json!({"message":"success","data":{"token":"t","qrcode_index_url":"https://hongguoduanju.com/qr","expire_time":0}}), now).is_err());
        assert!(parse_start_value(&json!({"message":"success","data":{"token":"t","qrcode_index_url":"https://hongguoduanju.com/qr","expire_time":now + 90.0}}), now).is_err());
        assert_eq!(parse_start_value(&json!({"message":"success","data":{"token":"t","qrcode_index_url":"https://hongguoduanju.com/qr","expire_time":(now as i64)+90}}), now).unwrap().2, 90);
    }

    #[test]
    fn credentials_validation() {
        let good = QrCredentials {
            cookies: vec![("sessionid".into(), "abc".into())],
            token: "t".into(),
        };
        assert!(valid_credentials(&good));
        let no_session = QrCredentials {
            cookies: vec![("uid_tt".into(), "abc".into())],
            token: "t".into(),
        };
        assert!(!valid_credentials(&no_session));
        let weird = QrCredentials {
            cookies: vec![("sessionid".into(), "a;b".into())],
            token: "t".into(),
        };
        assert!(!valid_credentials(&weird));
        let unknown = QrCredentials {
            cookies: vec![("sessionid".into(), "abc".into()), ("evil".into(), "x".into())],
            token: "t".into(),
        };
        assert!(!valid_credentials(&unknown));
    }
}
