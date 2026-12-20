//! Passport 账号请求签名（独立纯 Rust 实现，对照旧 `phone_account_signing.py` 与 Medusa 组件）。
//!
//! 组件：
//! - X-Gorgon 8404（MD5 摘要 + RC4 + 字节变换）；
//! - X-Helios / X-Ladon（MD5 + 64 位轮函数）；
//! - X-Medusa（SM3 摘要分支、protobuf 证明消息、自定义扰码与分组密码信封）；
//! - Passport/账号请求的精确 URL 编码（对齐 Python `urllib.parse.urlencode/quote_plus`）。

#![allow(dead_code)]

use crate::sign_tables::{BOXES, DIGEST_INDICES, DIGEST_ROUND_CONSTANTS, ROWS, SHIFT};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use md5::{Digest as Md5Digest, Md5};
use rand::rngs::OsRng;
use rand::RngCore;
use sm3::{Digest as Sm3Digest, Sm3};
use std::collections::BTreeMap;

pub const AID: u32 = 8662;
pub const LICENSE_ID: u32 = 1588093228;
pub const SIGN_ERROR: &str = "账号签名准备失败，请稍后重试";

const SEED: [u8; 32] = [
    0x8e, 0xbd, 0xfa, 0x38, 0x06, 0xec, 0xc5, 0xce, 0xe7, 0x94, 0x23, 0xe6, 0x02, 0x9e, 0xd8, 0x25,
    0x40, 0xbc, 0x22, 0x18, 0xbb, 0x7e, 0xae, 0xf7, 0x1c, 0xb6, 0x91, 0xf7, 0xaa, 0x8a, 0xa2, 0xf5,
];
const KEY: [u8; 16] = [
    0xf1, 0x59, 0x33, 0x76, 0x76, 0x6e, 0xa9, 0x8d, 0x34, 0xf3, 0x1b, 0x05, 0x7a, 0x9d, 0x5b, 0xe4,
];
const IV: [u8; 16] = [
    0x1f, 0xe1, 0x09, 0xa4, 0x12, 0x52, 0x83, 0xf4, 0x18, 0xde, 0x9e, 0x05, 0x1a, 0x96, 0x9e, 0x12,
];
const PREFIX: [u8; 8] = [0x40, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
const VERSION: [u8; 20] = [
    0x05, 0x00, 0x00, 0x00, 0x2d, 0x4b, 0x4f, 0xca, 0x49, 0x75, 0x0d, 0x43, 0x3f, 0xb5, 0xae, 0x2c,
    0x22, 0x6d, 0xcc, 0x56,
];
const CIPHER_CONSTANTS: [u32; 4] = [0xca025ddc, 0x823dc546, 0xc9420583, 0xc298225f];

/// 一次签名使用的随机量（测试可注入固定值）。
#[derive(Clone)]
pub(crate) struct SignNonces {
    pub gorgon_nonce: u16,
    pub helios_nonce: [u8; 4],
    pub medusa_nonces: [u32; 3],
    pub trace_a: [u8; 16],
    pub trace_b: [u8; 8],
}

impl SignNonces {
    pub(crate) fn random() -> Self {
        let mut rng = OsRng;
        let mut b2 = [0u8; 2];
        let mut b4 = [0u8; 4];
        let mut b12 = [0u8; 12];
        let mut trace_a = [0u8; 16];
        let mut trace_b = [0u8; 8];
        rng.fill_bytes(&mut b2);
        rng.fill_bytes(&mut b4);
        rng.fill_bytes(&mut b12);
        rng.fill_bytes(&mut trace_a);
        rng.fill_bytes(&mut trace_b);
        let m0 = u32::from_le_bytes(b12[0..4].try_into().unwrap());
        let m1 = u32::from_le_bytes(b12[4..8].try_into().unwrap());
        let m2 = u32::from_le_bytes(b12[8..12].try_into().unwrap());
        Self {
            gorgon_nonce: u16::from_le_bytes(b2),
            helios_nonce: b4,
            medusa_nonces: [m0, m1, m2],
            trace_a,
            trace_b,
        }
    }
}

pub fn md5_bytes(data: &[u8]) -> [u8; 16] {
    let d = <Md5 as Md5Digest>::digest(data);
    let mut out = [0u8; 16];
    out.copy_from_slice(&d);
    out
}

pub fn sm3_bytes(data: &[u8]) -> [u8; 32] {
    let d = <Sm3 as Sm3Digest>::digest(data);
    let mut out = [0u8; 32];
    out.copy_from_slice(&d);
    out
}

fn md5_hex_upper(data: &[u8]) -> String {
    let mut s = hex::encode(md5_bytes(data));
    s.make_ascii_uppercase();
    s
}

// ---------------------------------------------------------------------------
// URL 编码（对齐 Python urllib.parse.quote_plus / urlencode）
// ---------------------------------------------------------------------------

/// Python `quote_plus(s, safe='')` 等价实现：保留 `A-Za-z0-9-._~`，空格转 `+`，其余 UTF-8 字节 %XX。
pub fn quote_plus(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else if b == b' ' {
            out.push('+');
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 15) as usize] as char);
        }
    }
    out
}

/// Python `urlencode(sorted(items.items()))` 等价实现（按 key 排序，值用 `quote_plus`）。
pub fn urlencode_sorted(items: &BTreeMap<String, String>) -> String {
    let mut out = String::new();
    for (i, (k, v)) in items.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        out.push_str(&quote_plus(k));
        out.push('=');
        out.push_str(&quote_plus(v));
    }
    out
}

// ---------------------------------------------------------------------------
// RC4 / X-Gorgon
// ---------------------------------------------------------------------------

fn rc4(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut s: [u8; 256] = [0; 256];
    for (i, v) in s.iter_mut().enumerate() {
        *v = i as u8;
    }
    let mut j: u8 = 0;
    for i in 0..256 {
        j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
        s.swap(i, j as usize);
    }
    let mut i: u8 = 0;
    j = 0;
    let mut out = Vec::with_capacity(data.len());
    for &b in data {
        i = i.wrapping_add(1);
        j = j.wrapping_add(s[i as usize]);
        s.swap(i as usize, j as usize);
        let k = s[(s[i as usize] as usize + s[j as usize] as usize) % 256];
        out.push(b ^ k);
    }
    out
}

/// 生成 X-Gorgon 8404 头；`nonce` 为 `None` 时随机。
pub fn gorgon(query: &[u8], body: &[u8], seconds: u64, nonce: Option<u16>) -> Result<String, &'static str> {
    let nonce = nonce.unwrap_or_else(|| {
        let mut b = [0u8; 2];
        OsRng.fill_bytes(&mut b);
        u16::from_le_bytes(b)
    });
    gorgon_with_nonce(query, body, seconds, nonce)
}

