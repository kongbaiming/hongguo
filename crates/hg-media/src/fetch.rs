//! 媒体文件下载（进程内 reqwest blocking，不启动外部进程）。
//!
//! 支持基于 `.part` 临时文件的断点续传：失败/中断时保留临时文件，重新下载同一目标时
//! 发送 `Range: bytes=<已有长度>-`；服务端不支持 Range（返回 200）时自动从头覆盖。

use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const MAX_BYTES: u64 = 512 * 1024 * 1024;

/// 只展示 host + path，不打印带签名的 query。
pub fn url_summary(url: &str) -> String {
    let base = url.split('?').next().unwrap_or("");
    if let Some(i) = base.find("://") {
        let rest = &base[i + 3..];
        let host_end = rest.find('/').unwrap_or(rest.len());
        let host = &rest[..host_end];
        let path = if host_end < rest.len() { &rest[host_end..] } else { "/" };
        format!("{host}{path}?<signed>")
    } else {
        "<empty>".into()
    }
}

/// 下载 `url` 到 `dest`（先写 `dest.part` 再原子重命名），返回字节数。
pub fn download_to_file(url: &str, dest: &Path) -> Result<u64, String> {
    download_to_file_with_progress(url, dest, |_, _| true)
}

/// 带进度回调的下载：`on_progress(已下载字节, 总字节)` 返回 `false` 表示取消。
///
/// 进度总字节为 `续传起点 + Content-Length`（支持续传时即完整文件大小）。
pub fn download_to_file_with_progress<F>(url: &str, dest: &Path, mut on_progress: F) -> Result<u64, String>
where
    F: FnMut(u64, Option<u64>) -> bool,
{
    if url.trim().is_empty() {
        return Err("下载地址为空".into());
    }
    let client = reqwest::blocking::Client::builder()
        .user_agent(UA)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(180))
        .redirect(reqwest::redirect::Policy::limited(4))
        .build()
        .map_err(|e| format!("初始化下载客户端失败：{e}"))?;
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
    }
    let tmp = dest.with_extension("part");
    let mut existing = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
    if existing > MAX_BYTES {
        let _ = std::fs::remove_file(&tmp);
        existing = 0;
    }
    let mut req = client.get(url).header("Accept", "*/*");
    if existing > 0 {
        req = req.header(reqwest::header::RANGE, format!("bytes={existing}-"));
    }
    let mut resp = req.send().map_err(|e| format!("下载请求失败：{e}"))?;
    let status = resp.status();
    if status.as_u16() == 416 && existing > 0 {
        // 续传位置无效（临时文件与服务端不一致）：清除临时文件，下次重试从头下载。
        let _ = std::fs::remove_file(&tmp);
        return Err("下载续传位置无效，请重试".into());
    }
    if !status.is_success() {
        return Err(format!("下载返回 HTTP {}", status.as_u16()));
    }
    let resumed = status.as_u16() == 206 && existing > 0;
    let start_offset = if resumed { existing } else { 0 };
    let mut file = if resumed {
        std::fs::OpenOptions::new()
            .append(true)
            .open(&tmp)
            .map_err(|e| format!("打开临时文件失败：{e}"))?
    } else {
        std::fs::File::create(&tmp).map_err(|e| format!("创建临时文件失败：{e}"))?
    };
    let content_len = resp.content_length();
    let total_len = content_len.map(|n| start_offset.saturating_add(n));
    let mut received: u64 = 0;
    let mut buf = vec![0u8; 128 * 1024];
    loop {
        let n = match resp.read(&mut buf) {
            Ok(n) => n,
            // 读取中断时保留 .part，下次重试可续传。
            Err(e) => return Err(format!("读取响应失败：{e}")),
        };
        if n == 0 {
            break;
        }
        received += n as u64;
        let total = start_offset.saturating_add(received);
        if total > MAX_BYTES {
            drop(file);
            let _ = std::fs::remove_file(&tmp);
            return Err("媒体文件超过 512 MB 上限".into());
        }
        if let Err(e) = file.write_all(&buf[..n]) {
            return Err(format!("写入临时文件失败：{e}"));
        }
        if !on_progress(total, total_len) {
            drop(file);
            let _ = std::fs::remove_file(&tmp);
            return Err("已取消".into());
        }
    }
    drop(file);
    let total = start_offset + received;
    if total == 0 {
        let _ = std::fs::remove_file(&tmp);
        return Err("下载内容为空".into());
    }
    if dest.exists() {
        let _ = std::fs::remove_file(dest);
    }
    std::fs::rename(&tmp, dest).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("保存下载文件失败：{e}")
    })?;
    Ok(total)
}
