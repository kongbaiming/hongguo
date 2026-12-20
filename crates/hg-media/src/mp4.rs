//! ISO-BMFF 解析与 CENC-AES-CTR 解密（纯离线，无外部工具）。
//!
//! 对整段加密 MP4 做与旧客户端 `desktop_cenc_proxy.parse_and_patch_moov` 等价的处理：
//! 原地剥离 `sinf/senc/saiz/saio/pssh` 信令（改为同长度的 `free`，保持所有样本偏移不变），
//! 把 `encv` 还原为 `hvc1/avc1`、`enca` 还原为原始音频采样入口，再用 spade 解包出的
//! content key 与 `senc` 样本 IV 对每个样本做 AES-128-CTR 解密。

use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockEncrypt, KeyInit};
use aes::Aes128;
use std::path::Path;

use crate::spade;

const MAX_SAMPLES: usize = 500_000;

#[derive(Debug, Clone)]
pub struct DecryptStats {
    pub file_size: u64,
    pub moov_offset: u64,
    pub video_codec: String,
    pub video_samples: usize,
    pub audio_samples: usize,
    pub key_flag: u8,
    pub encrypted: bool,
}

#[derive(Debug, Clone, Copy)]
struct BoxRef {
    kind: [u8; 4],
    offset: usize,
    size: usize,
    header: usize,
}

impl BoxRef {
    fn payload_start(&self) -> usize {
        self.offset + self.header
    }
    fn end(&self) -> usize {
        self.offset + self.size
    }
}

fn iter_boxes(data: &[u8], start: usize, end: usize) -> Vec<BoxRef> {
    let mut out = Vec::new();
    let mut off = start;
    while off + 8 <= end && off + 8 <= data.len() {
        let mut size = u32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]) as usize;
        let kind = [data[off + 4], data[off + 5], data[off + 6], data[off + 7]];
        let mut header = 8usize;
        if size == 1 {
            if off + 16 > end || off + 16 > data.len() {
                break;
            }
            size = u64::from_be_bytes(data[off + 8..off + 16].try_into().unwrap()) as usize;
            header = 16;
        } else if size == 0 {
            size = end - off;
        }
        if size < header || off.saturating_add(size) > end || off.saturating_add(size) > data.len() {
            break;
        }
        out.push(BoxRef { kind, offset: off, size, header });
        off += size;
    }
    out
}

fn find_box(data: &[u8], path: &[&[u8; 4]], start: usize, end: usize) -> Option<BoxRef> {
    if path.is_empty() {
        return None;
    }
    let first = path[0];
    for b in iter_boxes(data, start, end) {
        if &b.kind == first {
            if path.len() == 1 {
                return Some(b);
            }
            return find_box(data, &path[1..], b.payload_start(), b.end());
        }
    }
    None
}

fn u32_at(data: &[u8], off: usize) -> Option<u32> {
    data.get(off..off + 4).map(|s| u32::from_be_bytes(s.try_into().unwrap()))
}