pub(crate) fn gorgon_with_nonce(query: &[u8], body: &[u8], seconds: u64, nonce: u16) -> Result<String, &'static str> {
    if seconds > u32::MAX as u64 {
        return Err(SIGN_ERROR);
    }
    let mut payload = Vec::with_capacity(20);
    payload.extend_from_slice(&md5_bytes(query)[..4]);
    if body.is_empty() {
        payload.extend_from_slice(&[0u8; 4]);
    } else {
        payload.extend_from_slice(&md5_bytes(body)[..4]);
    }
    payload.extend_from_slice(&[0u8; 4]);
    payload.extend_from_slice(&[0x00, 0x04, 0x06, 0x04]);
    payload.extend_from_slice(&(seconds as u32).to_be_bytes());
    let key = [0x4a, 0x40, 0x16, (nonce >> 8) as u8, 0x47, 0x6c, 0x01, (nonce & 255) as u8];
    let mut stream = rc4(&key, &payload);
    debug_assert_eq!(stream.len(), 20);
    for i in 0..20 {
        let a = stream[i];
        let b = (a >> 4) | (a << 4);
        let c = stream[(i + 1) % 20];
        let d = b ^ c;
        let e = d.reverse_bits();
        let f = e ^ 20u8;
        let h = !f;
        stream[i] = h;
    }
    let mut out = Vec::with_capacity(26);
    out.extend_from_slice(&[0x84, 0x04]);
    out.extend_from_slice(&nonce.to_le_bytes());
    out.extend_from_slice(&[0x40, 0x01]);
    out.extend_from_slice(&stream);
    Ok(hex::encode(out))
}

// ---------------------------------------------------------------------------
// X-Helios / XLadon
// ---------------------------------------------------------------------------

fn ror64(value: u64, count: u32) -> u64 {
    let c = count % 64;
    if c == 0 { value } else { value.rotate_right(c) }
}

fn encrypt_ladon_input(hash_table: &[u8; 288], block: &[u8]) -> [u8; 16] {
    let mut data0 = u64::from_le_bytes(block[0..8].try_into().unwrap());
    let mut data1 = u64::from_le_bytes(block[8..16].try_into().unwrap());
    for i in 0..0x22usize {
        let mut hb = [0u8; 8];
        hb.copy_from_slice(&hash_table[i * 8..i * 8 + 8]);
        let hash = u64::from_le_bytes(hb);
        data1 = hash ^ data0.wrapping_add(ror64(data1, 8));
        data0 = data1 ^ ror64(data0, 0x3d);
    }
    let mut out = [0u8; 16];
    out[..8].copy_from_slice(&data0.to_le_bytes());
    out[8..].copy_from_slice(&data1.to_le_bytes());
    out
}

fn encrypt_ladon(md5hex: &[u8], data: &[u8], size: usize) -> Vec<u8> {
    let mut hash_table = [0u8; 288];
    hash_table[..32].copy_from_slice(md5hex);
    let mut temp: Vec<u64> = (0..4)
        .map(|i| {
            let mut b = [0u8; 8];
            b.copy_from_slice(&hash_table[i * 8..i * 8 + 8]);
            u64::from_le_bytes(b)
        })
        .collect();
    let mut buffer_b0 = temp[0];
    let mut buffer_b8 = temp[1];
    temp.drain(0..2);
    for i in 0..0x22u64 {
        let x9 = buffer_b0;
        let mut x8 = ror64(buffer_b8, 8);
        x8 = x8.wrapping_add(x9);
        x8 ^= i;
        temp.push(x8);
        x8 ^= ror64(x9, 61);
        hash_table[(i as usize + 1) * 8..(i as usize + 1) * 8 + 8].copy_from_slice(&x8.to_le_bytes());
        buffer_b0 = x8;
        buffer_b8 = temp.remove(0);
    }
    let new_size = if size % 16 > 0 { size + (16 - size % 16) } else { size };
    let mut input = vec![0u8; new_size];
    input[..size].copy_from_slice(data);
    if new_size > size {
        let pad_byte = (16 - (size % 16)) as u8;
        for b in input[size..].iter_mut() {
            *b = pad_byte;
        }
    }
    let mut output = Vec::with_capacity(new_size);
    for chunk in input.chunks_exact(16) {
        output.extend_from_slice(&encrypt_ladon_input(&hash_table, chunk));
    }
    output
}

fn ladon_encrypt(timestamp: u64, license_id: u32, aid: u32, random_bytes: [u8; 4]) -> Result<String, &'static str> {
    if timestamp > u32::MAX as u64 {
        return Err(SIGN_ERROR);
    }
    let data = format!("{timestamp}-{license_id}-{aid}");
    let mut keygen = Vec::with_capacity(4 + 8);
    keygen.extend_from_slice(&random_bytes);
    keygen.extend_from_slice(aid.to_string().as_bytes());
    let md5hex = hex::encode(md5_bytes(&keygen));
    let encrypted = encrypt_ladon(md5hex.as_bytes(), data.as_bytes(), data.len());
    let mut payload = Vec::with_capacity(4 + encrypted.len());
    payload.extend_from_slice(&random_bytes);
    payload.extend_from_slice(&encrypted);
    Ok(B64.encode(payload))
}

pub fn helios(seconds: u64, nonce: Option<[u8; 4]>) -> Result<String, &'static str> {
    let nonce = nonce.unwrap_or_else(|| {
        let mut b = [0u8; 4];
        OsRng.fill_bytes(&mut b);
        b
    });
    helios_with_nonce(seconds, nonce)
}

pub(crate) fn helios_with_nonce(seconds: u64, nonce: [u8; 4]) -> Result<String, &'static str> {
    ladon_encrypt(seconds, LICENSE_ID, AID, nonce)
}

// ---------------------------------------------------------------------------
// Medusa 摘要分支
// ---------------------------------------------------------------------------

fn rotate32(value: u32, bits: i64) -> u32 {
    let b = bits.rem_euclid(32) as u32;
    value.rotate_left(b)
}

