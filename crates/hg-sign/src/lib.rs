//! THL 六头签名（进程内 rquickjs 运行 GPL-3.0 `thl-sign.js`）与 v5 请求签名。
//!
//! 上游接口（榜单/搜索/选集/播放模型）统一使用匿名设备身份 + `x-khronos /
//! x-helios / x-medusa` 等签名头。`thl-sign.js` 只能在单线程 JavaScript 运行时中
//! 使用，因此 `Signer` 在独立线程持有 QuickJS 运行时，通过消息通道同步应答。

use base64::Engine as _;
use md5::{Digest as _, Md5};
use rquickjs::{Context, Function, Runtime};
use serde::Deserialize;
use std::fmt;
use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::Mutex;

/// crate 名称，供启动自检展示。
pub const CRATE_NAME: &str = "hg-sign";

/// GPL-3.0-only 签名实现，见 `resources/THIRD_PARTY_NOTICES.md`。
const THL_SIGN_JS: &str = include_str!("../resources/thl-sign.js");

/// 允许的毫秒级时间戳范围（2000-01-01 ..= 2100-01-01），与参考实现一致。
const MIN_NOW_MS: u64 = 946_684_800_000;
const MAX_NOW_MS: u64 = 4_102_444_800_000;

const GLUE_JS: &str = r#"
globalThis.__hgSign = function (url, bodyB64, epoch, deviceId, iid) {
    var body = bodyB64 === null ? null : {
        toString: function () { return bodyB64; }
    };
    var out = module.exports.sign(url, body, epoch, { device_id: deviceId, iid: iid || '' });
    return JSON.stringify(out);
};
"#;

#[derive(Debug)]
pub enum SignError {
    Init(String),
    Js(String),
    WorkerGone,
    InvalidInput(&'static str),
    NoSignature,
}

impl fmt::Display for SignError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SignError::Init(m) => write!(f, "签名引擎初始化失败: {m}"),
            SignError::Js(m) => write!(f, "签名执行失败: {m}"),
            SignError::WorkerGone => write!(f, "签名线程不可用"),
            SignError::InvalidInput(m) => write!(f, "签名参数无效: {m}"),
            SignError::NoSignature => write!(f, "未找到满足分支条件的签名时间片"),
        }
    }
}

impl std::error::Error for SignError {}

/// `thl-sign.js` 的六个签名头。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct SignHeaders {
    #[serde(rename = "x-gorgon")]
    pub x_gorgon: String,
    #[serde(rename = "x-khronos")]
    pub x_khronos: String,
    #[serde(rename = "x-ladon")]
    pub x_ladon: String,
    #[serde(rename = "x-argus")]
    pub x_argus: String,
    #[serde(rename = "x-helios")]
    pub x_helios: String,
    #[serde(rename = "x-medusa")]
    pub x_medusa: String,
}

/// 已签名的请求：完整 URL 与需要附加的请求头（保持顺序）。
#[derive(Debug, Clone)]
pub struct SignedRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
}

impl SignedRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

struct SignJob {
    url: String,
    body_b64: Option<String>,
    epoch: u64,
    device_id: String,
    iid: String,
    reply: SyncSender<Result<SignHeaders, SignError>>,
}

enum Msg {
    Sign(SignJob),
}

/// 进程内签名器句柄（可跨线程共享，内部串行调用单线程 QuickJS）。
pub struct Signer {
    tx: Mutex<Sender<Msg>>,
}