fn parse_stbl_samples(data: &[u8], stbl_start: usize, stbl_end: usize) -> Option<(Vec<u32>, Vec<u64>)> {
    let stsz = find_box(data, &[b"stsz"], stbl_start, stbl_end)?;
    let stsc = find_box(data, &[b"stsc"], stbl_start, stbl_end)?;
    let stco = find_box(data, &[b"stco"], stbl_start, stbl_end);
    let co64 = find_box(data, &[b"co64"], stbl_start, stbl_end);
    let stsz_p = stsz.payload_start();
    let sample_size = u32_at(data, stsz_p + 4)? as usize;
    let count = u32_at(data, stsz_p + 8)? as usize;
    if count > MAX_SAMPLES {
        return None;
    }
    let sizes: Vec<u32> = if sample_size != 0 {
        vec![sample_size as u32; count]
    } else {
        let start = stsz_p + 12;
        let mut v = Vec::with_capacity(count);
        for i in 0..count {
            v.push(u32_at(data, start + i * 4)?);
        }
        v
    };

    let chunks: Vec<u64> = if let Some(stco) = stco {
        let p = stco.payload_start();
        let n = u32_at(data, p + 4)? as usize;
        if n > MAX_SAMPLES {
            return None;
        }
        let mut v = Vec::with_capacity(n);
        for i in 0..n {
            v.push(u32_at(data, p + 8 + i * 4)? as u64);
        }
        v
    } else if let Some(co64) = co64 {
        let p = co64.payload_start();
        let n = u32_at(data, p + 4)? as usize;
        if n > MAX_SAMPLES {
            return None;
        }
        let mut v = Vec::with_capacity(n);
        for i in 0..n {
            let off = p + 8 + i * 8;
            let s = data.get(off..off + 8)?;
            v.push(u64::from_be_bytes(s.try_into().unwrap()));
        }
        v
    } else {
        return None;
    };

    let stsc_p = stsc.payload_start();
    let n_runs = u32_at(data, stsc_p + 4)? as usize;
    if n_runs > MAX_SAMPLES {
        return None;
    }
    let mut runs: Vec<(usize, usize)> = Vec::with_capacity(n_runs);
    for i in 0..n_runs {
        let base = stsc_p + 8 + i * 12;
        let first_chunk = u32_at(data, base)? as usize;
        let spc = u32_at(data, base + 4)? as usize;
        runs.push((first_chunk, spc));
    }
    let mut spc = vec![0usize; chunks.len()];
    for (i, &(first_chunk, samples_per_chunk)) in runs.iter().enumerate() {
        let last_chunk = if i + 1 < runs.len() { runs[i + 1].0.saturating_sub(1) } else { chunks.len() };
        let mut c = first_chunk;
        while c <= last_chunk {
            if c >= 1 && c <= chunks.len() {
                spc[c - 1] = samples_per_chunk;
            }
            c += 1;
        }
    }

    let mut offsets: Vec<u64> = Vec::with_capacity(count);
    let mut si = 0usize;
    for (c_idx, &chunk_off) in chunks.iter().enumerate() {
        let mut pos = chunk_off;
        for _ in 0..spc[c_idx] {
            if si >= count {
                break;
            }
            offsets.push(pos);
            pos += sizes[si] as u64;
            si += 1;
        }
    }
    if offsets.len() != count {
        return None;
    }
    Some((sizes, offsets))
}

/// 解析 `senc` 每个样本的 16 字节 IV（8 字节 IV 左移至高位，与旧客户端一致）。
fn parse_senc_ivs(data: &[u8], senc: BoxRef) -> Result<Vec<u128>, String> {
    let p = senc.payload_start();
    let end = senc.end();
    if end < p + 8 {
        return Err("senc 盒过短".into());
    }
    let flags = ((data[p + 1] as u32) << 16) | ((data[p + 2] as u32) << 8) | data[p + 3] as u32;
    if flags & 0x02 != 0 {
        return Err("子样本加密（senc subsample）暂不支持".into());
    }
    let count = u32_at(data, p + 4).ok_or("senc 缺少样本计数")? as usize;
    if count == 0 {
        return Ok(Vec::new());
    }
    let body_len = (end - p) - 8;
    if body_len % count != 0 {
        return Err(format!("senc 条目大小不均匀：{body_len} / {count}"));
    }
    let iv_size = body_len / count;
    let mut out = Vec::with_capacity(count);
    let mut pos = p + 8;
    match iv_size {
        8 => {
            for _ in 0..count {
                let s = data.get(pos..pos + 8).ok_or("senc 截断")?;
                out.push((u64::from_be_bytes(s.try_into().unwrap()) as u128) << 64);
                pos += 8;
            }
        }
        16 => {
            for _ in 0..count {
                let s = data.get(pos..pos + 16).ok_or("senc 截断")?;
                out.push(u128::from_be_bytes(s.try_into().unwrap()));
                pos += 16;
            }
        }
        other => return Err(format!("不支持的 senc IV 长度：{other}")),
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy)]
struct SampleCrypt {
    start: usize,
    end: usize,
    iv: u128,
}

struct PatchedMoov {
    bytes: Vec<u8>,
    moov_offset: usize,
    video_codec: String,
    samples: Vec<SampleCrypt>,
    video_samples: usize,
    audio_samples: usize,
    first_video: Option<SampleCrypt>,
}