pub(crate) fn selector(query_digest: &[u8], body_digest: &[u8], seconds: u64) -> Result<u32, &'static str> {
    if seconds > u32::MAX as u64 || query_digest.len() != 32 {
        return Err(SIGN_ERROR);
    }
    let mut value: u32 = 0x20230928;
    let sec = (seconds as u32).to_le_bytes();
    let parts: [&[u8]; 3] = [query_digest, body_digest, &sec];
    for part in parts {
        for (index, &byte) in part.iter().enumerate() {
            if index % 2 == 1 {
                value = !(value ^ (value >> 7) ^ ((value << 12) | byte as u32));
            } else {
                value = value ^ (value >> 4) ^ (value << 6) ^ byte as u32;
            }
        }
    }
    Ok(value)
}

fn checksum(value: &[u8]) -> u32 {
    let mut result: u32 = 0x20220420;
    for (index, &byte) in value[..value.len().min(12)].iter().enumerate() {
        if index % 2 == 1 {
            result = result ^ (result >> 5) ^ (!((result << 11) | byte as u32));
        } else {
            result = result ^ (result >> 3) ^ (result << 7) ^ byte as u32;
        }
    }
    ((result | 4) ^ 0x01000000) as u32
}

pub(crate) fn digest_branch_two(query_digest: &[u8], body_digest: &[u8], seconds: u64) -> Result<[u8; 20], &'static str> {
    let choice = selector(query_digest, body_digest, seconds)?;
    if (choice & 15) % 3 != 2 {
        return Err(SIGN_ERROR);
    }
    let variant = (((choice & 13) * 86) >> 8) as usize;
    const BIAS: [u32; 5] = [0x8980f29b, 0xeb549c7f, 0xb08726db, 0xd40cb5e6, 0xe8f559e4];
    let bias = *BIAS.get(variant).ok_or(SIGN_ERROR)?;
    let seed = (seconds as u32).wrapping_add(bias);
    let shift = (seed.wrapping_add(5) & 7) as u32;
    let suffix_const = [0x84u8, 0x96, 0x77, 0x9d, 0xd4, 0x15, 0x0b, 0xf8];
    let mut suffix = [0u8; 8];
    for (i, &v) in suffix_const.iter().enumerate() {
        suffix[i] = (((v as u16) >> shift) | ((v as u16) << (8 - shift))) as u8 & 255;
    }
    let mut message = Vec::with_capacity(64);
    message.extend_from_slice(query_digest);
    message.extend_from_slice(body_digest);
    message.extend_from_slice(&(seconds as u32).to_le_bytes());
    message.extend_from_slice(&suffix);
    message.extend_from_slice(&416u32.to_le_bytes());
    if message.len() != 64 {
        return Err(SIGN_ERROR);
    }
    let mut words = [0u32; 16];
    for (i, w) in words.iter_mut().enumerate() {
        *w = u32::from_le_bytes(message[i * 4..i * 4 + 4].try_into().unwrap());
    }
    let ivs = [0x79e0f2fbu32, 0xc8b52570, 0xebc2f8cd, 0x7c104d93];
    let fin = [0x19be4866u32, 0xe85986b4, 0xe19b326e, 0x71d1d7d4];
    let neg_seed = -(seed as i64);
    let iv: [u32; 4] = std::array::from_fn(|i| rotate32(ivs[i], neg_seed));
    let finish: [u32; 4] = std::array::from_fn(|i| rotate32(fin[i], -(((seed.wrapping_add(6)) & 255) as i64)));
    let [mut a, mut b, mut c, mut d] = iv;
    let schedule = &DIGEST_INDICES[variant * 64..variant * 64 + 64];
    let shifts: [[u32; 4]; 4] = [[7, 12, 17, 22], [5, 9, 14, 20], [4, 11, 16, 23], [6, 10, 15, 21]];
    for step in 0..64usize {
        let phase = step / 16;
        let f = match phase {
            0 => (b & c) | ((!b) & d),
            1 => (b & d) | (c & !d),
            2 => b ^ c ^ d,
            _ => c ^ (b | !d),
        };
        let constant = rotate32(DIGEST_ROUND_CONSTANTS[step], -(((seed.wrapping_add(1)) & 255) as i64));
        let sum = a.wrapping_add(f).wrapping_add(words[schedule[step] as usize]).wrapping_add(constant);
        let rotated = rotate32(sum, shifts[phase][step % 4] as i64);
        let result = b.wrapping_add(rotated);
        let (na, nd, nc, nb) = (d, c, b, result);
        a = na;
        d = nd;
        c = nc;
        b = nb;
    }
    let vals = [a, b, c, d];
    let mut final_block = [0u8; 16];
    for i in 0..4 {
        let v = (vals[i].wrapping_add(iv[i])) ^ finish[i];
        final_block[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    let mut out = [0u8; 20];
    out[..16].copy_from_slice(&final_block);
    out[16..].copy_from_slice(&checksum(&final_block).to_le_bytes());
    Ok(out)
}

// ---------------------------------------------------------------------------
// Medusa protobuf 证明消息
// ---------------------------------------------------------------------------

fn pb_varint(out: &mut Vec<u8>, mut value: u64) {
    while value > 127 {
        out.push(((value & 127) as u8) | 128);
        value >>= 7;
    }
    out.push(value as u8);
}

fn pb_uint(out: &mut Vec<u8>, field: u64, value: u64) {
    pb_varint(out, field << 3);
    pb_varint(out, value);
}

fn pb_float(out: &mut Vec<u8>, field: u64, value: f32) {
    pb_varint(out, (field << 3) | 5);
    out.extend_from_slice(&value.to_le_bytes());
}

fn pb_bytes(out: &mut Vec<u8>, field: u64, value: &[u8]) {
    if value.is_empty() {
        return;
    }
    pb_varint(out, (field << 3) | 2);
    pb_varint(out, value.len() as u64);
    out.extend_from_slice(value);
}

fn device_proof(device_id: &str) -> Vec<u8> {
    let mut out = Vec::new();
    pb_uint(&mut out, 1, 2);
    pb_uint(&mut out, 2, 4);
    pb_bytes(&mut out, 3, b"8662");
    pb_bytes(&mut out, 4, device_id.as_bytes());
    pb_bytes(&mut out, 5, b"Ai6svO3PyrwDOUSmO6ZcResxu");
    pb_bytes(&mut out, 6, b"!noperm!");
    pb_uint(&mut out, 7, 1777775);
    pb_uint(&mut out, 8, 1777775);
    pb_uint(&mut out, 9, 6);
    pb_uint(&mut out, 10, 1777775);
    pb_bytes(&mut out, 11, b"!notset!");
    pb_bytes(&mut out, 12, b"Asia/Shanghai,8");
    pb_bytes(&mut out, 13, b"zh_CN");
    pb_uint(&mut out, 14, 8);
    pb_float(&mut out, 16, 255.24993896484375);
    pb_float(&mut out, 17, 35.58599090576172);
    pb_float(&mut out, 18, 3.467449188232422);
    pb_float(&mut out, 19, 3.467449188232422);
    pb_float(&mut out, 20, 255.1754913330078);
    pb_float(&mut out, 21, 42.17544174194336);
    pb_bytes(&mut out, 22, b"16");
    pb_uint(&mut out, 23, 82);
    pb_uint(&mut out, 24, 72);
    pb_uint(&mut out, 25, 3456776033270);
    pb_uint(&mut out, 26, 3456776033270);
    pb_uint(&mut out, 27, 3456776033270);
    pb_uint(&mut out, 28, 3456776033274);
    pb_uint(&mut out, 29, 1);
    pb_bytes(&mut out, 30, b"25053RT47C");
    pb_bytes(&mut out, 31, b"Redmi");
    pb_bytes(&mut out, 32, b"25053RT47C");
    pb_bytes(&mut out, 33, b"25053RT47C");
    pb_bytes(&mut out, 34, b"Xiaomi");
    pb_bytes(&mut out, 35, b"Redmi");
    pb_bytes(&mut out, 36, b"Redmi");
    pb_uint(&mut out, 38, 62);
    out
}

fn valid_version_name(v: &str) -> bool {
    let parts: Vec<&str> = v.split('.').collect();
    if parts.len() != 3 && parts.len() != 4 {
        return false;
    }
    parts.iter().all(|p| !p.is_empty() && p.len() <= 3 && p.bytes().all(|b| b.is_ascii_digit()))
}

struct ProofInput<'a> {
    query: &'a [u8],
    body_digest: &'a [u8; 16],
    seconds: u32,
    device_id: &'a str,
    nonce: u32,
    proof: &'a [u8],
    version_name: &'a str,
}

