//! 扫码登录的 HTTP 传输实现：固定来源、手动 cookie jar、禁止自动重定向。
//!
//! 与旧协议保持一致：
//! - 只访问 `https://hongguoduanju.com`；不跟随自动重定向（兑换流程自行逐跳校验同源）。
//! - 不读取系统代理（`no_proxy`），仅本次匿名会话的内存 cookie 参与请求。
//! - 错误只返回固定中文文案，不携带服务端响应或 URL 查询参数。

use crate::qr::{
    callback_address, fail, parse_account_identity, parse_response, valid_cookie_name, valid_secret, PollOutcome,
    QrAccount, QrCredentials, QrError, QrSession, QrTransport, IDENTITY_PATH, LOGIN_COOKIE_NAMES, MAX_BODY, ORIGIN,
    POLL_PATH, START_PATH, USER_AGENT,
};
use reqwest::blocking::{Client, Response};
use reqwest::header::{HeaderMap, ACCEPT, COOKIE, LOCATION, REFERER, SET_COOKIE, USER_AGENT as UA_HEADER};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::time::Duration;

const MAX_COOKIE_VALUE: usize = 8192;
const MAX_JAR_COOKIES: usize = 120;

enum FetchError {
    NoClient,
    Http(reqwest::Error),
    Status(u16),
    Fatal,
}

pub struct HttpTransport {
    client: Option<Client>,
    jar: HashMap<String, String>,
}

impl HttpTransport {
    pub fn new() -> Self {
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .no_proxy()
            .build()
            .ok();
        Self { client, jar: HashMap::new() }
    }

    fn send_get(&self, url: &str, accept: &str) -> Result<Response, FetchError> {
        let client = self.client.as_ref().ok_or(FetchError::NoClient)?;
        let mut req = client
            .get(url)
            .header(ACCEPT, accept)
            .header(REFERER, format!("{ORIGIN}/"))
            .header(UA_HEADER, USER_AGENT);
        if !self.jar.is_empty() {
            let mut pairs: Vec<(&String, &String)> = self.jar.iter().collect();
            pairs.sort_by(|a, b| a.0.cmp(b.0));
            let header = pairs
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; ");
            req = req.header(COOKIE, header);
        }
        req.send().map_err(FetchError::Http)
    }

    fn absorb_cookies(&mut self, headers: &HeaderMap) {
        for raw in headers.get_all(SET_COOKIE) {
            let Ok(text) = raw.to_str() else { continue };
            let first = text.split(';').next().unwrap_or("").trim();
            let Some((name, value)) = first.split_once('=') else { continue };
            let name = name.trim();
            let value = value.trim().trim_matches('"');
            if !valid_cookie_name(name) {
                continue;
            }
            let mut remove = false;
            for attr in text.split(';').skip(1) {
                let attr = attr.trim();
                if let Some((k, v)) = attr.split_once('=') {
                    if k.trim().eq_ignore_ascii_case("max-age") {
                        if let Ok(secs) = v.trim().parse::<i64>() {
                            if secs <= 0 {
                                remove = true;
                            }
                        }
                    }
                }
            }
            if remove || value.is_empty() {
                self.jar.remove(name);
                continue;
            }
            if value.len() > MAX_COOKIE_VALUE || value.bytes().any(|b| !(32..=126).contains(&b) || b == b';') {
                continue;
            }
            if !self.jar.contains_key(name) && self.jar.len() >= MAX_JAR_COOKIES {
                continue;
            }
            self.jar.insert(name.to_string(), value.to_string());
        }
    }

