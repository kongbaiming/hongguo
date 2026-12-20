//! 匿名设备注册（移植自 `playback_thl_helper.js` 的 `register` 操作）。
//!
//! 请求体 = `746305100000` + 32 字节随机数 + AES-128-CBC(PKCS7, 明文 = SHA512(gzip(JSON)) || gzip(JSON))。
//! 密钥由随机数与固定盐经两次 SHA-512 派生。响应返回 `device_id` / `install_id`。

use crate::{now_ms, ApiError, Upstream};
use aes::cipher::{BlockEncrypt, KeyInit};
use flate2::write::GzEncoder;
use flate2::Compression;
use hg_store::DeviceIdentity;
use md5::{Digest as _, Md5};
use rand::RngCore;
use serde_json::{json, Value};
use sha2::Sha512;
use std::io::Write;

const REGISTER_URL: &str = "https://log5-applog-lf.fqnovel.com/service/2/device_register/?tt_data=a&cronet_version=8d40f833_2026-03-03&ttnet_version=4.2.243.31-douyin&use_store_region_cookie=1";
const REGISTER_UA: &str = "com.phoenix.read/72232 (Linux; U; Android 16; zh_CN; 25053RT47C; Build/BP2A.250605.031.A3)";
const KDF_SALT_HEX: &str = "4dd4c2e6b83162090e52b3c7a6733ba41cb2462b829ab58a196b39db57177524f49baf7f08e8d68d26a72e37c1a95a2f1f05a51892aef2949732b62a38aadd58";

impl Upstream {
    /// 注册一个新的匿名设备身份（每次调用都会向上游发起一次注册）。
    pub(crate) fn register_identity(&self) -> Result<DeviceIdentity, ApiError> {
        let now = now_ms();
        let (body, cdid) = build_register_body(now);
        let stub = hex::encode_upper(Md5::digest(&body));
        let resp = self
            .http
            .post(REGISTER_URL)
            .header("User-Agent", REGISTER_UA)
            .header("Accept", "application/json")
            .header("Content-Type", "application/octet-stream;tt-data=a")
            .header("log-encode-type", "gzip")
            .header("x-ss-dp", "8662")
            .header("x-ss-req-ticket", now.to_string())
            .header("x-vc-bdturing-sdk-version", "4.0.3.cn")
            .header("lc", "101")
            .header("sdk-version", "2")
            .header("passport-sdk-version", "5051452")
            .header("x-neptune", "-8|50:51:59:30:40:47:49:39")
            .header("x-ss-stub", stub)
            .body(body)
            .send()
            .map_err(|e| ApiError::Registration(format!("设备注册请求失败: {e}")))?;
        let status = resp.status().as_u16();
        if status != 200 {
            return Err(ApiError::Registration(format!("设备注册 HTTP {status}")));
        }
        let bytes = resp
            .bytes()
            .map_err(|e| ApiError::Registration(format!("读取注册响应失败: {e}")))?;
        if bytes.len() > 2 * 1024 * 1024 {
            return Err(ApiError::Registration("注册响应过大".into()));
        }
        parse_register_response(&bytes, cdid)
    }
}

fn build_register_body(now: u64) -> (Vec<u8>, String) {
    let mut rng = rand::thread_rng();
    let mut openudid_bytes = [0u8; 8];
    rng.fill_bytes(&mut openudid_bytes);
    let openudid = hex::encode(openudid_bytes);
    let cdid = uuid::Uuid::new_v4().to_string();
    let clientudid = uuid::Uuid::new_v4().to_string();
    let req_id = uuid::Uuid::new_v4().to_string();

    let header = json!({
        "display_name": "红果免费短剧",
        "update_version_code": 73932,
        "manifest_version_code": 73932,
        "app_version_minor": "7.3.9.32",
        "aid": 8662,
        "channel": "update_64",
        "package": "com.phoenix.read",
        "app_version": "7.3.9.32",
        "version_code": 73932,
        "sdk_version": "3.7.0-rc.34-fanqie-xiaoshuo",
        "sdk_target_version": 29,
        "git_hash": "3a88f4e",
        "os": "Android",
        "os_version": "16",
        "os_api": 36,
        "device_model": "25053RT47C",
        "device_brand": "Redmi",
        "device_manufacturer": "Redmi",
        "cpu_abi": "arm64-v8a",
        "release_build": "b5e187f",
        "density_dpi": 520,
        "display_density": "mdpi",
        "resolution": "1280x2772",
        "language": "zh",
        "timezone": 8,
        "access": "wifi",
        "not_request_sender": 0,
        "carrier": "CHINA MOBILE",
        "mcc_mnc": "46000",
        "rom": "eng.root.20231116.160340",
        "rom_version": "W528JS release-keys",
        "cdid": cdid,
        "sig_hash": "56a962410c494bbaf0b58dba20cae56f",
        "openudid": openudid,
        "clientudid": clientudid,
        "ipv6_list": [],
        "region": "CN",
        "tz_name": "Asia/Shanghai",
        "tz_offset": 28800,
        "sim_region": "cn",
        "sim_serial_number": [],
        "oaid_may_support": false,
        "req_id": req_id,
        "device_platform": "android",
        "custom": {
            "account_region_src": "fallback",
            "account_region": "cn",
            "host_bit": 64,
            "dragon_device_type": "phone"
        },
        "pre_installed_channel": "",
        "apk_first_install_time": now,
        "is_system_app": 0,
        "sdk_flavor": "china",
        "guest_mode": 0
    });
    let payload = json!({
        "magic_tag": "ss_app_log",
        "header": header,
        "_gen_time": now
    });
    let payload_bytes = serde_json::to_vec(&payload).unwrap_or_default();

    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    let _ = gz.write_all(&payload_bytes);
    let gz = gz.finish().unwrap_or_default();

    let mut random = [0u8; 32];
    rng.fill_bytes(&mut random);
    let salt = hex::decode(KDF_SALT_HEX).unwrap_or_default();
    let mut seed = Vec::with_capacity(64 + salt.len());
    seed.extend_from_slice(&Sha512::digest(random));
    seed.extend_from_slice(&salt);
    let derived = Sha512::digest(&seed);
    let key = &derived[0..16];
    let iv = &derived[16..32];

    let mut plain = Vec::with_capacity(64 + gz.len());
    plain.extend_from_slice(&Sha512::digest(&gz));
    plain.extend_from_slice(&gz);
    let ciphertext = aes128_cbc_pkcs7_encrypt(key, iv, &plain);

    let mut body = Vec::with_capacity(6 + 32 + ciphertext.len());
    body.extend_from_slice(&[0x74, 0x63, 0x05, 0x10, 0x00, 0x00]);
    body.extend_from_slice(&random);
    body.extend_from_slice(&ciphertext);
    (body, cdid)
}