fn proof_message(p: &ProofInput<'_>) -> Result<Vec<u8>, &'static str> {
    if !valid_version_name(p.version_name) {
        return Err(SIGN_ERROR);
    }
    let digest = sm3_bytes(p.query);
    let mut sdk = Vec::new();
    pb_uint(&mut sdk, 1, 202);
    pb_uint(&mut sdk, 2, 292662798);
    pb_uint(&mut sdk, 3, 292662792);
    pb_uint(&mut sdk, 5, 14);
    pb_bytes(&mut sdk, 6, b"v04.06.04.03-bugfix");
    pb_uint(&mut sdk, 7, 20004);
    let dev = device_proof(p.device_id);
    pb_bytes(&mut sdk, 12, &dev);
    let mut nested13 = Vec::new();
    pb_uint(&mut nested13, 1, (p.seconds as u64) * 2);
    pb_uint(&mut nested13, 2, 3);
    pb_uint(&mut nested13, 4, 400);
    pb_bytes(&mut sdk, 13, &nested13);
    pb_bytes(&mut sdk, 14, p.version_name.as_bytes());

    let mut nested15 = Vec::new();
    pb_uint(&mut nested15, 1, 222);
    pb_uint(&mut nested15, 2, 20);
    pb_uint(&mut nested15, 3, 1388734);
    pb_uint(&mut nested15, 5, 1173904398);

    let mut sm3_tail = Vec::with_capacity(p.query.len() + 16 + 4);
    sm3_tail.extend_from_slice(p.query);
    sm3_tail.extend_from_slice(p.body_digest);
    sm3_tail.extend_from_slice(b"none");
    let tail_digest = sm3_bytes(&sm3_tail);

    let flags = r#"{"cmr":16777216,"cmr2":16777216,"un_h":1879194040,"vpn":0,"kd":0,"fkd":3672518972,"pd":-1872573247,"dyn":"","do":0,"tk":true}"#;

    let mut out = Vec::new();
    pb_bytes(&mut out, 1, &hex::decode("f7e85ffad7d7dc3bd62ac87057cf6118").unwrap());
    pb_uint(&mut out, 2, 6);
    pb_uint(&mut out, 3, (p.nonce as u64) * 2);
    pb_bytes(&mut out, 4, b"8662");
    pb_bytes(&mut out, 5, p.device_id.as_bytes());
    pb_bytes(&mut out, 6, b"1588093228");
    pb_bytes(&mut out, 7, p.version_name.as_bytes());
    pb_bytes(&mut out, 8, b"v04.06.04-ml-android");
    pb_uint(&mut out, 9, 135006208);
    pb_bytes(&mut out, 10, &PREFIX);
    pb_uint(&mut out, 12, (p.seconds as u64) * 2);
    pb_bytes(&mut out, 13, p.proof);
    pb_bytes(&mut out, 14, &digest[..6]);
    pb_bytes(&mut out, 15, &nested15);
    pb_bytes(&mut out, 16, b"AXYQOS6n2m60x1fVZHIrH3iol");
    pb_uint(&mut out, 17, (p.seconds as u64) * 2);
    pb_bytes(&mut out, 19, &tail_digest);
    pb_bytes(&mut out, 20, b"none");
    pb_uint(&mut out, 21, 624);
    pb_bytes(&mut out, 23, &sdk);
    pb_bytes(&mut out, 24, flags.as_bytes());
    Ok(out)
}

// ---------------------------------------------------------------------------
// Medusa 扰码、分组密码与信封
// ---------------------------------------------------------------------------

fn rotl8(value: u8, bits: u32) -> u8 {
    let v = value as u32 & 255;
    let b = bits % 8;
    if b == 0 { v as u8 } else { (((v << b) | (v >> (8 - b))) & 255) as u8 }
}

fn twice(value: u8) -> u8 {
    let v = value as u32;
    (((v << 1) ^ if v & 128 != 0 { 0x11b } else { 0 }) & 255) as u8
}

pub(crate) fn derive_scramble_key(seed: &[u8; 32], nonce: u32) -> ([u8; 32], [u8; 4]) {
    let mut msg = Vec::with_capacity(68);
    msg.extend_from_slice(seed);
    msg.extend_from_slice(&nonce.to_le_bytes());
    msg.extend_from_slice(seed);
    let digest = sm3_bytes(&msg);
    let byte = ((nonce >> 16) & 255) as u32;
    let value = (((nonce >> 5) & 0x7f800) | (nonce >> 24)) ^ (byte >> 5) ^ byte;
    let mask = !value;
    (digest, mask.to_le_bytes())
}

pub(crate) fn scramble(payload: &[u8], key: &[u8; 32]) -> Result<Vec<u8>, &'static str> {
    if payload.len() < 4 {
        return Err(SIGN_ERROR);
    }
    let mut transformed = Vec::with_capacity(payload.len());
    for (index, &value) in payload.iter().enumerate() {
        let base = (index % 8) * 4;
        let a = key[base];
        let b = key[base + 1];
        let r4 = rotl8(value, 4);
        let sum = ((r4 as u16 + a as u16) & 0xff) as u8;
        let x = (!sum) ^ b;
        let middle = rotl8(x, 3);
        let mixed = middle.wrapping_add(b) ^ a;
        transformed.push(!mixed);
    }
    let mut out: Vec<u8> = transformed.into_iter().rev().collect();
    let len = out.len();
    let original_first = out[0];
    let edge = out[len - 1] ^ out[len - 2];
    out[0] = out[0].wrapping_add(!edge);
    out[1] = out[1].wrapping_add(out[len - 1] ^ out[0] ^ 0xfe);
    let adjusted = edge.wrapping_sub(original_first) ^ rotl8(out[1], 3) ^ 2;
    out[2] = out[2].wrapping_add(adjusted);
    for index in 3..len - 1 {
        let term = out[index - 2] ^ rotl8(out[index - 1], 3) ^ (index as u8);
        out[index] = out[index].wrapping_add(!term);
    }
    out[len - 1] ^= out[len - 2];
    let tail_sum: u32 = out[1..].iter().map(|&b| b as u32).sum();
    let first = ((out[0] ^ out[1]) as u32).wrapping_add(tail_sum) & 255;
    out[0] = first as u8;
    Ok(out)
}