impl Signer {
    /// 启动签名线程并加载 `thl-sign.js`（约几十毫秒）。
    pub fn new() -> Result<Self, SignError> {
        let (tx, rx) = mpsc::channel::<Msg>();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), SignError>>(1);
        std::thread::Builder::new()
            .name("hg-sign".into())
            .spawn(move || signer_thread(rx, ready_tx))
            .map_err(|e| SignError::Init(format!("无法创建签名线程: {e}")))?;
        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self { tx: Mutex::new(tx) }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(SignError::Init("签名线程提前退出".into())),
        }
    }

    /// 计算六个签名头。
    pub fn sign(
        &self,
        url: &str,
        body: Option<&[u8]>,
        epoch: u64,
        device_id: &str,
        iid: &str,
    ) -> Result<SignHeaders, SignError> {
        let body_b64 = body.map(|b| base64::engine::general_purpose::STANDARD.encode(b));
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let tx = self.tx.lock().map_err(|_| SignError::WorkerGone)?;
        tx.send(Msg::Sign(SignJob {
            url: url.to_string(),
            body_b64,
            epoch,
            device_id: device_id.to_string(),
            iid: iid.to_string(),
            reply: reply_tx,
        }))
        .map_err(|_| SignError::WorkerGone)?;
        drop(tx);
        reply_rx.recv().map_err(|_| SignError::WorkerGone)?
    }
}

fn signer_thread(rx: mpsc::Receiver<Msg>, ready: SyncSender<Result<(), SignError>>) {
    let rt = match Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            let _ = ready.send(Err(SignError::Init(format!("QuickJS Runtime: {e}"))));
            return;
        }
    };
    let ctx = match Context::full(&rt) {
        Ok(ctx) => ctx,
        Err(e) => {
            let _ = ready.send(Err(SignError::Init(format!("QuickJS Context: {e}"))));
            return;
        }
    };
    let init: Result<(), SignError> = ctx.with(|ctx| {
        let entropy = random_entropy_hex();
        ctx.globals()
            .set("__hongguoEntropy", entropy)
            .map_err(|e| SignError::Init(format!("设置随机熵失败: {e}")))?;
        ctx.eval::<(), _>("var module = { exports: {} }; var exports = module.exports;")
            .map_err(|e| SignError::Init(format!("准备模块对象失败: {e}")))?;
        ctx.eval::<(), _>(THL_SIGN_JS)
            .map_err(|e| SignError::Init(format!("加载 thl-sign.js 失败: {e}")))?;
        ctx.eval::<(), _>(GLUE_JS)
            .map_err(|e| SignError::Init(format!("加载 JS 胶水失败: {e}")))?;
        Ok(())
    });
    if let Err(e) = init {
        let _ = ready.send(Err(e));
        return;
    }
    if ready.send(Ok(())).is_err() {
        return;
    }

    for msg in rx {
        let Msg::Sign(job) = msg;
        let result = ctx.with(|ctx| {
            let func: Function = ctx
                .globals()
                .get("__hgSign")
                .map_err(|e| SignError::Js(format!("获取签名函数失败: {e}")))?;
            let out: String = func
                .call((
                    job.url.as_str(),
                    job.body_b64.clone(),
                    job.epoch,
                    job.device_id.as_str(),
                    job.iid.as_str(),
                ))
                .map_err(|e| SignError::Js(format!("执行签名失败: {e}")))?;
            serde_json::from_str::<SignHeaders>(&out)
                .map_err(|e| SignError::Js(format!("解析签名结果失败: {e}")))
        });
        let _ = job.reply.send(result);
    }
}

fn random_entropy_hex() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

// ---------------------------------------------------------------------------
// 纯 Rust 密码学与查询编码（移植自 playback_thl_helper.js）
// ---------------------------------------------------------------------------

/// MD5 摘要。
pub fn md5(data: &[u8]) -> [u8; 16] {
    let out = Md5::digest(data);
    let mut buf = [0u8; 16];
    buf.copy_from_slice(&out);
    buf
}

fn sm3_hash(data: &[u8]) -> [u8; 32] {
    let out = sm3::Sm3::digest(data);
    let mut buf = [0u8; 32];
    buf.copy_from_slice(&out);
    buf
}

/// 与 JS 参考实现一致的 32 位混合状态更新。
fn get_iv(mut value: i32, data: &[u8]) -> i32 {
    for (i, &byte) in data.iter().enumerate() {
        let d = byte as i32;
        if i & 1 == 0 {
            value = (((value as u32) >> 4) as i32) ^ value ^ (value << 6) ^ d;
        } else {
            value = !((((value as u32) >> 7) as i32) ^ value ^ (d | (value << 12)));
        }
    }
    value
}

