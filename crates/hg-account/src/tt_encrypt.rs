//! TTEncrypt 线格式（独立纯 Rust 实现，行为对照旧 `vendor/TTEncrypt.py`）。
//!
//! 结构：
//! - 明文先 gzip(level 9, mtime=0)，再覆盖前 10 字节固定头 `[31,139,8,0,0,0,0,0,0,0]`；
//! - 摘要函数为“SHA-512 压缩函数 + 参考实现的填充规则”（长度 `% 128 >= 111` 时保留原实现的
//!   特殊填充，以便与服务端/旧版逐字节一致）；
//! - 32 字节随机 key seed：`d1 = digest(key_seed)`，`d2 = digest(d1 || ord_list)`，
//!   `key = d2[0..16]`，`iv = d2[16..32]`；
//! - 明文块 = `digest(gzip) (64B) || gzip`，按 `16 - len % 16` 填充（1..=16 字节）；
//! - AES-128-CBC(key, iv) 加密，输出 `[0x74,0x63,0x05,0x10,0,0] || key_seed || ciphertext`。
//!
//! 解密兼容参考实现的等价流程：以同一 key/iv 做 CBC 解密，去掉末字节指示的填充，丢弃前 64 字节
//! 摘要后 gzip 解压。

use aes::cipher::{generic_array::GenericArray, BlockDecrypt, BlockEncrypt, KeyInit};
use aes::Aes128;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use std::io::{Read, Write};

/// 前缀：`tc\x05\x10\0\0`。
pub const TT_PREFIX: [u8; 6] = [0x74, 0x63, 0x05, 0x10, 0, 0];
/// 固定 gzip 头前 10 字节。
const TT_GZIP_HEADER: [u8; 10] = [31, 139, 8, 0, 0, 0, 0, 0, 0, 0];
/// 参考实现中的 `ord_list`（64 字节）。
const ORD_LIST: [u8; 64] = [
    77, 212, 194, 230, 184, 49, 98, 9, 14, 82, 179, 199, 166, 115, 59, 164, 28, 178, 70, 43, 130, 154,
    181, 138, 25, 107, 57, 219, 87, 23, 117, 36, 244, 155, 175, 127, 8, 232, 214, 141, 38, 167, 46,
    55, 193, 169, 90, 47, 31, 5, 165, 24, 146, 174, 242, 148, 151, 50, 182, 42, 56, 170, 221, 88,
];

const MAX_PLAINTEXT: usize = 16 * 1024 * 1024;

/// TTEncrypt 固定中文错误。
pub type TtResult<T> = Result<T, &'static str>;

const IV: [u64; 8] = [
    0x6a09e667f3bcc908,
    0xbb67ae8584caa73b,
    0x3c6ef372fe94f82b,
    0xa54ff53a5f1d36f1,
    0x510e527fade682d1,
    0x9b05688c2b3e6c1f,
    0x1f83d9abfb41bd6b,
    0x5be0cd19137e2179,
];