struct Cipher {
    box_table: [u8; 256],
    rows: [usize; 4],
    shift: [usize; 16],
    keys: [[u8; 16]; 3],
}

impl Cipher {
    fn new(key: &[u8; 16], seconds: u32) -> Self {
        let variant = (seconds % 4) as usize;
        let box_table = BOXES[variant];
        let rows = ROWS[variant];
        let shift = SHIFT[variant];
        let constant = CIPHER_CONSTANTS[variant];
        let cb = constant.to_le_bytes();
        let mut initial = [0u8; 16];
        for i in 0..16 {
            initial[i] = key[i] ^ cb[i % 4];
        }
        let mut words: Vec<[u8; 4]> = initial.chunks_exact(4).map(|c| [c[0], c[1], c[2], c[3]]).collect();
        for i in 4..12usize {
            let mut word = *words.last().unwrap();
            if i % 4 == 0 {
                word = [box_table[word[1] as usize], box_table[word[2] as usize], box_table[word[3] as usize], box_table[word[0] as usize]];
                word[0] ^= ((constant >> ((2 * i) & 24)) & 255) as u8;
            }
            let prev = words[i - 4];
            let mut next = [0u8; 4];
            for j in 0..4 {
                next[j] = prev[j] ^ word[j];
            }
            words.push(next);
        }
        let mut keys = [[0u8; 16]; 3];
        for k in 0..3 {
            for w in 0..4 {
                keys[k][w * 4..w * 4 + 4].copy_from_slice(&words[k * 4 + w]);
            }
        }
        Self { box_table, rows, shift, keys }
    }

    fn add_key(&self, state: &[u8; 16], key: &[u8; 16]) -> [u8; 16] {
        let mut out = [0u8; 16];
        for row in 0..4 {
            for col in 0..4 {
                out[row * 4 + col] = state[row * 4 + col] ^ key[row * 4 + self.rows[col]];
            }
        }
        out
    }

    fn block(&self, block: &[u8; 16]) -> [u8; 16] {
        let mut state = self.add_key(block, &self.keys[0]);
        for step in 1..=2usize {
            let mut sub = [0u8; 16];
            for i in 0..16 {
                sub[i] = self.box_table[state[i] as usize];
            }
            let mut reordered = [0u8; 16];
            for r in 0..4 {
                let src = self.rows[r] * 4;
                reordered[r * 4..r * 4 + 4].copy_from_slice(&sub[src..src + 4]);
            }
            let mut st = [0u8; 16];
            for i in 0..16 {
                st[i] = reordered[self.shift[i]];
            }
            if step == 1 {
                let mut perm = [0u8; 16];
                for row in 0..4 {
                    for col in 0..4 {
                        perm[row * 4 + col] = st[row * 4 + self.rows[col]];
                    }
                }
                let mut output = [0u8; 16];
                for col in 0..4 {
                    let column = [perm[col], perm[4 + col], perm[8 + col], perm[12 + col]];
                    let total = column[0] ^ column[1] ^ column[2] ^ column[3];
                    for row in 0..4 {
                        output[row * 4 + col] = column[row] ^ total ^ twice(column[row] ^ column[(row + 1) % 4]);
                    }
                }
                st = output;
            }
            state = self.add_key(&st, &self.keys[step]);
        }
        let mut out = [0u8; 16];
        for i in 0..16 {
            out[i] = state[i] ^ self.keys[1][i];
        }
        out
    }

    fn wrap(&self, payload: &[u8], iv: &[u8; 16]) -> Result<Vec<u8>, &'static str> {
        if payload.len() < 248 {
            return Err(SIGN_ERROR);
        }
        let source_bits = [5usize, 6, 2, 4, 3, 1, 0, 7];
        let packed_bits = [1usize, 6, 0, 7, 2, 4, 5, 3];
        let mut sampled = [0u8; 32];
        for group in 0..31 {
            let mut byte = 0u8;
            for j in 0..8 {
                let bit = (payload[group * 8 + j] >> source_bits[j]) & 1;
                byte |= bit << packed_bits[j];
            }
            sampled[group] = byte;
        }
        sampled[31] = 1;
        let mut previous = *iv;
        let mut encrypted = Vec::with_capacity(32);
        for index in [0usize, 16] {
            let mut x = [0u8; 16];
            for i in 0..16 {
                x[i] = sampled[index + i] ^ previous[i];
            }
            previous = self.block(&x);
            encrypted.extend_from_slice(&previous);
        }
        let mut out = payload.to_vec();
        for group in 0..31 {
            for j in 0..8 {
                let bit = source_bits[j];
                let value = ((encrypted[group] >> packed_bits[j]) & 1) << bit;
                out[group * 8 + j] = (out[group * 8 + j] & !(1u8 << bit)) | value;
            }
        }
        let mut result = Vec::with_capacity(1 + out.len());
        result.push(encrypted[31]);
        result.extend_from_slice(&out);
        Ok(result)
    }
}

