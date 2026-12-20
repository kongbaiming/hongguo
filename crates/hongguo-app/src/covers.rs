//! 真实封面图下载 / 解码 / 磁盘缓存。
//!
//! 独立于 `hg-net` 的上游线程：由 [`CoverService`] 管理 3 个后台下载线程。
//! 任务流程：内存去重 → 磁盘缓存（`<data>/covers/<fnv64(url)>.jpg`）→ HTTP/HTTPS GET（完整签名 URL）
//! → 解码（HEIC/HEIF 走 `zune-heic`，jpeg / png / webp 走 `image`）
//! → 等比缩放到不超过 400×480（不放大）→ JPEG(q80) 原子写缓存
//! → 返回 RGBA8 原始像素，由 UI 线程构造 `slint::Image`。
//!
//! 上游封面 CDN 的签名 URL 固定返回 HEIC（改后缀会破坏签名），因此必须内置 HEIC 解码。
//! 内存去重与缓存文件名只取决于去掉 `?query` / `#fragment` 后的 URL，避免签名参数变化导致缓存失效；
//! 网络请求仍使用带完整 query 的原始 URL。

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const CACHE_SUBDIR: &str = "covers";
const WORKERS: usize = 3;
const MAX_W: u32 = 400;
const MAX_H: u32 = 480;
const MAX_SOURCE_DIM: u32 = 8192;
const MAX_BYTES: u64 = 8 * 1024 * 1024;
const JPEG_QUALITY: u8 = 80;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_REDIRECTS: usize = 3;
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

struct Job {
    key: String,
    fetch_url: String,
}

struct CoverPixels {
    rgba: Vec<u8>,
    width: u32,
    height: u32,
}

struct Done {
    key: String,
    src: &'static str,
    result: Result<CoverPixels, String>,
}

enum Slot {
    Pending,
    Ready(Image),
    Failed,
}

/// 封面服务：UI 线程持有，`ensure` 入队、`poll` 收取结果、`image_for` 查询。
pub struct CoverService {
    tx: Sender<Job>,
    rx: Receiver<Done>,
    slots: HashMap<String, Slot>,
    ready: usize,
    failed: usize,
}

impl CoverService {
    /// `cache_dir` 为 `None` 时不落盘（仅内存）。
    pub fn new(cache_dir: Option<PathBuf>) -> Self {
        let (tx, rx_job) = mpsc::channel::<Job>();
        let (tx_done, rx) = mpsc::channel::<Done>();
        let rx_job = Arc::new(Mutex::new(rx_job));
        for i in 0..WORKERS {
            let rx_job = rx_job.clone();
            let tx_done = tx_done.clone();
            let cache_dir = cache_dir.clone();
            if let Err(e) = std::thread::Builder::new()
                .name(format!("hg-cover-{i}"))
                .spawn(move || worker_loop(rx_job, tx_done, cache_dir))
            {
                eprintln!("[m1] 启动封面线程失败: {e}");
            }
        }
        Self {
            tx,
            rx,
            slots: HashMap::new(),
            ready: 0,
            failed: 0,
        }
    }

    /// 申请一张封面（按归一化 URL 去重；完整 URL（含签名 query）用于下载；已失败的不再重复请求）。
    pub fn ensure(&mut self, raw_url: &str) {
        let Some(key) = normalize_url(raw_url) else { return };
        if self.slots.contains_key(&key) {
            return;
        }
        let fetch_url = raw_url.trim();
        if fetch_url.is_empty() || fetch_url.len() > 4096 || !(fetch_url.starts_with("http://") || fetch_url.starts_with("https://")) {
            return;
        }
        self.slots.insert(key.clone(), Slot::Pending);
        if self.tx.send(Job { key: key.clone(), fetch_url: fetch_url.to_string() }).is_err() {
            self.slots.insert(key, Slot::Failed);
            self.failed += 1;
        }
    }