/// v5 签名分支选择：返回 0 表示当前 query 可用于签名。
pub fn branch_v5(query: &str, body: Option<&[u8]>, seconds: u32) -> u8 {
    let body_md5 = match body {
        Some(b) if !b.is_empty() => md5(b),
        _ => [0u8; 16],
    };
    let q = sm3_hash(query.as_bytes());
    let iv = get_iv(0x2023_0928, &q);
    let iv = get_iv(iv, &body_md5);
    let iv = get_iv(iv, &(seconds as i32).to_le_bytes());
    if (iv & 15) == 12 { 0 } else { 1 }
}

/// 等价于 `encodeURIComponent(v)` 并把 `!'()` 也转义为 `%XX`。
pub fn enc(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(value.len());
    for &b in value.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'*') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 15) as usize] as char);
        }
    }
    out
}

/// 按给定顺序拼接查询串（值做 [`enc`] 编码）。
pub fn encode_query(values: &[(String, String)]) -> String {
    let mut out = String::new();
    for (i, (k, v)) in values.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        out.push_str(&enc(k));
        out.push('=');
        out.push_str(&enc(v));
    }
    out
}

/// 找到满足分支条件的时间片并构造完整 URL（不含随机签名头）。
pub fn prepare_query(
    base: &str,
    values: &[(String, String)],
    body: Option<&[u8]>,
    now_ms: u64,
) -> Result<(String, u64), SignError> {
    if !base.starts_with("https://") {
        return Err(SignError::InvalidInput("base 必须以 https:// 开头"));
    }
    if !(MIN_NOW_MS..=MAX_NOW_MS).contains(&now_ms) {
        return Err(SignError::InvalidInput("时间戳超出允许范围"));
    }
    let seconds = now_ms / 1000;
    for offset in 0..=1023u64 {
        let ticket = now_ms + offset;
        let mut query_values = Vec::with_capacity(values.len() + 1);
        query_values.extend_from_slice(values);
        query_values.push(("_rticket".to_string(), ticket.to_string()));
        let query = encode_query(&query_values);
        if branch_v5(&query, body, seconds as u32) != 0 {
            continue;
        }
        return Ok((format!("{base}?{query}"), seconds));
    }
    Err(SignError::NoSignature)
}