fn envelope(proto: &[u8], query_digest: &[u8; 32], body_proof: &[u8; 20], seconds: u32, key_nonce: u32, frame_nonce: u32) -> Result<String, &'static str> {
    let (key, mask) = derive_scramble_key(&SEED, key_nonce);
    let mut scrambled = Vec::with_capacity(8 + proto.len());
    scrambled.extend_from_slice(&PREFIX);
    scrambled.extend_from_slice(&scramble(proto, &key)?);
    let mut mixed: Vec<u8> = scrambled.into_iter().rev().collect();
    for (index, value) in mixed.iter_mut().enumerate() {
        let mask_index = (!index) & 3;
        *value ^= mask[mask_index];
    }
    let flags: u32 = 0x18000001 | (((query_digest[0] & 63) as u32) << 14) | (((body_proof[0] & 63) as u32) << 8);
    let mut payload = Vec::with_capacity(19 + proto.len());
    payload.push(0x35);
    payload.extend_from_slice(&frame_nonce.to_le_bytes());
    payload.extend_from_slice(&flags.to_le_bytes());
    payload.extend_from_slice(&mixed);
    payload.extend_from_slice(&((key_nonce >> 16) as u16).to_le_bytes());
    let cipher = Cipher::new(&KEY, seconds);
    let wrapped = cipher.wrap(&payload, &IV)?;
    let sec_bytes = seconds.to_le_bytes();
    let mut header = VERSION;
    for i in 0..20 {
        header[i] ^= sec_bytes[i % 4];
    }
    let mut out = Vec::with_capacity(20 + 2 + 2 + wrapped.len());
    out.extend_from_slice(&header);
    out.extend_from_slice(&((key_nonce & 0xffff) as u16).to_le_bytes());
    out.extend_from_slice(&[0x00, 0x01]);
    out.extend_from_slice(&wrapped);
    Ok(B64.encode(out))
}

/// 固定 nonce 的 Medusa 签名（测试/复现）。
pub(crate) fn medusa_with_nonces(
    query: &[u8],
    body: &[u8],
    seconds: u64,
    device_id: &str,
    nonces: [u32; 3],
    version_name: &str,
) -> Result<String, &'static str> {
    if seconds > u32::MAX as u64 {
        return Err(SIGN_ERROR);
    }
    let seconds = seconds as u32;
    let digest = sm3_bytes(query);
    let body_digest = if body.is_empty() { [0u8; 16] } else { md5_bytes(body) };
    let proof = digest_branch_two(&digest, &body_digest, seconds as u64)?;
    let input = ProofInput {
        query,
        body_digest: &body_digest,
        seconds,
        device_id,
        nonce: nonces[0],
        proof: &proof,
        version_name,
    };
    let message = proof_message(&input)?;
    envelope(&message, &digest, &proof, seconds, nonces[1], nonces[2])
}

/// 生成 X-Medusa 头（随机 nonces）。
pub fn medusa(query: &[u8], body: &[u8], seconds: u64, device_id: &str) -> Result<String, &'static str> {
    let mut rng = OsRng;
    let mut b = [0u8; 12];
    rng.fill_bytes(&mut b);
    let nonces = [
        u32::from_le_bytes(b[0..4].try_into().unwrap()),
        u32::from_le_bytes(b[4..8].try_into().unwrap()),
        u32::from_le_bytes(b[8..12].try_into().unwrap()),
    ];
    medusa_with_nonces(query, body, seconds, device_id, nonces, "7.3.9.32")
}

// ---------------------------------------------------------------------------
// 账号请求序列化与签名
// ---------------------------------------------------------------------------

pub const ORIGIN: &str = "https://api5-normal-sinfonlineb.fqnovel.com";
pub const HOST: &str = "api5-normal-sinfonlineb.fqnovel.com";
pub const SEND_PATH: &str = "/passport/mobile/send_code/v1/";
pub const LOGIN_PATH: &str = "/passport/mobile/sms_login/";
pub const VERIFY_PATH: &str = "/passport/upsms/verify/";
pub const USER_PATH: &str = "/reading/user/info/v1/";

pub(crate) const ACCOUNT_FIELDS: &[&str] = &[
    "iid", "device_id", "ac", "channel", "aid", "app_name", "version_code", "version_name",
    "device_platform", "os", "ssmix", "device_type", "device_brand", "language", "os_api", "os_version",
    "manifest_version_code", "resolution", "dpi", "update_version_code", "host_abi", "dragon_device_type",
    "pv_player", "compliance_status", "need_personal_recommend", "player_so_load", "is_android_pad_screen",
    "rom_version", "cdid",
];

fn sdk_query() -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    m.insert("passport-sdk-version".into(), "5051452".into());
    m.insert("use_new_token_expire_rule".into(), "true".into());
    m.insert("cronet_version".into(), "8d40f833_2026-03-03".into());
    m.insert("ttnet_version".into(), "4.2.243.31-douyin".into());
    m.insert("use_store_region_cookie".into(), "1".into());
    m
}

pub(crate) fn account_defaults() -> [(&'static str, &'static str); 4] {
    [
        ("dragon_device_type", "phone"),
        ("compliance_status", "0"),
        ("player_so_load", "1"),
        ("is_android_pad_screen", "0"),
    ]
}

/// 账号设备上下文（参数、设备 token、cookie 与 UA）。
#[derive(Clone)]
pub struct DeviceContext {
    pub params: BTreeMap<String, String>,
    pub device_token: String,
    pub cookies: Vec<(String, String)>,
    pub user_agent: String,
}

impl std::fmt::Debug for DeviceContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceContext")
            .field("params", &format_args!("<{} 项>", self.params.len()))
            .field("device_token", &"<已隐藏>")
            .field("cookies", &format_args!("<{} 项已隐藏>", self.cookies.len()))
            .field("user_agent", &self.user_agent)
            .finish()
    }
}

fn cookie_value<'a>(cookies: &'a [(String, String)], name: &str) -> Option<&'a str> {
    cookies.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
}