    /// 查询已就绪的封面（未就绪 / 失败返回 None，界面回退到渐变占位）。
    pub fn image_for(&self, raw_url: &str) -> Option<Image> {
        let url = normalize_url(raw_url)?;
        match self.slots.get(&url) {
            Some(Slot::Ready(img)) => Some(img.clone()),
            _ => None,
        }
    }

    /// UI 线程定时调用：排空完成事件并在 UI 线程构造 `slint::Image`。
    /// 返回是否有新的封面变为可用（需要重渲染）。
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        loop {
            match self.rx.try_recv() {
                Ok(done) => match done.result {
                    Ok(px) => {
                        let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&px.rgba, px.width, px.height);
                        let img = Image::from_rgba8(buf);
                        self.slots.insert(done.key, Slot::Ready(img));
                        self.ready += 1;
                        changed = true;
                        println!(
                            "[m1] cover ready: src={} {}x{} total={}",
                            done.src, px.width, px.height, self.ready
                        );
                    }
                    Err(e) => {
                        self.slots.insert(done.key, Slot::Failed);
                        self.failed += 1;
                        println!("[m1] cover failed: {e} (total_failed={})", self.failed);
                    }
                },
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
        changed
    }

    #[allow(dead_code)]
    pub fn stats(&self) -> (usize, usize) {
        (self.ready, self.failed)
    }
}

fn worker_loop(rx: Arc<Mutex<Receiver<Job>>>, tx_done: Sender<Done>, cache_dir: Option<PathBuf>) {
    let client = match reqwest::blocking::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::limited(MAX_REDIRECTS))
        .user_agent(USER_AGENT)
        .build()
    {
        Ok(c) => Some(c),
        Err(e) => {
            eprintln!("[m1] 封面 HTTP 客户端初始化失败: {e}");
            None
        }
    };
    loop {
        let job = {
            let guard = match rx.lock() {
                Ok(g) => g,
                Err(_) => break,
            };
            match guard.recv() {
                Ok(j) => j,
                Err(_) => break,
            }
        };
        let done = process_job(&job.key, &job.fetch_url, cache_dir.as_deref(), client.as_ref());
        if tx_done.send(done).is_err() {
            break;
        }
    }
}

fn process_job(
    key: &str,
    fetch_url: &str,
    cache_dir: Option<&Path>,
    client: Option<&reqwest::blocking::Client>,
) -> Done {
    let cache_path = cache_dir.map(|d| d.join(cache_filename(key)));

    // 1) 磁盘缓存命中：直接解码（不再缩放）
    if let Some(path) = cache_path.as_ref() {
        if let Ok(bytes) = fs::read(path) {
            if let Ok(px) = decode_bytes(&bytes, false) {
                return Done {
                    key: key.to_string(),
                    src: "cache",
                    result: Ok(px),
                };
            }
        }
    }

    // 2) 网络下载 → 解码 → 缩放 → 写缓存
    let Some(client) = client else {
        return Done {
            key: key.to_string(),
            src: "net",
            result: Err("HTTP 客户端不可用".into()),
        };
    };
    let result = download(client, fetch_url)
        .and_then(|bytes| process_remote_bytes(&bytes, cache_path.as_deref()))
        .map_err(|e| format!("{e} [{}]", url_brief(fetch_url)));
    Done {
        key: key.to_string(),
        src: "net",
        result,
    }
}

/// 脱敏 URL 摘要（host + 路径尾段 + 是否带 query），用于失败日志，不含签名参数。
fn url_brief(url: &str) -> String {
    let has_query = url.contains('?');
    let base = url.split('?').next().unwrap_or(url);
    let rest = base.split("://").nth(1).unwrap_or(base);
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let tail: String = path.chars().rev().take(28).collect::<Vec<_>>().into_iter().rev().collect();
    let tail: String = if path.chars().count() > 28 {
        format!("…{tail}")
    } else {
        tail
    };
    format!("https://{host}{tail}{}", if has_query { "?<query>" } else { "" })
}