    fn get_json(&mut self, path: &str, params: &[(String, String)]) -> Result<Value, FetchError> {
        let mut url = reqwest::Url::parse(&format!("{ORIGIN}{path}")).map_err(|_| FetchError::Fatal)?;
        url.query_pairs_mut().extend_pairs(params.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        let mut resp = self.send_get(url.as_str(), "application/json")?;
        let status = resp.status().as_u16();
        self.absorb_cookies(resp.headers());
        if status != 200 {
            return Err(FetchError::Status(status));
        }
        let mut buf = Vec::new();
        resp.by_ref()
            .take((MAX_BODY + 1) as u64)
            .read_to_end(&mut buf)
            .map_err(|_| FetchError::Fatal)?;
        parse_response(&buf).map_err(|_| FetchError::Fatal)
    }

    fn credentials(&self, token: &str) -> Result<QrCredentials, QrError> {
        let unusable = fail("手机确认会话不可用，请重新获取二维码。");
        if token.len() > MAX_COOKIE_VALUE || !valid_secret(token) {
            return Err(unusable);
        }
        let mut cookies: Vec<(String, String)> = Vec::new();
        for (name, value) in &self.jar {
            if !LOGIN_COOKIE_NAMES.contains(&name.as_str()) || value.is_empty() {
                continue;
            }
            if value.len() > MAX_COOKIE_VALUE || !valid_secret(value) {
                return Err(unusable);
            }
            cookies.push((name.clone(), value.clone()));
        }
        cookies.sort_by(|a, b| a.0.cmp(&b.0));
        let has_session = cookies.iter().any(|(name, value)| {
            matches!(name.as_str(), "sessionid" | "sessionid_ss" | "sid_tt") && !value.is_empty()
        });
        if !has_session {
            return Err(fail("手机确认尚未返回完整会话，请重新获取二维码。"));
        }
        Ok(QrCredentials { cookies, token: token.to_string() })
    }

    fn exchange_inner(&mut self, address: &str) -> Result<QrCredentials, QrError> {
        let incomplete = fail("手机确认续接未完成，请重新获取二维码。");
        let mut address = callback_address(address)?;
        let mut seen: HashSet<String> = HashSet::new();
        let mut token = String::new();
        for _ in 0..4 {
            if !seen.insert(address.clone()) {
                return Err(incomplete);
            }
            let resp = self
                .send_get(&address, "*/*")
                .map_err(|_| fail("手机确认续接失败，原账号已保留。"))?;
            let status = resp.status().as_u16();
            if let Some(issued) = resp.headers().get("x-tt-token").and_then(|v| v.to_str().ok()) {
                token = issued.to_string();
            }
            self.absorb_cookies(resp.headers());
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok()) else {
                    return Err(incomplete);
                };
                let base = reqwest::Url::parse(&address).map_err(|_| incomplete.clone())?;
                let joined = base.join(loc).map_err(|_| incomplete.clone())?;
                address = callback_address(joined.as_str())?;
                continue;
            }
            if status != 200 && status != 204 {
                return Err(incomplete);
            }
            return self.credentials(&token);
        }
        Err(incomplete)
    }
}

impl Default for HttpTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl QrTransport for HttpTransport {
    fn start(&mut self, params: &[(String, String)]) -> Result<Value, QrError> {
        match self.get_json(START_PATH, params) {
            Ok(v) => Ok(v),
            Err(_) => Err(fail("二维码暂时无法获取，请稍后重试。")),
        }
    }

    fn poll(&mut self, params: &[(String, String)]) -> Result<PollOutcome, QrError> {
        match self.get_json(POLL_PATH, params) {
            Ok(v) => Ok(PollOutcome::Value(v)),
            Err(FetchError::Status(code)) if matches!(code, 408 | 500 | 502 | 503 | 504) => Ok(PollOutcome::Transient),
            Err(FetchError::Http(e)) if e.is_timeout() || e.is_connect() => Ok(PollOutcome::Transient),
            Err(_) => Err(fail("二维码状态查询失败，请重新获取。")),
        }
    }

    fn exchange(&mut self, redirect_url: &str) -> Result<QrCredentials, QrError> {
        self.exchange_inner(redirect_url)
    }

    fn verify(&mut self, params: &[(String, String)], credentials: &QrCredentials) -> Result<QrAccount, QrError> {
        let current = self
            .credentials(&credentials.token)
            .map_err(|_| fail("扫码会话已变化，原登录已保留。"))?;
        if &current != credentials {
            return Err(fail("扫码会话已变化，原登录已保留。"));
        }
        let value = self.get_json(IDENTITY_PATH, params).map_err(|_| {
            fail("扫码账号身份尚未确认，原登录已保留。")
        })?;
        let (uid, name) = parse_account_identity(&value)?;
        Ok(QrAccount { uid, name, credentials: credentials.clone() })
    }

    fn close(&mut self) {
        self.jar.clear();
    }
}

/// 创建使用真实 HTTP 传输的扫码会话（不发起网络请求，直到调用 `start`）。
pub fn new_session() -> QrSession {
    QrSession::new(Box::new(HttpTransport::new()))
}
