//! ByteVC2-only 剧集的兼容清晰度回退（对照旧后端 `desktop_codec_fallback.py` 与
//! `desktop_codec_urls.py` 的只读协议实现）。
//!
//! 仅当原始播放模型全部轨道的编码都是 `bytevc2` / `bvc2` 时才使用：校验模型自带的
//! `fallback_api`（只允许 `vas-lf-x` / `vas-hl-x` 的 `/video/fplay/1/` HTTPS 地址），
//! 请求一次兼容模型，解析受限嵌套信封并用 `key_seed` 解码 `AES-128-CBC` 地址信封。
//! 不落盘签名地址、不打印地址、不修改设备身份。

use aes::cipher::{generic_array::GenericArray, BlockDecrypt, KeyInit};
use aes::Aes128;
use base64::Engine as _;
use serde_json::{Map, Value};
use sha2::{Digest, Sha512};

const HOSTS: [&str; 2] = ["vas-lf-x.snssdk.com", "vas-hl-x.snssdk.com"];
const SALT_HEX: &str = "4dd4c2e6b83162090e52b3c7a6733ba41cb2462b829ab58a196b39db57177524f49baf7f08e8d68d26a72e37c1a95a2f1f05a51892aef2949732b62a38aadd58";

const TRUSTED_MEDIA_SUFFIXES: &[&str] = &[
    ".qznovelvod.com", ".idouyinvod.com", ".douyinvod.com", ".bytevod.com", ".bytefcdnrd.com",
    ".bytefcdn.com", ".bytecdn.cn", ".bytedcdn.com", ".zjcdn.com", ".bdxiguavod.com",
    ".toutiaovod.com", ".fqnovelvod.com", ".volccdn.com", ".volcvod.com", ".volcgslb.com",
    ".volcvideo.com", ".vlabvod.com", ".pstatp.com", ".snssdk.com", ".bytetos.com",
    ".ibytedtos.com", ".byteimg.com", ".ibyteimg.com", ".ixigua.com", ".ixiguavideo.com",
    ".365yg.com", ".toutiaocdn.com", ".toutiaocdn.net",
];

type CodecResult<T> = Result<T, &'static str>;

fn base64_decode(value: &str) -> CodecResult<Vec<u8>> {
    if !(1..=16384).contains(&value.len()) {
        return Err("invalid-envelope");
    }
    let trimmed = value.trim().trim_matches('"');
    if trimmed.is_empty() {
        return Err("invalid-envelope");
    }
    let unpadded = trimmed.trim_end_matches('=');
    if unpadded.contains('=') {
        return Err("invalid-envelope");
    }
    if unpadded.len() % 4 == 1 {
        return Err("invalid-envelope");
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(unpadded.as_bytes())
        .map_err(|_| "invalid-envelope")
}

/// 模型的全部轨道是否都是 ByteVC2（`bytevc2` / `bvc2`）。
pub(crate) fn unsupported_only(model: &Value) -> bool {
    let Some(rows) = model.get("video_list") else {
        return false;
    };
    let rows: Vec<&Value> = match rows {
        Value::Array(list) => list.iter().collect(),
        Value::Object(map) => map.values().collect(),
        _ => return false,
    };
    if rows.is_empty() {
        return false;
    }
    for row in rows {
        let Some(obj) = row.as_object() else {
            return false;
        };
        let meta = obj.get("video_meta").and_then(Value::as_object);
        let codec_val = match meta.and_then(|m| m.get("codec_type")) {
            Some(v) => Some(v),
            None => obj.get("codec_type"),
        };
        let Some(Value::String(codec)) = codec_val else {
            return false;
        };
        let c = codec.trim().to_ascii_lowercase();
        if c != "bytevc2" && c != "bvc2" {
            return false;
        }
    }
    true
}

struct UrlParts<'a> {
    scheme: &'a str,
    netloc: &'a str,
    host: &'a str,
    port: Option<&'a str>,
    path: &'a str,
    query: &'a str,
    fragment: &'a str,
}