fn process_remote_bytes(bytes: &[u8], cache_path: Option<&Path>) -> Result<CoverPixels, String> {
    let px = decode_bytes(bytes, true)?;
    if let Some(path) = cache_path {
        // 缓存失败不影响界面显示
        if let Err(e) = write_cache(path, &px) {
            eprintln!("[m1] cover cache write failed: {e}");
        }
    }
    Ok(px)
}

fn download(client: &reqwest::blocking::Client, url: &str) -> Result<Vec<u8>, String> {
    let resp = client.get(url).send().map_err(|e| format!("请求失败：{e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    if let Some(len) = resp.content_length() {
        if len > MAX_BYTES {
            return Err(format!("图片过大：{len} 字节"));
        }
    }
    let mut buf = Vec::new();
    let mut limited = resp.take(MAX_BYTES + 1);
    limited.read_to_end(&mut buf).map_err(|e| format!("读取失败：{e}"))?;
    if buf.len() as u64 > MAX_BYTES {
        return Err(format!("图片超过 {} MB 上限", MAX_BYTES / (1024 * 1024)));
    }
    if buf.is_empty() {
        return Err("响应为空".into());
    }
    Ok(buf)
}

/// ISO-BMFF `ftyp` 魔数判断 HEIC/HEIF（上游封面 CDN 默认返回 HEIC）。
fn looks_like_heif(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return false;
    }
    matches!(
        &bytes[8..12],
        b"heic" | b"heix" | b"hevc" | b"hevx" | b"heim" | b"heis" | b"mif1" | b"msf1"
    )
}

/// 使用纯 Rust 的 zune-heic 解码 HEIC/HEIF 为 RGBA8 图像。
fn decode_heic(bytes: &[u8]) -> Result<image::DynamicImage, String> {
    use zune_heic::zune_core::bytestream::ZCursor;
    use zune_heic::zune_core::colorspace::ColorSpace;
    use zune_heic::HeifDecoder;

    let mut decoder = HeifDecoder::new(ZCursor::new(bytes));
    let pixels = decoder.decode().map_err(|e| format!("HEIC 解码失败：{e:?}"))?;
    let w = decoder.width().ok_or_else(|| "HEIC 缺少宽度".to_string())? as u32;
    let h = decoder.height().ok_or_else(|| "HEIC 缺少高度".to_string())? as u32;
    if w == 0 || h == 0 || w > MAX_SOURCE_DIM || h > MAX_SOURCE_DIM || (w as u64) * (h as u64) > 40_000_000 {
        return Err(format!("HEIC 尺寸异常：{w}x{h}"));
    }
    let cs = decoder.colorspace().unwrap_or(ColorSpace::RGB);
    let count = (w as usize) * (h as usize);
    let comps = cs.num_components();
    if comps == 0 || pixels.len() < count * comps {
        return Err(format!(
            "HEIC 像素长度异常：{} < {}（{cs:?}）",
            pixels.len(),
            count * comps
        ));
    }
    let mut rgba: Vec<u8> = Vec::with_capacity(count * 4);
    match cs {
        ColorSpace::RGB => {
            for p in pixels[..count * 3].chunks_exact(3) {
                rgba.extend_from_slice(&[p[0], p[1], p[2], 255]);
            }
        }
        ColorSpace::RGBA => rgba.extend_from_slice(&pixels[..count * 4]),
        ColorSpace::BGR => {
            for p in pixels[..count * 3].chunks_exact(3) {
                rgba.extend_from_slice(&[p[2], p[1], p[0], 255]);
            }
        }
        ColorSpace::BGRA => {
            for p in pixels[..count * 4].chunks_exact(4) {
                rgba.extend_from_slice(&[p[2], p[1], p[0], p[3]]);
            }
        }
        ColorSpace::ARGB => {
            for p in pixels[..count * 4].chunks_exact(4) {
                rgba.extend_from_slice(&[p[1], p[2], p[3], p[0]]);
            }
        }
        ColorSpace::Luma => {
            for &g in &pixels[..count] {
                rgba.extend_from_slice(&[g, g, g, 255]);
            }
        }
        ColorSpace::LumaA => {
            for p in pixels[..count * 2].chunks_exact(2) {
                rgba.extend_from_slice(&[p[0], p[0], p[0], p[1]]);
            }
        }
        other => return Err(format!("不支持的 HEIC 色彩空间：{other:?}")),
    }
    let img = image::RgbaImage::from_raw(w, h, rgba).ok_or_else(|| "HEIC 转 RGBA 失败".to_string())?;
    Ok(image::DynamicImage::ImageRgba8(img))
}