const K: [u64; 80] = [
    0x428a2f98d728ae22,
    0x7137449123ef65cd,
    0xb5c0fbcfec4d3b2f,
    0xe9b5dba58189dbbc,
    0x3956c25bf348b538,
    0x59f111f1b605d019,
    0x923f82a4af194f9b,
    0xab1c5ed5da6d8118,
    0xd807aa98a3030242,
    0x12835b0145706fbe,
    0x243185be4ee4b28c,
    0x550c7dc3d5ffb4e2,
    0x72be5d74f27b896f,
    0x80deb1fe3b1696b1,
    0x9bdc06a725c71235,
    0xc19bf174cf692694,
    0xe49b69c19ef14ad2,
    0xefbe4786384f25e3,
    0x0fc19dc68b8cd5b5,
    0x240ca1cc77ac9c65,
    0x2de92c6f592b0275,
    0x4a7484aa6ea6e483,
    0x5cb0a9dcbd41fbd4,
    0x76f988da831153b5,
    0x983e5152ee66dfab,
    0xa831c66d2db43210,
    0xb00327c898fb213f,
    0xbf597fc7beef0ee4,
    0xc6e00bf33da88fc2,
    0xd5a79147930aa725,
    0x06ca6351e003826f,
    0x142929670a0e6e70,
    0x27b70a8546d22ffc,
    0x2e1b21385c26c926,
    0x4d2c6dfc5ac42aed,
    0x53380d139d95b3df,
    0x650a73548baf63de,
    0x766a0abb3c77b2a8,
    0x81c2c92e47edaee6,
    0x92722c851482353b,
    0xa2bfe8a14cf10364,
    0xa81a664bbc423001,
    0xc24b8b70d0f89791,
    0xc76c51a30654be30,
    0xd192e819d6ef5218,
    0xd69906245565a910,
    0xf40e35855771202a,
    0x106aa07032bbd1b8,
    0x19a4c116b8d2d0c8,
    0x1e376c085141ab53,
    0x2748774cdf8eeb99,
    0x34b0bcb5e19b48a8,
    0x391c0cb3c5c95a63,
    0x4ed8aa4ae3418acb,
    0x5b9cca4f7763e373,
    0x682e6ff3d6b2b8a3,
    0x748f82ee5defb2fc,
    0x78a5636f43172f60,
    0x84c87814a1f0ab72,
    0x8cc702081a6439ec,
    0x90befffa23631e28,
    0xa4506cebde82bde9,
    0xbef9a3f7b2c67915,
    0xc67178f2e372532b,
    0xca273eceea26619c,
    0xd186b8c721c0c207,
    0xeada7dd6cde0eb1e,
    0xf57d4f7fee6ed178,
    0x06f067aa72176fba,
    0x0a637dc5a2c898a6,
    0x113f9804bef90dae,
    0x1b710b35131c471b,
    0x28db77f523047d84,
    0x32caab7b40c72493,
    0x3c9ebe0a15c9bebc,
    0x431d67c49c100d4c,
    0x4cc5d4becb3e42b6,
    0x597f299cfc657e2a,
    0x5fcb6fab3ad6faec,
    0x6c44198c4a475817,
];