fn patch_moov(moov: &[u8], moov_offset: usize) -> Result<PatchedMoov, String> {
    let mut buf = moov.to_vec();
    let mv = find_box(&buf, &[b"moov"], 0, buf.len()).ok_or("缺少 moov 盒")?;
    let mv_start = mv.payload_start();
    let mv_end = mv.end();

    let mut video_codec = String::from("unknown");
    let mut samples: Vec<SampleCrypt> = Vec::new();
    let mut first_video: Option<SampleCrypt> = None;
    let mut video_samples = 0usize;
    let mut audio_samples = 0usize;

    let children = iter_boxes(&buf, mv_start, mv_end);
    for b in children {
        if &b.kind == b"pssh" {
            buf[b.offset + 4..b.offset + 8].copy_from_slice(b"free");
            continue;
        }
        if &b.kind != b"trak" {
            continue;
        }
        let trak_start = b.payload_start();
        let trak_end = b.end();
        let handler = find_box(&buf, &[b"mdia", b"hdlr"], trak_start, trak_end).map(|h| {
            let p = h.payload_start();
            if p + 12 <= h.end() {
                [buf[p + 8], buf[p + 9], buf[p + 10], buf[p + 11]]
            } else {
                [0; 4]
            }
        });
        let Some(handler) = handler else { continue };
        if &handler != b"vide" && &handler != b"soun" {
            continue;
        }
        let Some(stbl) = find_box(&buf, &[b"mdia", b"minf", b"stbl"], trak_start, trak_end) else {
            continue;
        };
        let stbl_start = stbl.payload_start();
        let stbl_end = stbl.end();

        // 还原 stsd 采样入口
        if let Some(stsd) = find_box(&buf, &[b"stsd"], stbl_start, stbl_end) {
            let stsd_end = stsd.end();
            let entries_start = stsd.payload_start() + 8;
            for e in iter_boxes(&buf, entries_start, stsd_end) {
                let e_end = e.end();
                if &e.kind == b"encv" && &handler == b"vide" {
                    let child_start = e.offset + 86;
                    if child_start > e_end {
                        return Err("encv 采样入口过短".into());
                    }
                    let sinf = find_box(&buf, &[b"sinf"], child_start, e_end).ok_or("encv 缺少 sinf")?;
                    let frma = find_box(&buf, &[b"frma"], sinf.payload_start(), sinf.end()).ok_or("sinf 缺少 frma")?;
                    let fp = frma.payload_start();
                    if fp + 4 > frma.end() {
                        return Err("frma 过短".into());
                    }
                    let mut orig = [buf[fp], buf[fp + 1], buf[fp + 2], buf[fp + 3]];
                    if &orig == b"hev1" {
                        orig = *b"hvc1";
                    }
                    if &orig != b"hvc1" && &orig != b"avc1" {
                        return Err(format!("不支持的视频编码：{}", String::from_utf8_lossy(&orig)));
                    }
                    buf[e.offset + 4..e.offset + 8].copy_from_slice(&orig);
                    buf[sinf.offset + 4..sinf.offset + 8].copy_from_slice(b"free");
                    video_codec = String::from_utf8_lossy(&orig).to_string();
                } else if &e.kind == b"enca" && &handler == b"soun" {
                    let child_start = e.offset + 36;
                    if child_start > e_end {
                        return Err("enca 采样入口过短".into());
                    }
                    let sinf = find_box(&buf, &[b"sinf"], child_start, e_end).ok_or("enca 缺少 sinf")?;
                    let frma = find_box(&buf, &[b"frma"], sinf.payload_start(), sinf.end()).ok_or("音频 sinf 缺少 frma")?;
                    let fp = frma.payload_start();
                    if fp + 4 > frma.end() {
                        return Err("音频 frma 过短".into());
                    }
                    let orig = [buf[fp], buf[fp + 1], buf[fp + 2], buf[fp + 3]];
                    buf[e.offset + 4..e.offset + 8].copy_from_slice(&orig);
                    buf[sinf.offset + 4..sinf.offset + 8].copy_from_slice(b"free");
                } else if &handler == b"vide" && (&e.kind == b"hvc1" || &e.kind == b"hev1" || &e.kind == b"avc1") {
                    if &e.kind == b"hev1" {
                        buf[e.offset + 4..e.offset + 8].copy_from_slice(b"hvc1");
                        video_codec = "hvc1".into();
                    } else {
                        video_codec = String::from_utf8_lossy(&e.kind).to_string();
                    }
                }
            }
        }

        // senc（stbl 优先，其次 trak）
        let senc = find_box(&buf, &[b"senc"], stbl_start, stbl_end)
            .or_else(|| find_box(&buf, &[b"senc"], trak_start, trak_end));
        if let Some(senc) = senc {
            let ivs = parse_senc_ivs(&buf, senc)?;
            let (sizes, offsets) = parse_stbl_samples(&buf, stbl_start, stbl_end).ok_or("样本表解析失败")?;
            if ivs.len() != sizes.len() {
                return Err(format!("senc 样本数不一致：iv={} sizes={}", ivs.len(), sizes.len()));
            }
            let is_video = &handler == b"vide";
            for ((&co, &sample_sz), &iv) in offsets.iter().zip(sizes.iter()).zip(ivs.iter()) {
                if sample_sz == 0 {
                    continue;
                }
                let start = co as usize;
                let end = start + sample_sz as usize;
                let s = SampleCrypt { start, end, iv };
                samples.push(s);
                if is_video {
                    video_samples += 1;
                    if first_video.is_none() {
                        first_video = Some(s);
                    }
                } else {
                    audio_samples += 1;
                }
            }
            buf[senc.offset + 4..senc.offset + 8].copy_from_slice(b"free");
        }

        for (ps, pe) in [(stbl_start, stbl_end), (trak_start, trak_end)] {
            for c in iter_boxes(&buf, ps, pe) {
                if &c.kind == b"saiz" || &c.kind == b"saio" || &c.kind == b"senc" {
                    buf[c.offset + 4..c.offset + 8].copy_from_slice(b"free");
                }
            }
        }
    }

    samples.sort_by_key(|s| s.start);
    Ok(PatchedMoov { bytes: buf, moov_offset, video_codec, samples, video_samples, audio_samples, first_video })
}