fn aes128_cbc_pkcs7_encrypt(key: &[u8], iv: &[u8], plain: &[u8]) -> Vec<u8> {
    let cipher = aes::Aes128::new_from_slice(key).expect("AES-128 key 长度固定为 16");
    let pad = 16 - (plain.len() % 16);
    let mut padded = Vec::with_capacity(plain.len() + pad);
    padded.extend_from_slice(plain);
    padded.resize(plain.len() + pad, pad as u8);
    type Block = aes::cipher::generic_array::GenericArray<u8, aes::cipher::consts::U16>;
    let mut prev = Block::clone_from_slice(iv);
    let mut out = Vec::with_capacity(padded.len());
    for chunk in padded.chunks_exact(16) {
        let mut block = Block::clone_from_slice(chunk);
        for (b, p) in block.iter_mut().zip(prev.iter()) {
            *b ^= *p;
        }
        cipher.encrypt_block(&mut block);
        prev = block;
        out.extend_from_slice(&block);
    }
    out
}

fn response_id(value: &Value, names: &[&str]) -> Option<String> {
    for key in names {
        let candidate = value.get(*key);
        let resolved: Option<&Value> = match candidate {
            Some(Value::Null) => None,
            Some(Value::String(s)) if s.is_empty() => None,
            other => other,
        };
        if let Some(v) = resolved {
            let text = match v {
                Value::Number(n) => {
                    if let Some(u) = n.as_u64() {
                        if u > 0 { u.to_string() } else { String::new() }
                    } else {
                        String::new()
                    }
                }
                Value::String(s) => s.clone(),
                _ => String::new(),
            };
            if !text.is_empty() && text.len() <= 30 && text.bytes().all(|b| b.is_ascii_digit()) && text.bytes().any(|b| b != b'0') {
                return Some(text);
            }
        }
    }
    None
}

fn parse_register_response(bytes: &[u8], cdid: String) -> Result<DeviceIdentity, ApiError> {
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|e| ApiError::Registration(format!("注册响应不是 JSON: {e}")))?;
    let device_id = response_id(&value, &["device_id_str", "device_id"]);
    let iid = response_id(&value, &["install_id_str", "install_id"]);
    match (device_id, iid) {
        (Some(device_id), Some(iid)) => {
            let identity = DeviceIdentity { device_id, iid, cdid };
            if identity.is_valid() {
                Ok(identity)
            } else {
                Err(ApiError::Registration("注册返回的身份未通过校验".into()))
            }
        }
        _ => Err(ApiError::Registration("注册响应缺少 device_id / install_id".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_body_layout_is_valid() {
        let (body, cdid) = build_register_body(1_797_613_000_000);
        assert_eq!(&body[0..6], &[0x74, 0x63, 0x05, 0x10, 0x00, 0x00]);
        assert_eq!(body.len() % 16, 6); // 6 字节头 + 32 字节随机数 + 16 的倍数密文
        assert_eq!(cdid.len(), 36);
        assert_eq!(body[6..38].len(), 32);
    }

    #[test]
    fn register_response_parsing() {
        let ok = br#"{"device_id_str":"577665962177337","install_id":577665962378041,"device_token":""}"#;
        let id = parse_register_response(ok, "c".into()).unwrap();
        assert_eq!(id.device_id, "577665962177337");
        assert_eq!(id.iid, "577665962378041");
        assert!(parse_register_response(br#"{"device_id":0,"install_id":""}"#, "c".into()).is_err());
        assert!(parse_register_response(b"not json", "c".into()).is_err());
    }
}
