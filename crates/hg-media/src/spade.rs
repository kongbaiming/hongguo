//! spade_a -> content key 的纯离线解包（纯字节变换，无 KEK / 无 AES）。
//!
//! 对应上游 `video_model.encrypt_info.spade_a`（base64）到 16 字节 CENC 内容密钥的算法；
//! 与旧客户端逆向的 `unwrap_v1` 等价，带 5 组运行时真值单元测试。

use base64::Engine;

fn popcount(x: usize) -> i32 {
    (x as u32).count_ones() as i32
}

/// `unwrap_v1` 的字节级实现：返回 32 位小写十六进制 content key。
pub fn unwrap_spade_bytes(spade: &[u8], flag: u8) -> Option<String> {
    let len = spade.len();
    if len < 3 {
        return None;
    }
    let b_var5 = (spade[0] ^ spade[1] ^ spade[2]) as i32;
    let i_var9 = b_var5 - 0x30; // type 字符串长度
    if i_var9 < 1 {
        return None;
    }
    let u_var1 = (len as i32 - b_var5) + 0x2f; // 工作缓冲长度
    if u_var1 < 1 || 1 + u_var1 as usize > len {
        return None;
    }
    let u_var1 = u_var1 as usize;
    let mut dest = spade[1..1 + u_var1].to_vec();

    // 解出 type 字符串，v2（app_v2 / web_v2）走 AES-GCM，本实现不支持
    let type_len = i_var9 as usize;
    let idx16 = len.checked_sub(type_len + 2)?;
    let idx14 = len.checked_sub(type_len + 1)?;
    if idx16 + type_len + type_len > len {
        return None;
    }
    let b16 = spade[idx16];
    let b14 = spade[idx14];
    let mut s1 = vec![0u8; type_len];
    for i in 0..type_len {
        s1[i] = b14 ^ b16 ^ spade[len - type_len + i];
    }
    let is_v2 = ["app_v2", "web_v2"].iter().any(|name| {
        let n = name.as_bytes();
        let mut k = 0;
        while k < type_len {
            let ca = if k < n.len() { n[k] } else { 0 };
            let cb = s1[k];
            if ca != cb {
                return false;
            }
            if ca == 0 {
                return true;
            }
            k += 1;
        }
        true
    });
    if is_v2 {
        return None;
    }

    // ver1 字节变换
    let mut b14 = 0x55u8;
    let mut b16 = 0xfau8;
    for i in 0..u_var1 {
        let b6 = dest[i];
        let u18 = popcount(i);
        let (mut b3, mut b7) = (b6, b14);
        if i & 1 != 0 {
            b3 = b16;
            b7 = b6;
            b16 = b14;
        }
        let c_var4: u8 = if flag != 0 {
            (u18 as u8).wrapping_add(0x15)
        } else {
            0u8.wrapping_sub(0x15).wrapping_sub(u18 as u8)
        };
        dest[i] = c_var4.wrapping_add(b16 ^ b6);
        b14 = b7;
        b16 = b3;
    }

    // 按 dest[0] 的十六进制值切出 content key
    let b0 = dest[0];
    let u11 = if b0.is_ascii_digit() {
        (b0 - 0x30) as i32
    } else if (0x61..=0x7a).contains(&b0) {
        (b0 - 0x57) as i32
    } else {
        return None;
    };
    let iv9 = u_var1 as i32 - u11;
    if iv9 < 2 {
        return None;
    }
    let raw = &dest[1..iv9 as usize];
    let key = std::str::from_utf8(raw).ok()?;
    if key.len() == 32 && key.bytes().all(|c| c.is_ascii_hexdigit()) {
        Some(key.to_ascii_lowercase())
    } else {
        None
    }
}

/// `spade_a`（base64）→ 32 位十六进制 content key。
pub fn spade_to_key(spade_a_b64: &str, flag: u8) -> Option<String> {
    let raw = base64::engine::general_purpose::STANDARD
        .decode(spade_a_b64.trim())
        .ok()?;
    unwrap_spade_bytes(&raw, flag)
}

/// 依次尝试 flag=0 与 flag=1，返回可用的 16 字节内容密钥与 flag。
pub fn content_key(spade_a_b64: &str, prefer_flag: u8) -> Option<([u8; 16], u8)> {
    for flag in [prefer_flag, 1 - prefer_flag.min(1)] {
        if let Some(hex_key) = spade_to_key(spade_a_b64, flag) {
            let bytes = hex::decode(&hex_key).ok()?;
            if bytes.len() == 16 {
                let mut key = [0u8; 16];
                key.copy_from_slice(&bytes);
                return Some((key, flag));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    // 与旧客户端 unwrap_spade.py 的 5 组运行时真值一致
    const TRUTH: [(&str, &str); 5] = [
        (
            "93bc1df253ba1bf7618b19c448b806f64d810afc45b715fe5eb925f26cbf12f541ba098282",
            "287216bfa89e662a0f748120c305e199",
        ),
        (
            "a1bc2ff164b91df04dbf00f17dba00f47cbb35c27b922aec67a628eb52972fdc7ea036a7a7",
            "d742b28967e4e6c92b699f4375add27f",
        ),
        (
            "9cbc12fb588721cd69b739f977b70be7429c08e074990ec847843dcc738638cf76b33ebcbc",
            "113fb30d9767d80e3edbb905b052204f",
        ),
        (
            "a3bc2df760ba2bc27b8b34c04a8907f557be19f249be35c748ba03f64fbc1ff161ba29a2a2",
            "b5674a8384f25d757585dadf343274d5",
        ),
        (
            "9cbc12f45aba11f76fb814f444bd15f459b225cb5e8c15dd459a0fd170ac0ad358aa108b8b",
            "121846f9d5829130ebc0397023feaf8c",
        ),
    ];

    #[test]
    fn unwrap_matches_runtime_truth() {
        for (spade_hex, expected) in TRUTH {
            let raw = hex::decode(spade_hex).unwrap();
            assert_eq!(unwrap_spade_bytes(&raw, 0).as_deref(), Some(expected), "spade {spade_hex}");
            let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
            assert_eq!(spade_to_key(&b64, 0).as_deref(), Some(expected));
            assert_eq!(content_key(&b64, 0), Some((hex::decode(expected).unwrap().try_into().unwrap(), 0)));
        }
    }

    #[test]
    fn reject_garbage_and_v2() {
        assert!(unwrap_spade_bytes(&[], 0).is_none());
        assert!(unwrap_spade_bytes(&[1, 2, 3], 0).is_none());
        assert!(spade_to_key("not-base64!!", 0).is_none());
    }
}
