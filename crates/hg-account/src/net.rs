//! HTTP 响应读取辅助：限制大小、按需解压 `gzip`/`deflate`。

use flate2::read::{DeflateDecoder, MultiGzDecoder, ZlibDecoder};
use reqwest::blocking::Response;
use reqwest::header::CONTENT_ENCODING;
use std::io::Read;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyError {
    TooLarge,
    Io,
}

fn read_reader<R: Read>(mut reader: R, max: usize) -> Result<Vec<u8>, BodyError> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 32768];
    loop {
        let n = reader.read(&mut chunk).map_err(|_| BodyError::Io)?;
        if n == 0 {
            return Ok(out);
        }
        if out.len().saturating_add(n) > max {
            return Err(BodyError::TooLarge);
        }
        out.extend_from_slice(&chunk[..n]);
    }
}

/// 读取响应体（解压后的字节数不超过 `max`）。
pub(crate) fn read_limited(resp: Response, max: usize) -> Result<Vec<u8>, BodyError> {
    let encoding = resp
        .headers()
        .get(CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if encoding.contains("gzip") {
        return read_reader(MultiGzDecoder::new(resp), max);
    }
    if encoding.contains("deflate") {
        // requests 对 deflate 依次尝试 zlib 与原始 deflate；这里先读原始字节再尝试两种解码。
        let raw = read_reader(resp, max)?;
        if let Ok(out) = read_reader(ZlibDecoder::new(raw.as_slice()), max) {
            return Ok(out);
        }
        return read_reader(DeflateDecoder::new(raw.as_slice()), max);
    }
    read_reader(resp, max)
}