/// AES-128-CTR：计数器为 128 位大端整数，初值 = 样本 IV，每 16 字节块 +1。
fn aes_ctr_xor(key: &[u8; 16], iv: u128, data: &mut [u8]) {
    let cipher = Aes128::new(GenericArray::from_slice(key));
    let mut counter = iv;
    for chunk in data.chunks_mut(16) {
        let mut block = [0u8; 16];
        block.copy_from_slice(&counter.to_be_bytes());
        cipher.encrypt_block(GenericArray::from_mut_slice(&mut block));
        for (b, k) in chunk.iter_mut().zip(block.iter()) {
            *b ^= *k;
        }
        counter = counter.wrapping_add(1);
    }
}

fn decrypt_sample_slice(key: &[u8; 16], sample: SampleCrypt, src: &[u8]) -> Vec<u8> {
    let mut out = src[sample.start..sample.end].to_vec();
    aes_ctr_xor(key, sample.iv, &mut out);
    out
}

/// 校验解密后的第一个视频样本是否像 HEVC/AVC 长度前缀 NAL（用于从 flag 0/1 中选出正确密钥）。
fn nal_looks_valid(key: &[u8; 16], sample: SampleCrypt, src: &[u8], video_codec: &str) -> bool {
    let n = sample.end.saturating_sub(sample.start);
    if n < 5 {
        return false;
    }
    let pt = decrypt_sample_slice(key, sample, src);
    let first_len = u32::from_be_bytes([pt[0], pt[1], pt[2], pt[3]]) as usize;
    if first_len == 0 || first_len > pt.len() - 4 {
        return false;
    }
    if video_codec == "hvc1" {
        let b0 = pt[4];
        let nal_type = (b0 >> 1) & 0x3f;
        // forbidden_zero_bit 必须为 0，且 HEVC NAL 类型在已定义范围内
        if b0 & 0x80 != 0 || nal_type >= 41 {
            return false;
        }
    } else {
        let b0 = pt[4];
        if b0 & 0x80 != 0 {
            return false;
        }
    }
    // 若长度允许，再校验第二个 NAL
    let next = 4 + first_len;
    if next + 4 <= pt.len() {
        let l2 = u32::from_be_bytes([pt[next], pt[next + 1], pt[next + 2], pt[next + 3]]) as usize;
        if l2 == 0 || next + 4 + l2 > pt.len() {
            return false;
        }
    }
    true
}

/// 读取文件字节上下文：提取 moov 并生成带修补 moov 与样本表的描述。
fn parse_file(bytes: &[u8]) -> Result<PatchedMoov, String> {
    let top = iter_boxes(bytes, 0, bytes.len());
    let moov = top.iter().find(|b| &b.kind == b"moov").ok_or("文件中缺少 moov")?;
    let moov_end = moov.end();
    let moov_slice = &bytes[moov.offset..moov_end];
    patch_moov(moov_slice, moov.offset)
}