fn split_url(value: &str) -> Option<UrlParts<'_>> {
    let Some(colon) = value.find(':') else {
        return None;
    };
    let scheme = &value[..colon];
    if scheme.is_empty()
        || !scheme.as_bytes()[0].is_ascii_alphabetic()
        || !scheme.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return None;
    }
    let rest = &value[colon + 1..];
    let (netloc, rest) = if let Some(after) = rest.strip_prefix("//") {
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        (&after[..end], &after[end..])
    } else {
        ("", rest)
    };
    let (before_frag, fragment) = match rest.find('#') {
        Some(i) => (&rest[..i], &rest[i + 1..]),
        None => (rest, ""),
    };
    let (path, query) = match before_frag.find('?') {
        Some(i) => (&before_frag[..i], &before_frag[i + 1..]),
        None => (before_frag, ""),
    };
    let host_port = match netloc.rfind('@') {
        Some(i) => &netloc[i + 1..],
        None => netloc,
    };
    // 仅支持常规主机名（兼容地址与媒体地址均为域名，拒绝 IPv6 字面量等非常规形式）。
    if host_port.starts_with('[') {
        return None;
    }
    let (host, port) = match host_port.find(':') {
        Some(i) => (&host_port[..i], Some(&host_port[i + 1..])),
        None => (host_port, None),
    };
    Some(UrlParts {
        scheme,
        netloc,
        host,
        port,
        path,
        query,
        fragment,
    })
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(h), Some(l)) = (hi, lo) {
                    out.push(((h << 4) | l) as u8);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn percent_encode(input: &str) -> String {
    fn quote_byte(b: u8, out: &mut String) {
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    let mut out = String::new();
    for ch in input.chars() {
        let mut buf = [0u8; 4];
        for b in ch.encode_utf8(&mut buf).as_bytes() {
            quote_byte(*b, &mut out);
        }
    }
    out
}

fn parse_qsl(query: &str) -> CodecResult<Vec<(String, String)>> {
    let raw_fields: Vec<&str> = query.split('&').collect();
    if raw_fields.len() > 128 {
        return Err("invalid-compatibility-address");
    }
    let mut pairs = Vec::new();
    for field in raw_fields {
        if field.is_empty() {
            continue;
        }
        let (k, v) = match field.find('=') {
            Some(i) => (&field[..i], &field[i + 1..]),
            None => (field, ""),
        };
        pairs.push((percent_decode(k), percent_decode(v)));
    }
    Ok(pairs)
}

/// 校验并重建兼容模型请求地址：去掉 `force_fids` / `codec_type` 后追加 `codec_type=1`。
pub(crate) fn compatibility_url(model: &Value) -> CodecResult<String> {
    let descriptor = model.get("fallback_api");
    let value = match descriptor {
        Some(Value::Object(map)) => map.get("fallback_api"),
        Some(v) => Some(v),
        None => None,
    };
    let Some(Value::String(value)) = value else {
        return Err("invalid-compatibility-address");
    };
    if value.is_empty() || value.len() > 16384 || value.bytes().any(|b| b < 33) {
        return Err("invalid-compatibility-address");
    }
    let parts = split_url(value).ok_or("invalid-compatibility-address")?;
    if parts.scheme != "https"
        || !HOSTS.contains(&parts.host.to_ascii_lowercase().as_str())
        || !matches!(parts.port, None | Some("443") | Some(""))
        || parts.netloc.contains('@')
        || !parts.fragment.is_empty()
        || !parts.path.starts_with("/video/fplay/1/")
        || parts.path.contains("..")
    {
        return Err("invalid-compatibility-address");
    }
    if let Some(port) = parts.port {
        if !port.is_empty() && port != "443" {
            return Err("invalid-compatibility-address");
        }
        if port.is_empty() && parts.netloc.ends_with(':') {
            // Python urlsplit("https://host:/path").port 为 None，这里与之一致允许空端口。
        }
    }
    let mut pairs = parse_qsl(parts.query)?;
    pairs.retain(|(k, _)| k != "force_fids" && k != "codec_type");
    pairs.push(("codec_type".to_string(), "1".to_string()));
    let query = pairs
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&");
    Ok(format!("https://{}{}?{}", parts.netloc, parts.path, query))
}

fn parse_candidate_model(node: &Value) -> CodecResult<Value> {
    let obj = node.as_object().ok_or("invalid-compatibility-model")?;
    let model_val = obj.get("video_model");
    let model: Value = match model_val {
        None | Some(Value::Null) => node.clone(),
        Some(Value::String(s)) if s.is_empty() => node.clone(),
        Some(Value::Object(m)) if m.is_empty() => node.clone(),
        Some(Value::Object(_)) => model_val.cloned().unwrap_or(Value::Null),
        Some(Value::String(s)) => {
            if s.len() > 4 * 1024 * 1024 {
                return Err("invalid-compatibility-model");
            }
            match serde_json::from_str::<Value>(s) {
                Ok(v) => v,
                Err(_) => {
                    let bytes = base64_decode(s)?;
                    serde_json::from_slice::<Value>(&bytes)
                        .map_err(|_| "invalid-compatibility-model")?
                }
            }
        }
        Some(_) => return Err("invalid-compatibility-model"),
    };
    let Some(model_obj) = model.as_object() else {
        return Err("invalid-compatibility-model");
    };
    let non_empty = match model_obj.get("video_list") {
        Some(Value::Array(list)) => !list.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
        _ => false,
    };
    if !non_empty {
        return Err("invalid-compatibility-model");
    }
    Ok(model)
}

struct CompatVisitor {
    models: Vec<Value>,
    nodes: usize,
}

impl CompatVisitor {
    fn visit(&mut self, node: &Value, depth: usize) -> CodecResult<()> {
        self.nodes += 1;
        if depth > 6 || self.nodes > 64 {
            return Err("invalid-compatibility-model");
        }
        let Some(obj) = node.as_object() else {
            return Ok(());
        };
        if let Some(code) = obj.get("code") {
            let ok = match code {
                Value::Number(n) => n.is_i64() && n.as_i64() == Some(0),
                _ => false,
            };
            if !ok {
                return Err("compatibility-rejected");
            }
        }
        if obj.contains_key("video_list") || obj.contains_key("video_model") {
            self.models.push(parse_candidate_model(node)?);
            return Ok(());
        }
        for key in ["video_info", "data"] {
            if let Some(child) = obj.get(key) {
                if child.is_object() {
                    self.visit(child, depth + 1)?;
                }
            }
        }
        for (key, child) in obj {
            if (8..=24).contains(&key.len())
                && key.bytes().all(|b| b.is_ascii_digit())
            {
                self.visit(child, depth + 1)?;
            }
        }
        Ok(())
    }
}

/// 在受限嵌套信封中查找唯一兼容模型，并校验 `video_id` 一致；返回浅合并后的原始模型。
pub(crate) fn parse_compatible(value: &Value, original: &Value) -> CodecResult<Value> {
    let mut visitor = CompatVisitor {
        models: Vec::new(),
        nodes: 0,
    };
    visitor.visit(value, 0)?;
    if visitor.models.len() != 1 || unsupported_only(&visitor.models[0]) {
        return Err("no-compatible-model");
    }
    let model = visitor.models.into_iter().next().ok_or("no-compatible-model")?;
    let original_id = model_id(original);
    let new_id = model_id(&model);
    if !original_id.is_empty() && !new_id.is_empty() && original_id != new_id {
        return Err("different-video-model");
    }
    let mut merged = original.as_object().cloned().unwrap_or_default();
    if let Some(model_obj) = model.as_object() {
        for (k, v) in model_obj {
            merged.insert(k.clone(), v.clone());
        }
    }
    Ok(Value::Object(merged))
}

fn model_id(model: &Value) -> String {
    match model.get("video_id") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn validate_media_url(text: &str) -> CodecResult<()> {
    if text.is_empty() || text.len() > 8192 {
        return Err("invalid-media-url");
    }
    let parts = split_url(text).ok_or("invalid-media-url")?;
    let host = parts.host.to_ascii_lowercase();
    if parts.scheme != "https"
        || parts.netloc.contains('@')
        || !parts.fragment.is_empty()
        || host.is_empty()
        || !TRUSTED_MEDIA_SUFFIXES.iter().any(|s| host.ends_with(s))
        || !matches!(parts.port, None | Some("443") | Some(""))
    {
        return Err("invalid-media-url");
    }
    if let Some(port) = parts.port {
        if !port.is_empty() && port != "443" {
            return Err("invalid-media-url");
        }
    }
    Ok(())
}

fn aes_cbc_decrypt(key: &[u8], iv: &[u8], data: &[u8]) -> CodecResult<Vec<u8>> {
    if data.len() % 16 != 0 || key.len() != 16 || iv.len() != 16 {
        return Err("invalid-envelope");
    }
    let cipher = Aes128::new(GenericArray::from_slice(key));
    let mut prev = [0u8; 16];
    prev.copy_from_slice(iv);
    let mut out = Vec::with_capacity(data.len());
    for chunk in data.chunks_exact(16) {
        let mut block = GenericArray::clone_from_slice(chunk);
        cipher.decrypt_block(&mut block);
        for i in 0..16 {
            out.push(block[i] ^ prev[i]);
        }
        prev.copy_from_slice(chunk);
    }
    Ok(out)
}

fn decode_address(value: &str, seed: Option<&Value>) -> CodecResult<String> {
    let mut payload_owned: Vec<u8>;
    let text_owned: String;
    let text: &str = if value.starts_with("https://") {
        value
    } else {
        payload_owned = base64_decode(value)?;
        if payload_owned.first() == Some(&0xA8) {
            if payload_owned.len() < 20
                || payload_owned[2..4] != [1, 0]
                || (payload_owned.len() - 4) % 16 != 0
            {
                return Err("invalid-envelope");
            }
            let Some(Value::String(seed_str)) = seed else {
                return Err("invalid-seed");
            };
            let secret = base64_decode(seed_str)?;
            if secret.is_empty() || secret.len() > 4096 {
                return Err("invalid-seed");
            }
            let salt = hex::decode(SALT_HEX).map_err(|_| "invalid-envelope")?;
            let mut hasher = Sha512::new();
            let secret_hash = Sha512::digest(&secret);
            hasher.update(secret_hash);
            hasher.update(&salt);
            let material = hasher.finalize();
            let key = &material[..16];
            let iv = &material[16..32];
            let mut plain = aes_cbc_decrypt(key, iv, &payload_owned[4..])?;
            let pad = *plain.last().ok_or("invalid-padding")? as usize;
            if !(1..=16).contains(&pad) || plain.len() < pad {
                return Err("invalid-padding");
            }
            if plain[plain.len() - pad..].iter().any(|b| *b as usize != pad) {
                return Err("invalid-padding");
            }
            plain.truncate(plain.len() - pad);
            while plain.last() == Some(&0) {
                plain.pop();
            }
            payload_owned = plain;
        }
        text_owned = String::from_utf8(payload_owned).map_err(|_| "invalid-encoding")?;
        &text_owned
    };
    let normalized = text
        .trim()
        .replace("\\/", "/")
        .replace("\\u0026", "&")
        .replace("&amp;", "&");
    validate_media_url(&normalized)?;
    Ok(normalized)
}

fn decode_row(row: &Value, seed: Option<&Value>) -> Option<Value> {
    let obj = row.as_object()?;
    let mut out = Map::new();
    for (k, v) in obj {
        out.insert(k.clone(), v.clone());
    }
    let main = obj.get("main_url").and_then(Value::as_str);
    let decoded_main = decode_address(main?, seed).ok()?;
    out.insert("main_url".to_string(), Value::String(decoded_main));
    let backups: Vec<Option<&Value>> = vec![obj.get("backup_url"), obj.get("backup_url_1")];
    out.remove("backup_url");
    out.remove("backup_url_1");
    for address in backups {
        let Some(Value::String(s)) = address else {
            continue;
        };
        if s.is_empty() {
            continue;
        }
        if let Ok(decoded) = decode_address(s, seed) {
            out.insert("backup_url".to_string(), Value::String(decoded));
            break;
        }
    }
    Some(Value::Object(out))
}

/// 解码兼容模型中的轨道地址信封；只保留至少有一条可用地址的轨道。
pub(crate) fn decode_model_urls(model: &Value) -> CodecResult<Value> {
    let Some(obj) = model.as_object() else {
        return Err("invalid-tracks");
    };
    let rows = obj.get("video_list").ok_or("invalid-tracks")?;
    let seed = obj.get("key_seed");
    let mut out = obj.clone();
    let entries: Vec<(usize, &Value)> = match rows {
        Value::Array(list) if (1..=64).contains(&list.len()) => {
            list.iter().enumerate().collect()
        }
        Value::Object(map) if (1..=64).contains(&map.len()) => {
            map.values().enumerate().collect()
        }
        _ => return Err("invalid-tracks"),
    };
    let is_list = rows.is_array();
    let mut usable: Vec<Value> = Vec::new();
    for (_, row) in entries {
        if let Some(decoded) = decode_row(row, seed) {
            usable.push(decoded);
        }
    }
    if usable.is_empty() {
        return Err("no-usable-address");
    }
    out.insert(
        "video_list".to_string(),
        if is_list {
            Value::Array(usable)
        } else {
            // JSON 对象保持原键序即可：Envelope 解析不依赖轨道键名。
            let mut map = Map::new();
            for (i, row) in usable.into_iter().enumerate() {
                map.insert(i.to_string(), row);
            }
            Value::Object(map)
        },
    );
    out.remove("key_seed");
    Ok(Value::Object(out))
}

/// 兼容模型的公开类型：解析并解码后交给 `parse::build_video_model` 还原为统一模型。
pub(crate) fn fallback_model_from_response(
    root: &Value,
    original: &Value,
) -> CodecResult<Value> {
    let compatible = parse_compatible(root, original)?;
    let decoded = decode_model_urls(&compatible)?;
    if unsupported_only(&decoded) {
        return Err("no-compatible-model");
    }
    Ok(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockEncrypt;

    fn b64(bytes: &[u8]) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    }

    fn encrypt_address(seed_plain: &[u8], plain_url: &str) -> (String, String) {
        let secret = seed_plain;
        let salt = hex::decode(SALT_HEX).unwrap();
        let mut h = Sha512::new();
        h.update(Sha512::digest(secret));
        h.update(&salt);
        let material = h.finalize();
        let key = &material[..16];
        let iv = &material[16..32];
        let mut plain = plain_url.as_bytes().to_vec();
        let pad = 16 - (plain.len() % 16);
        plain.extend(std::iter::repeat_n(pad as u8, pad));
        let cipher = Aes128::new(GenericArray::from_slice(key));
        let mut prev = [0u8; 16];
        prev.copy_from_slice(iv);
        let mut ciphertext = Vec::new();
        for chunk in plain.chunks_exact(16) {
            let mut block = [0u8; 16];
            for i in 0..16 {
                block[i] = chunk[i] ^ prev[i];
            }
            let mut ga = GenericArray::clone_from_slice(&block);
            cipher.encrypt_block(&mut ga);
            ciphertext.extend_from_slice(&ga);
            prev.copy_from_slice(&ga);
        }
        let mut payload = vec![0xA8, 0x00, 0x01, 0x00];
        payload.extend_from_slice(&ciphertext);
        (b64(&payload), b64(secret))
    }

    fn track(codec: &str, url: &str) -> Value {
        serde_json::json!({
            "main_url": url,
            "backup_url": "",
            "video_meta": {
                "codec_type": codec,
                "definition": "720p",
                "vwidth": 720,
                "vheight": 1280,
                "size": 1024,
                "bitrate": 1000
            },
            "encrypt_info": {"encrypt": false}
        })
    }

    #[test]
    fn unsupported_only_checks_all_tracks() {
        let only = serde_json::json!({
            "video_list": {
                "a": track("bytevc2", "https://v.douyinvod.com/a.mp4"),
                "b": track(" BVC2 ", "https://v.douyinvod.com/b.mp4")
            }
        });
        assert!(unsupported_only(&only));
        let mixed = serde_json::json!({
            "video_list": {
                "a": track("bytevc2", "https://v.douyinvod.com/a.mp4"),
                "b": track("h264", "https://v.douyinvod.com/b.mp4")
            }
        });
        assert!(!unsupported_only(&mixed));
        let empty = serde_json::json!({"video_list": []});
        assert!(!unsupported_only(&empty));
        let missing = serde_json::json!({"video_id": "12345678"});
        assert!(!unsupported_only(&missing));
    }

    #[test]
    fn compatibility_url_filters_and_validates() {
        let model = serde_json::json!({
            "fallback_api": {
                "fallback_api": "https://vas-lf-x.snssdk.com/video/fplay/1/abc?codec_type=5&force_fids=x&k=a%20b&z="
            }
        });
        let url = compatibility_url(&model).unwrap();
        assert_eq!(
            url,
            "https://vas-lf-x.snssdk.com/video/fplay/1/abc?k=a%20b&z=&codec_type=1"
        );
        for bad in [
            "http://vas-lf-x.snssdk.com/video/fplay/1/abc",
            "https://evil.example.com/video/fplay/1/abc",
            "https://vas-lf-x.snssdk.com:8443/video/fplay/1/abc",
            "https://user@vas-lf-x.snssdk.com/video/fplay/1/abc",
            "https://vas-lf-x.snssdk.com/video/fplay/1/../x",
            "https://vas-lf-x.snssdk.com/other/1/abc",
            "https://vas-lf-x.snssdk.com/video/fplay/1/abc#frag",
        ] {
            assert!(compatibility_url(&serde_json::json!({"fallback_api": bad})).is_err(), "{bad}");
        }
        // 直接字符串形式同样接受
        assert!(compatibility_url(&serde_json::json!({
            "fallback_api": "https://vas-hl-x.snssdk.com/video/fplay/1/abc?codec_type=2"
        })).is_ok());
    }

    #[test]
    fn parse_compatible_requires_single_matching_model() {
        let original = serde_json::json!({
            "video_id": "7123456789012345678",
            "video_list": {"a": track("bytevc2", "https://v.douyinvod.com/a.mp4")}
        });
        let ok = serde_json::json!({
            "code": 0,
            "data": {
                "video_info": {
                    "video_id": "7123456789012345678",
                    "video_list": [
                        {"main_url": "https://v.douyinvod.com/b.mp4", "video_meta": {"codec_type": "h264"}}
                    ]
                }
            }
        });
        let merged = fallback_model_from_response(&ok, &original).unwrap();
        assert!(!unsupported_only(&merged));
        let wrong_code = serde_json::json!({"code": 1, "data": {"video_list": [{}]}});
        assert!(parse_compatible(&wrong_code, &original).is_err());
        let two = serde_json::json!({
            "video_info": {"video_list": [{"video_meta": {"codec_type": "h264"}}]},
            "data": {"video_list": [{"video_meta": {"codec_type": "h264"}}]}
        });
        assert!(parse_compatible(&two, &original).is_err());
        let other_video = serde_json::json!({
            "video_id": "7000000000000000000",
            "video_list": [{"main_url": "https://v.douyinvod.com/b.mp4", "video_meta": {"codec_type": "h264"}}]
        });
        assert!(parse_compatible(&other_video, &original).is_err());
    }

    #[test]
    fn decode_envelopes_and_validate_media_origin() {
        let seed_plain = b"0123456789abcdef";
        let plain_url = "https://v3-web.douyinvod.com/abc/video.mp4?sign=ok";
        let (enc, seed) = encrypt_address(seed_plain, plain_url);
        let seed_val = Value::String(seed);
        assert_eq!(decode_address(&enc, Some(&seed_val)).unwrap(), plain_url);
        // 直接 https 地址不要求 key_seed
        assert_eq!(decode_address(plain_url, None).unwrap(), plain_url);
        // 标准 base64 明文地址也支持
        let plain_b64 = base64::engine::general_purpose::STANDARD.encode(plain_url);
        assert_eq!(decode_address(&plain_b64, None).unwrap(), plain_url);
        // 不受信任的媒体域名拒绝
        let bad = base64::engine::general_purpose::STANDARD.encode("https://evil.example.com/a.mp4");
        assert!(decode_address(&bad, None).is_err());
        // 模型解码：保留可用轨道并移除 key_seed
        let model = serde_json::json!({
            "key_seed": seed_val,
            "video_list": [
                {
                    "main_url": enc,
                    "backup_url": "https://v3-web.douyinvod.com/backup.mp4",
                    "backup_url_1": "",
                    "video_meta": {"codec_type": "h264", "vheight": 720}
                },
                {
                    "main_url": "not-a-valid-envelope",
                    "video_meta": {"codec_type": "h264", "vheight": 1080}
                }
            ]
        });
        let decoded = decode_model_urls(&model).unwrap();
        let list = decoded["video_list"].as_array().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["main_url"].as_str().unwrap(), plain_url);
        assert_eq!(list[0]["backup_url"].as_str().unwrap(), "https://v3-web.douyinvod.com/backup.mp4");
        assert!(decoded.get("key_seed").is_none());
        // 全部不可用 → 报错
        let none = serde_json::json!({
            "key_seed": Value::Null,
            "video_list": [{"main_url": "https://evil.example.com/a.mp4"}]
        });
        assert!(decode_model_urls(&none).is_err());
    }
}