/// 构造并签名一个 v5 请求（移植自 `playback_thl_helper.js` 的 `signPlayback`）。
///
/// 返回的 `headers` 依次为 `x-khronos / x-helios / x-medusa`；有请求体时追加
/// `Content-Type` 与 `x-ss-stub`（请求体 MD5 大写十六进制）。
pub fn sign_playback(
    signer: &Signer,
    base: &str,
    values: &[(String, String)],
    body: Option<&[u8]>,
    now_ms: u64,
    device_id: &str,
    iid: &str,
) -> Result<SignedRequest, SignError> {
    let (url, seconds) = prepare_query(base, values, body, now_ms)?;
    let signed = signer.sign(&url, body, seconds, device_id, iid)?;
    let mut headers = vec![
        ("x-khronos".to_string(), signed.x_khronos),
        ("x-helios".to_string(), signed.x_helios),
        ("x-medusa".to_string(), signed.x_medusa),
    ];
    if let Some(b) = body
        && !b.is_empty()
    {
        headers.push(("Content-Type".to_string(), "application/json; charset=utf-8".to_string()));
        headers.push(("x-ss-stub".to_string(), hex::encode_upper(md5(b))));
    }
    Ok(SignedRequest { url, headers })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_values() -> Vec<(String, String)> {
        const PAIRS: &[(&str, &str)] = &[
            ("ac", "wifi"),
            ("channel", "update_64"),
            ("aid", "8662"),
            ("app_name", "novelread"),
            ("version_code", "73932"),
            ("version_name", "7.3.9.32"),
            ("device_platform", "android"),
            ("os", "android"),
            ("os_version", "16"),
            ("ssmix", "a"),
            ("device_type", "25053RT47C"),
            ("device_brand", "Redmi"),
            ("language", "zh"),
            ("os_api", "36"),
            ("manifest_version_code", "73932"),
            ("resolution", "1280*2772"),
            ("dpi", "520"),
            ("update_version_code", "73932"),
            ("host_abi", "arm64-v8a"),
            ("dragon_device_type", "phone"),
            ("pv_player", "73932"),
            ("compliance_status", "0"),
            ("need_personal_recommend", "1"),
            ("player_so_load", "1"),
            ("is_android_pad_screen", "0"),
        ];
        PAIRS.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn enc_matches_reference() {
        assert_eq!(enc("a b!'()*~-_."), "a%20b%21%27%28%29*~-_.");
        assert_eq!(enc("废土"), "%E5%BA%9F%E5%9C%9F");
        assert_eq!(encode_query(&[("k".into(), "v v".into()), ("a".into(), "1".into())]), "k=v%20v&a=1");
    }

    #[test]
    fn prepare_query_matches_reference_helper() {
        // 向量由参考实现 playback_thl_helper.js（Node）在 now=1797613000000 生成。
        let mut values = base_values();
        values.push(("iid".into(), "577665962378041".into()));
        values.push(("cdid".into(), "497b84f0-79d7-401d-9c3f-0dea6f4021e3".into()));
        values.push(("device_id".into(), "577665962177337".into()));
        values.push(("ts".into(), "1797613000".into()));
        let body = br#"{"video_id":"7714349593135483966","content_type":1}"#;
        let (url, seconds) = prepare_query(
            "https://reading.snssdk.com/novel/player/video_model/v1/",
            &values,
            Some(body),
            1_797_613_000_000,
        )
        .unwrap();
        assert_eq!(seconds, 1_797_613_000);
        assert!(
            url.starts_with(
                "https://reading.snssdk.com/novel/player/video_model/v1/?ac=wifi&channel=update_64&aid=8662&app_name=novelread&version_code=73932&version_name=7.3.9.32&device_platform=android&os=android&os_version=16&ssmix=a&device_type=25053RT47C&device_brand=Redmi&language=zh&os_api=36&manifest_version_code=73932&resolution=1280*2772&dpi=520&update_version_code=73932&host_abi=arm64-v8a&dragon_device_type=phone&pv_player=73932&compliance_status=0&need_personal_recommend=1&player_so_load=1&is_android_pad_screen=0&iid=577665962378041&cdid=497b84f0-79d7-401d-9c3f-0dea6f4021e3&device_id=577665962177337&ts=1797613000&_rticket=1797613000021"
            ),
            "url mismatch: {url}"
        );
    }

    #[test]
    fn quickjs_signer_produces_six_headers() {
        let signer = Signer::new().expect("signer init");
        let body = br#"{"video_id":"7714349593135483966","content_type":1}"#;
        let mut values = base_values();
        values.push(("iid".into(), "577665962378041".into()));
        values.push(("cdid".into(), "497b84f0-79d7-401d-9c3f-0dea6f4021e3".into()));
        values.push(("device_id".into(), "577665962177337".into()));
        values.push(("ts".into(), "1797613000".into()));
        let req = sign_playback(
            &signer,
            "https://reading.snssdk.com/novel/player/video_model/v1/",
            &values,
            Some(body),
            1_797_613_000_000,
            "577665962177337",
            "577665962378041",
        )
        .expect("sign playback");
        assert_eq!(req.header("x-khronos"), Some("1797613000"));
        assert_eq!(req.header("Content-Type"), Some("application/json; charset=utf-8"));
        assert_eq!(req.header("x-ss-stub").unwrap().len(), 32);
        let khronos = req.header("x-khronos").unwrap();
        let medusa = req.header("x-medusa").unwrap();
        assert!(!medusa.is_empty() && medusa.len() > 100, "medusa 过短: {khronos}");
        assert!(req.url.contains("_rticket=1797613000021"));
    }
}