/// 解码图片为 RGBA8；`fit` 为 true 时等比缩放到不超过 400×480（不放大）。
fn decode_bytes(bytes: &[u8], fit: bool) -> Result<CoverPixels, String> {
    let img = if looks_like_heif(bytes) {
        decode_heic(bytes)?
    } else {
        image::load_from_memory(bytes).map_err(|e| format!("解码失败：{e}"))?
    };
    let (w, h) = (img.width(), img.height());
    if w == 0 || h == 0 || w > MAX_SOURCE_DIM || h > MAX_SOURCE_DIM || (w as u64) * (h as u64) > 40_000_000 {
        return Err(format!("图片尺寸异常：{w}x{h}"));
    }
    let img = if fit && (w > MAX_W || h > MAX_H) {
        img.resize(MAX_W, MAX_H, image::imageops::FilterType::CatmullRom)
    } else {
        img
    };
    let rgba = img.to_rgba8();
    let (width, height) = (rgba.width(), rgba.height());
    Ok(CoverPixels {
        rgba: rgba.into_raw(),
        width,
        height,
    })
}

fn write_cache(path: &Path, px: &CoverPixels) -> Result<(), String> {
    let rgb = image::RgbImage::from_raw(px.width, px.height, rgb_from_rgba(&px.rgba))
        .ok_or_else(|| "缓存编码缓冲不匹配".to_string())?;
    let mut buf: Vec<u8> = Vec::new();
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, JPEG_QUALITY);
    enc.encode(rgb.as_raw(), px.width, px.height, image::ExtendedColorType::Rgb8)
        .map_err(|e| format!("JPEG 编码失败：{e}"))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建缓存目录失败：{e}"))?;
    }
    let tmp = path.with_extension(format!("jpg.tmp{}", std::process::id()));
    fs::write(&tmp, &buf).map_err(|e| format!("写缓存临时文件失败：{e}"))?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("替换缓存文件失败：{e}"));
    }
    Ok(())
}

fn rgb_from_rgba(rgba: &[u8]) -> Vec<u8> {
    let mut rgb = Vec::with_capacity(rgba.len() / 4 * 3);
    for p in rgba.chunks_exact(4) {
        rgb.extend_from_slice(&p[..3]);
    }
    rgb
}

/// 归一化封面 URL：去空白、去 fragment、去 query；支持 `http://` / `https://` 与 `//` 协议相对地址。
pub fn normalize_url(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let s = s.split('#').next().unwrap_or(s);
    let s = s.split('?').next().unwrap_or(s);
    let s = s.trim();
    let s = if let Some(rest) = s.strip_prefix("//") {
        format!("https://{rest}")
    } else {
        s.to_string()
    };
    let scheme_len = if s.starts_with("https://") {
        8
    } else if s.starts_with("http://") {
        7
    } else {
        return None;
    };
    if s.len() > 2048 {
        return None;
    }
    if s.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return None;
    }
    let rest = &s[scheme_len..];
    let host_end = rest.find('/').unwrap_or(rest.len());
    let host = &rest[..host_end];
    if host.is_empty()
        || host.len() > 255
        || !host.contains('.')
        || host.starts_with('.')
        || host.ends_with('.')
    {
        return None;
    }
    // 必须有非空路径（query 已去掉）
    if rest.len() <= host_end + 1 {
        return None;
    }
    Some(s)
}