fn compress(state: &mut [u64; 8], block: &[u8]) {
    debug_assert_eq!(block.len(), 128);
    let mut w = [0u64; 80];
    for (i, chunk) in block.chunks_exact(8).enumerate() {
        w[i] = u64::from_be_bytes(chunk.try_into().unwrap());
    }
    for i in 16..80 {
        let x = w[i - 15];
        let s0 = x.rotate_right(1) ^ x.rotate_right(8) ^ (x >> 7);
        let y = w[i - 2];
        let s1 = y.rotate_right(19) ^ y.rotate_right(61) ^ (y >> 6);
        w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
    }
    let mut a = state[0];
    let mut b = state[1];
    let mut c = state[2];
    let mut d = state[3];
    let mut e = state[4];
    let mut f = state[5];
    let mut g = state[6];
    let mut h = state[7];
    for i in 0..80 {
        let s1 = e.rotate_right(14) ^ e.rotate_right(18) ^ e.rotate_right(41);
        let ch = (e & f) ^ ((!e) & g);
        let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
        let s0 = a.rotate_right(28) ^ a.rotate_right(34) ^ a.rotate_right(39);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

/// 参考实现的摘要函数：标准 SHA-512 压缩函数 + 参考填充规则。
///
/// 注意：参考实现的填充在 `len % 128 >= 111` 时多分配 2 字节（且只处理完整 128 字节块、
/// 末 8 字节写入被截断），此处逐字节保留该行为以保证与旧协议完全一致。
pub fn digest(data: &[u8]) -> [u8; 64] {
    let length = data.len();
    let divisible = length % 128;
    let tmp = 128 - divisible;
    let mut buf = Vec::with_capacity(length + 258);
    buf.extend_from_slice(data);
    if tmp > 17 {
        buf.push(0x80);
        buf.resize(buf.len() + (tmp - 17), 0);
        buf.resize(buf.len() + 16, 0);
    } else {
        buf.push(128);
        buf.resize(buf.len() + (128 - 16 + tmp + 1), 0);
        buf.resize(buf.len() + 16, 0);
    }
    let total = buf.len();
    let blocks = total / 128;
    let mut state = IV;
    for i in 0..blocks {
        if i + 1 == blocks {
            let ending = ((i as u64).wrapping_mul(1024).wrapping_add((divisible as u64).wrapping_mul(8)))
                .to_be_bytes();
            for j in 0..8 {
                let index = total - j - 1;
                buf[index] = ending[7 - j];
            }
        }
        compress(&mut state, &buf[i * 128..(i + 1) * 128]);
    }
    let mut out = [0u8; 64];
    for (i, v) in state.iter().enumerate() {
        out[i * 8..(i + 1) * 8].copy_from_slice(&v.to_be_bytes());
    }
    out
}

fn gzip_compress(data: &[u8]) -> TtResult<Vec<u8>> {
    let mut enc = GzEncoder::new(Vec::new(), Compression::new(9));
    enc.write_all(data).map_err(|_| "账号数据压缩失败")?;
    let mut out = enc.finish().map_err(|_| "账号数据压缩失败")?;
    if out.len() < TT_GZIP_HEADER.len() {
        return Err("账号数据压缩失败");
    }
    out[..TT_GZIP_HEADER.len()].copy_from_slice(&TT_GZIP_HEADER);
    Ok(out)
}

fn derive_key_iv(key_seed: &[u8; 32]) -> ([u8; 16], [u8; 16]) {
    let d1 = digest(key_seed);
    let mut combined = [0u8; 128];
    combined[..64].copy_from_slice(&d1);
    combined[64..].copy_from_slice(&ORD_LIST);
    let d2 = digest(&combined);
    let mut key = [0u8; 16];
    let mut iv = [0u8; 16];
    key.copy_from_slice(&d2[..16]);
    iv.copy_from_slice(&d2[16..32]);
    (key, iv)
}

fn cbc_encrypt(key: &[u8; 16], iv: &[u8; 16], data: &[u8]) -> Vec<u8> {
    let cipher = Aes128::new(GenericArray::from_slice(key));
    let mut prev = *iv;
    let mut out = Vec::with_capacity(data.len());
    for chunk in data.chunks_exact(16) {
        let mut block = [0u8; 16];
        for i in 0..16 {
            block[i] = chunk[i] ^ prev[i];
        }
        let mut b = GenericArray::clone_from_slice(&block);
        cipher.encrypt_block(&mut b);
        out.extend_from_slice(&b);
        prev.copy_from_slice(&b);
    }
    out
}

fn cbc_decrypt(key: &[u8; 16], iv: &[u8; 16], data: &[u8]) -> Vec<u8> {
    let cipher = Aes128::new(GenericArray::from_slice(key));
    let mut prev = *iv;
    let mut out = Vec::with_capacity(data.len());
    for chunk in data.chunks_exact(16) {
        let mut b = GenericArray::clone_from_slice(chunk);
        cipher.decrypt_block(&mut b);
        for i in 0..16 {
            out.push(b[i] ^ prev[i]);
        }
        prev.copy_from_slice(chunk);
    }
    out
}

/// 使用指定 32 字节 key seed 加密（同 key seed 下密文确定性一致，便于测试）。
pub fn encrypt_with_key_seed(plain: &[u8], key_seed: &[u8; 32]) -> TtResult<Vec<u8>> {
    let mut content = gzip_compress(plain)?;
    let content_digest = digest(&content);
    let mut payload = Vec::with_capacity(64 + content.len() + 16);
    payload.extend_from_slice(&content_digest);
    payload.append(&mut content);
    let differ = 16 - (payload.len() % 16);
    payload.resize(payload.len() + differ, differ as u8);
    let (key, iv) = derive_key_iv(key_seed);
    let cipher = cbc_encrypt(&key, &iv, &payload);
    let mut out = Vec::with_capacity(6 + 32 + cipher.len());
    out.extend_from_slice(&TT_PREFIX);
    out.extend_from_slice(key_seed);
    out.extend_from_slice(&cipher);
    Ok(out)
}

/// 生成随机 key seed 后加密。
pub fn encrypt(plain: &[u8]) -> TtResult<Vec<u8>> {
    use rand::rngs::OsRng;
    use rand::RngCore;
    let mut seed = [0u8; 32];
    OsRng.fill_bytes(&mut seed);
    encrypt_with_key_seed(plain, &seed)
}

/// 解密 TTEncrypt 载荷，返回 gzip 解压后的明文字节。
pub fn decrypt(data: &[u8]) -> TtResult<Vec<u8>> {
    if data.len() < 6 + 32 + 16 {
        return Err("账号响应加密内容不完整");
    }
    if data[..6] != TT_PREFIX {
        return Err("账号响应加密格式无法识别");
    }
    let mut key_seed = [0u8; 32];
    key_seed.copy_from_slice(&data[6..38]);
    let ct = &data[38..];
    if ct.len() % 16 != 0 {
        return Err("账号响应加密内容不完整");
    }
    let (key, iv) = derive_key_iv(&key_seed);
    let mut decoded = cbc_decrypt(&key, &iv, ct);
    let pad = *decoded.last().unwrap_or(&0) as usize;
    let unpadded_len = if pad == 0 { 0 } else { decoded.len().saturating_sub(pad) };
    decoded.truncate(unpadded_len);
    if decoded.len() < 64 {
        return Err("账号响应加密内容不完整");
    }
    let compressed = &decoded[64..];
    let mut dec = GzDecoder::new(compressed);
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut total = 0usize;
    loop {
        let n = dec.read(&mut chunk).map_err(|_| "账号响应解压失败")?;
        if n == 0 {
            break;
        }
        total += n;
        if total > MAX_PLAINTEXT {
            return Err("账号响应解压失败");
        }
        out.extend_from_slice(&chunk[..n]);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vectors() -> serde_json::Value {
        let raw = include_str!("../tests/fixtures/m5_vectors.json");
        serde_json::from_str(raw).expect("m5 vectors json")
    }

    #[test]
    fn digest_matches_reference_vectors() {
        let v = vectors();
        for case in v["tt_sha"].as_array().unwrap() {
            let input = hex::decode(case["input"].as_str().unwrap()).unwrap();
            let expected = case["digest"].as_str().unwrap();
            assert_eq!(hex::encode(digest(&input)), expected, "len={}", input.len());
        }
    }

    #[test]
    fn decrypt_reference_ciphertexts() {
        let v = vectors();
        for case in v["tt_decrypt"].as_array().unwrap() {
            let enc = hex::decode(case["encrypted"].as_str().unwrap()).unwrap();
            let got = decrypt(&enc).expect("decrypt reference ciphertext");
            assert_eq!(String::from_utf8(got).unwrap(), case["payload"].as_str().unwrap());
        }
    }

    #[test]
    fn encrypt_roundtrip_with_fixed_seed() {
        let seed: [u8; 32] = std::array::from_fn(|i| i as u8);
        for payload in [&b""[..], b"hello", "红果短剧".as_bytes(), &[7u8; 500][..]] {
            let enc = encrypt_with_key_seed(payload, &seed).unwrap();
            assert_eq!(&enc[..6], &TT_PREFIX);
            assert_eq!(&enc[6..38], &seed);
            assert_eq!((enc.len() - 38) % 16, 0, "ct must be multiple of 16");
            let dec = decrypt(&enc).unwrap();
            assert_eq!(dec, payload);
        }
    }

    #[test]
    fn rejects_malformed_input() {
        assert!(decrypt(&[]).is_err());
        assert!(decrypt(&[0u8; 38]).is_err());
        let mut bad = encrypt_with_key_seed(b"x", &[3u8; 32]).unwrap();
        bad[0] = 0;
        assert!(decrypt(&bad).is_err());
    }
}