/// 同步解密整个加密 MP4 到 `out_path`（原子写）。
pub fn decrypt_file(enc_path: &Path, out_path: &Path, spade_a_b64: &str) -> Result<DecryptStats, String> {
    let bytes = std::fs::read(enc_path).map_err(|e| format!("读取密文失败：{e}"))?;
    if bytes.len() < 16 {
        return Err("密文文件过短".into());
    }
    let patched = parse_file(&bytes)?;
    let candidates: Vec<([u8; 16], u8)> = {
        let mut v = Vec::new();
        if let Some((key, flag)) = spade::content_key(spade_a_b64, 0) {
            v.push((key, flag));
            let alt_flag = 1 - flag;
            if let Some((k2, f2)) = spade::content_key(spade_a_b64, alt_flag) {
                if k2 != key {
                    v.push((k2, f2));
                }
            }
        }
        v
    };
    if candidates.is_empty() {
        return Err("spade_a 解包失败（可能为 v2 或格式异常）".into());
    }
    let chosen = candidates
        .iter()
        .find(|(key, _)| {
            patched
                .first_video
                .map(|s| nal_looks_valid(key, s, &bytes, &patched.video_codec))
                .unwrap_or(true)
        })
        .copied()
        .ok_or("content key 与密文不匹配（NAL 校验失败）")?;
    let (key, key_flag) = chosen;
    let mut out = bytes.clone();
    let moov_end = patched.moov_offset + patched.bytes.len();
    out[patched.moov_offset..moov_end].copy_from_slice(&patched.bytes);
    for s in &patched.samples {
        if s.end > out.len() || s.start >= s.end {
            return Err("样本偏移超出文件范围".into());
        }
        aes_ctr_xor(&key, s.iv, &mut out[s.start..s.end]);
    }

    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
    }
    let tmp = out_path.with_extension("mp4.part");
    std::fs::write(&tmp, &out).map_err(|e| format!("写入明文失败：{e}"))?;
    if out_path.exists() {
        let _ = std::fs::remove_file(out_path);
    }
    std::fs::rename(&tmp, out_path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("保存明文失败：{e}")
    })?;

    Ok(DecryptStats {
        file_size: bytes.len() as u64,
        moov_offset: patched.moov_offset as u64,
        video_codec: patched.video_codec,
        video_samples: patched.video_samples,
        audio_samples: patched.audio_samples,
        key_flag,
        encrypted: true,
    })
}

/// 未加密文件直接复制到 `out_path`（已存在时跳过）。
pub fn copy_plain(enc_path: &Path, out_path: &Path) -> Result<DecryptStats, String> {
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
    }
    let tmp = out_path.with_extension("mp4.part");
    std::fs::copy(enc_path, &tmp).map_err(|e| format!("复制媒体失败：{e}"))?;
    if out_path.exists() {
        let _ = std::fs::remove_file(out_path);
    }
    std::fs::rename(&tmp, out_path).map_err(|e| format!("保存媒体失败：{e}"))?;
    let size = std::fs::metadata(out_path).map(|m| m.len()).unwrap_or(0);
    Ok(DecryptStats {
        file_size: size,
        moov_offset: 0,
        video_codec: String::new(),
        video_samples: 0,
        audio_samples: 0,
        key_flag: 0,
        encrypted: false,
    })
}

/// 判断文件是否为 ISO-BMFF（`ftyp` 在首个盒内）。
pub fn looks_like_mp4(bytes: &[u8]) -> bool {
    if bytes.len() < 12 {
        return false;
    }
    let kind = &bytes[4..8];
    kind == b"ftyp" || kind == b"moov" || kind == b"styp" || kind == b"free" || kind == b"mdat"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctr_matches_known_vector() {
        // NIST SP 800-38A F.5.1 CTR-AES128 第一块
        let key: [u8; 16] = hex::decode("2b7e151628aed2a6abf7158809cf4f3c").unwrap().try_into().unwrap();
        let iv: u128 = u128::from_be_bytes(hex::decode("f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff").unwrap().try_into().unwrap());
        let mut data = hex::decode("6bc1bee22e409f96e93d7e117393172a").unwrap();
        aes_ctr_xor(&key, iv, &mut data);
        assert_eq!(hex::encode(&data), "874d6191b620e3261bef6864990db6ce");
    }

    #[test]
    fn parse_box_bounds() {
        // 8 字节空 free 盒 + 16 字节 ftyp 盒
        let mut data = Vec::new();
        data.extend_from_slice(&8u32.to_be_bytes());
        data.extend_from_slice(b"free");
        data.extend_from_slice(&16u32.to_be_bytes());
        data.extend_from_slice(b"ftyp");
        data.extend_from_slice(b"isom0000");
        let boxes = iter_boxes(&data, 0, data.len());
        assert_eq!(boxes.len(), 2);
        assert_eq!(&boxes[0].kind, b"free");
        assert_eq!(&boxes[1].kind, b"ftyp");
        assert_eq!(boxes[1].payload_start(), 16);
        assert!(looks_like_mp4(&data));
    }
}