/// 磁盘缓存文件名：去掉 query 后的 URL 的 64 位 FNV-1a 十六进制 + `.jpg`。
pub fn cache_filename(url: &str) -> String {
    format!("{:016x}.jpg", fnv1a64(url.as_bytes()))
}

pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_normalization() {
        assert_eq!(
            normalize_url(" https://p3.example.com/cover/abc.jpeg?x-sign=1&x-expires=2#frag ").as_deref(),
            Some("https://p3.example.com/cover/abc.jpeg")
        );
        assert_eq!(
            normalize_url("//p3.example.com/a.jpg").as_deref(),
            Some("https://p3.example.com/a.jpg")
        );
        assert_eq!(
            normalize_url("http://p3.example.com/a.jpg").as_deref(),
            Some("http://p3.example.com/a.jpg")
        );
        assert_eq!(normalize_url(""), None);
        assert_eq!(normalize_url("ftp://p3.example.com/a.jpg"), None);
        assert_eq!(normalize_url("https://short"), None);
        assert_eq!(normalize_url("https://p3.example.com/a b.jpg"), None);
        // query 不同但基础 URL 相同 → 同一个缓存文件名
        assert_eq!(
            cache_filename(&normalize_url("https://p3.example.com/a.jpg?x=1").unwrap()),
            cache_filename(&normalize_url("https://p3.example.com/a.jpg?x=2").unwrap())
        );
        assert_eq!(cache_filename("https://p3.example.com/a.jpg").len(), 20);
    }

    #[test]
    fn decode_resize_and_cache_roundtrip() {
        // 生成 800×1000 的测试 PNG
        let src = image::RgbImage::from_fn(800, 1000, |x, y| image::Rgb([(x % 256) as u8, (y % 256) as u8, 128]));
        let mut png = Vec::new();
        {
            let mut cursor = std::io::Cursor::new(&mut png);
            image::DynamicImage::ImageRgb8(src)
                .write_to(&mut cursor, image::ImageFormat::Png)
                .unwrap();
        }

        let px = decode_bytes(&png, true).expect("decode ok");
        assert!(px.width <= MAX_W && px.height <= MAX_H);
        // 800×1000 等比缩放到 400×480 内 → 384×480
        assert_eq!((px.width, px.height), (384, 480));
        assert_eq!(px.rgba.len(), (384 * 480 * 4) as usize);

        // 小图不放大
        let small = image::RgbImage::from_fn(120, 160, |_, _| image::Rgb([10, 20, 30]));
        let mut small_png = Vec::new();
        {
            let mut cursor = std::io::Cursor::new(&mut small_png);
            image::DynamicImage::ImageRgb8(small)
                .write_to(&mut cursor, image::ImageFormat::Png)
                .unwrap();
        }
        let small_px = decode_bytes(&small_png, true).expect("decode ok");
        assert_eq!((small_px.width, small_px.height), (120, 160));

        // 写缓存 → 从缓存读回
        let dir = std::env::temp_dir().join(format!("hongguo-cover-test-{}", std::process::id()));
        let path = dir.join(cache_filename("https://p3.example.com/test.jpg"));
        write_cache(&path, &px).expect("write cache");
        let bytes = fs::read(&path).expect("read cache");
        assert!(bytes.starts_with(&[0xff, 0xd8]), "缓存应为 JPEG");
        let cached = decode_bytes(&bytes, false).expect("decode cache");
        assert_eq!((cached.width, cached.height), (384, 480));
        let _ = fs::remove_dir_all(&dir);

        // 垃圾数据必须报错而不是 panic
        assert!(decode_bytes(b"not an image", true).is_err());
    }
}