fn valid_region(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() < 2 || !bytes[0].is_ascii_lowercase() || !bytes[1].is_ascii_lowercase() {
        return false;
    }
    if bytes.len() == 2 {
        return true;
    }
    let rest = &bytes[2..];
    if rest[0] != b'-' || rest.len() < 2 || rest.len() > 11 {
        return false;
    }
    rest[1..].iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

pub(crate) fn region_headers(cookies: &[(String, String)]) -> Vec<(&'static str, String)> {
    let Some(region) = cookie_value(cookies, "store-region") else {
        return Vec::new();
    };
    if !valid_region(region) {
        return Vec::new();
    }
    let mut out = vec![("X-TT-Store-Region", region.to_string())];
    if let Some(src) = cookie_value(cookies, "store-region-src") {
        if src == "did" || src == "uid" {
            out.push(("X-TT-Store-Region-Src", src.to_string()));
        }
    }
    out
}

pub(crate) fn account_payload(
    context: &DeviceContext,
    path: &str,
    form: &BTreeMap<String, String>,
    session: Option<&BTreeMap<String, String>>,
    ticket: u64,
) -> (BTreeMap<String, String>, Vec<u8>) {
    let mut app = BTreeMap::new();
    for (k, v) in &context.params {
        if ACCOUNT_FIELDS.contains(&k.as_str()) {
            app.insert(k.clone(), v.clone());
        }
    }
    for (k, v) in account_defaults() {
        app.entry(k.to_string()).or_insert_with(|| v.to_string());
    }
    if let Some(vc) = app.get("version_code").cloned() {
        app.entry("pv_player".to_string()).or_insert(vc);
    }
    app.insert("_rticket".to_string(), ticket.to_string());
    let mut query = app.clone();
    for (k, v) in sdk_query() {
        query.insert(k, v);
    }
    let fields = if path == SEND_PATH || path == LOGIN_PATH {
        let mut f = app;
        if let Some(s) = session {
            for (k, v) in s {
                f.insert(k.clone(), v.clone());
            }
        }
        for (k, v) in form {
            f.insert(k.clone(), v.clone());
        }
        f
    } else {
        form.clone()
    };
    let body = urlencode_sorted(&fields).into_bytes();
    (query, body)
}

/// 一次已签名请求的完整线数据。
pub struct SignedRequest {
    pub url: String,
    pub body: Vec<u8>,
    pub headers: BTreeMap<String, String>,
}

/// 按旧协议生成签名请求（`nonces` 为 `None` 时随机；测试可注入固定值）。
pub(crate) fn signed_request(
    context: &DeviceContext,
    path: &str,
    form: Option<&BTreeMap<String, String>>,
    extra: Option<&BTreeMap<String, String>>,
    now_ms: u64,
    session: Option<&BTreeMap<String, String>>,
    nonces: Option<&SignNonces>,
) -> Result<SignedRequest, &'static str> {
    let allowed = matches!(path, SEND_PATH | LOGIN_PATH | VERIFY_PATH | USER_PATH);
    if !allowed {
        return Err("不支持的账号操作");
    }
    let passport = matches!(path, SEND_PATH | LOGIN_PATH | VERIFY_PATH);
    if passport != form.is_some() {
        return Err("账号请求方式无效");
    }
    let mut params: BTreeMap<String, String> = context.params.clone();
    params.remove("tt_data");
    if passport && extra.map(|e| !e.is_empty()).unwrap_or(false) {
        return Err("账号登录不接受额外查询参数");
    }
    if let Some(e) = extra {
        for (k, v) in e {
            params.insert(k.clone(), v.clone());
        }
    }
    let ms = now_ms;
    let seconds = ms / 1000;
    if seconds > u32::MAX as u64 {
        return Err(SIGN_ERROR);
    }
    params.insert("ts".to_string(), seconds.to_string());
    let mut body: Vec<u8> = match form {
        Some(f) => urlencode_sorted(f).into_bytes(),
        None => Vec::new(),
    };
    let final_params: BTreeMap<String, String>;
    let mut final_query = String::new();
    let form_ref = form;
    let mut found = false;
    for offset in 0..256u64 {
        if passport {
            let (q, b) = account_payload(context, path, form_ref.unwrap(), session, ms + offset);
            params = q;
            body = b;
        } else {
            params.insert("_rticket".to_string(), (ms + offset).to_string());
        }
        let bd = if body.is_empty() { [0u8; 16] } else { md5_bytes(&body) };
        let query_string = urlencode_sorted(&params);
        let qd = sm3_bytes(query_string.as_bytes());
        let sel = selector(&qd, &bd, seconds)?;
        if (sel & 15) % 3 == 2 {
            final_query = query_string;
            found = true;
            break;
        }
    }
    if !found {
        return Err(SIGN_ERROR);
    }
    final_params = params;
    let generated;
    let n = match nonces {
        Some(n) => n,
        None => {
            generated = SignNonces::random();
            &generated
        }
    };
    let query_bytes = final_query.as_bytes();
    let mut headers = BTreeMap::new();
    headers.insert("X-Gorgon".to_string(), gorgon_with_nonce(query_bytes, &body, seconds, n.gorgon_nonce)?);
    headers.insert("X-Helios".to_string(), helios_with_nonce(seconds, n.helios_nonce)?);
    headers.insert("X-Khronos".to_string(), seconds.to_string());
    headers.insert("X-Argus".to_string(), B64.encode((seconds as u32).to_le_bytes()));
    headers.insert("X-Ladon".to_string(), B64.encode((seconds as u32).to_be_bytes()));
    if !body.is_empty() {
        headers.insert("X-SS-STUB".to_string(), md5_hex_upper(&body));
    }
    let device_id = final_params.get("device_id").cloned().ok_or("账号设备配置不匹配")?;
    headers.insert(
        "X-Medusa".to_string(),
        medusa_with_nonces(query_bytes, &body, seconds, &device_id, n.medusa_nonces, "7.3.9.32")?,
    );
    let rticket = final_params.get("_rticket").cloned().unwrap_or_else(|| ms.to_string());
    headers.insert("User-Agent".to_string(), context.user_agent.clone());
    headers.insert("Accept".to_string(), "application/json; charset=utf-8,application/x-protobuf".to_string());
    headers.insert("Accept-Encoding".to_string(), "gzip".to_string());
    headers.insert("Content-Type".to_string(), "application/x-www-form-urlencoded; charset=UTF-8".to_string());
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
    for (k, v) in region_headers(&context.cookies) {
        headers.insert(k.to_string(), v);
    }
    Ok(SignedRequest { url: format!("{ORIGIN}{path}?{final_query}"), body, headers })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn vectors() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/m5_vectors.json")).unwrap()
    }

    fn hexd(v: &Value) -> Vec<u8> {
        hex::decode(v.as_str().unwrap()).unwrap()
    }

    fn map_from_json(v: &Value) -> BTreeMap<String, String> {
        v.as_object()
            .unwrap()
            .iter()
            .map(|(k, val)| (k.clone(), val.as_str().unwrap().to_string()))
            .collect()
    }

    fn context_from_fixture(v: &Value) -> DeviceContext {
        let c = &v["context"];
        let params = c["params"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, val)| (k.clone(), val.as_str().unwrap().to_string()))
            .collect();
        let cookies = c["cookies"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, val)| (k.clone(), val.as_str().unwrap().to_string()))
            .collect();
        DeviceContext {
            params,
            device_token: c["device_token"].as_str().unwrap().to_string(),
            cookies,
            user_agent: c["user_agent"].as_str().unwrap().to_string(),
        }
    }

    #[test]
    fn urlencode_matches_python() {
        let v = vectors();
        for case in v["urlencode"].as_array().unwrap() {
            if let Some(input) = case.get("input") {
                assert_eq!(quote_plus(input.as_str().unwrap()), case["quote_plus"].as_str().unwrap());
            }
        }
        let mut m = BTreeMap::new();
        m.insert("b".to_string(), "2".to_string());
        m.insert("a".to_string(), "x y".to_string());
        m.insert("c".to_string(), "*~".to_string());
        assert_eq!(urlencode_sorted(&m), v["urlencode"][6]["sorted_map"].as_str().unwrap());
    }

    #[test]
    fn gorgon_matches_reference() {
        let v = vectors();
        for case in v["gorgon"].as_array().unwrap() {
            let q = hexd(&case["query"]);
            let b = hexd(&case["body"]);
            let got = gorgon_with_nonce(&q, &b, case["seconds"].as_u64().unwrap(), case["nonce"].as_u64().unwrap() as u16)
                .unwrap();
            assert_eq!(got, case["expected"].as_str().unwrap());
        }
    }

    #[test]
    fn helios_matches_reference() {
        let v = vectors();
        for case in v["helios"].as_array().unwrap() {
            let mut nonce = [0u8; 4];
            nonce.copy_from_slice(&hexd(&case["nonce4"]));
            let got = helios_with_nonce(case["seconds"].as_u64().unwrap(), nonce).unwrap();
            assert_eq!(got, case["expected"].as_str().unwrap());
        }
    }

    #[test]
    fn medusa_digest_matches_reference() {
        let v = vectors();
        for case in v["medusa_digest"].as_array().unwrap() {
            let qd = hexd(&case["query_digest"]);
            let bd = hexd(&case["body_digest"]);
            let sec = case["seconds"].as_u64().unwrap();
            assert_eq!(selector(&qd, &bd, sec).unwrap() as u64, case["selector"].as_u64().unwrap());
            let proof = digest_branch_two(&qd, &bd, sec).unwrap();
            assert_eq!(hex::encode(proof), case["proof"].as_str().unwrap());
        }
    }

    #[test]
    fn scramble_and_cipher_match_reference() {
        let v = vectors();
        for case in v["derive_key"].as_array().unwrap() {
            let (key, mask) = derive_scramble_key(&SEED, case["nonce"].as_u64().unwrap() as u32);
            assert_eq!(hex::encode(key), case["key"].as_str().unwrap());
            assert_eq!(hex::encode(mask), case["mask"].as_str().unwrap());
        }
        for case in v["scramble"].as_array().unwrap() {
            let payload = hexd(&case["payload"]);
            let kb = hexd(&case["key"]);
            let mut key = [0u8; 32];
            key.copy_from_slice(&kb);
            let got = scramble(&payload, &key).unwrap();
            assert_eq!(hex::encode(got), case["expected"].as_str().unwrap());
        }
        for case in v["cipher_block"].as_array().unwrap() {
            let cipher = Cipher::new(&KEY, case["seconds"].as_u64().unwrap() as u32);
            let b = hexd(&case["block"]);
            let mut block = [0u8; 16];
            block.copy_from_slice(&b);
            assert_eq!(hex::encode(cipher.block(&block)), case["expected"].as_str().unwrap());
        }
    }

    #[test]
    fn medusa_envelope_matches_reference() {
        let v = vectors();
        for case in v["medusa"].as_array().unwrap() {
            let q = hexd(&case["query"]);
            let b = hexd(&case["body"]);
            let sec = case["seconds"].as_u64().unwrap();
            let nonces = case["nonces"].as_array().unwrap();
            let got = medusa_with_nonces(
                &q,
                &b,
                sec,
                case["device_id"].as_str().unwrap(),
                [
                    nonces[0].as_u64().unwrap() as u32,
                    nonces[1].as_u64().unwrap() as u32,
                    nonces[2].as_u64().unwrap() as u32,
                ],
                "7.3.9.32",
            )
            .unwrap();
            assert_eq!(got, case["expected"].as_str().unwrap());
        }
    }

    #[test]
    fn payload_matches_reference() {
        let v = vectors();
        let ctx = context_from_fixture(&v);
        for case in v["payload"].as_array().unwrap() {
            let form = map_from_json(&case["form"]);
            let session = map_from_json(&case["session"]);
            let (q, body) = account_payload(
                &ctx,
                case["path"].as_str().unwrap(),
                &form,
                Some(&session),
                case["ticket"].as_u64().unwrap(),
            );
            let q_json = case["query"].as_object().unwrap();
            assert_eq!(q.len(), q_json.len());
            for (k, val) in q_json {
                assert_eq!(q.get(k).map(String::as_str), Some(val.as_str().unwrap()), "key={k}");
            }
            assert_eq!(hex::encode(body), case["body"].as_str().unwrap());
        }
    }

    #[test]
    fn signed_request_matches_reference() {
        let v = vectors();
        let ctx = context_from_fixture(&v);
        let session = map_from_json(&v["session"]);
        let nonces = SignNonces {
            gorgon_nonce: 0x1234,
            helios_nonce: [0, 1, 2, 3],
            medusa_nonces: [0x11223344; 3],
            trace_a: [0xab; 16],
            trace_b: [0xab; 8],
        };
        for case in v["signed"].as_array().unwrap() {
            let path = case["path"].as_str().unwrap();
            let form = if case["form"].is_null() { None } else { Some(map_from_json(&case["form"])) };
            let extra = if case["extra"].is_null() { None } else { Some(map_from_json(&case["extra"])) };
            let sess = if path.starts_with("/passport/") { Some(&session) } else { None };
            let got = signed_request(&ctx, path, form.as_ref(), extra.as_ref(), 1735686794000, sess, Some(&nonces)).unwrap();
            assert_eq!(got.url, case["url"].as_str().unwrap(), "path={path}");
            assert_eq!(hex::encode(&got.body), case["body"].as_str().unwrap(), "path={path}");
            let expected_headers = case["headers"].as_object().unwrap();
            assert_eq!(got.headers.len(), expected_headers.len(), "path={path}");
            for (k, val) in expected_headers {
                assert_eq!(
                    got.headers.get(k).map(String::as_str),
                    Some(val.as_str().unwrap()),
                    "path={path} header={k}"
                );
            }
        }
    }
}
