//! 媒体缓存维护策略：
//! - 普通在线播放缓存 `media\*.mp4` 按最近访问时间（LRU）清理，默认总上限 1 GiB；
//! - `offline.json` 引用的离线缓存文件与当前正在播放的缓存文件永不清理；
//! - `media-tmp\*.enc` 中超过 6 小时的下载残留临时文件会被清理；
//! - 缓存命中/开始播放时刷新访问时间，保证 LRU 反映最近使用情况。

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub const MEDIA_CACHE_LIMIT_BYTES: u64 = 1024 * 1024 * 1024;
pub const TMP_TTL: Duration = Duration::from_secs(6 * 60 * 60);

#[derive(Clone, Debug, Default)]
pub struct CacheReport {
    pub media_files_before: usize,
    pub media_files_after: usize,
    pub media_bytes_after: u64,
    pub protected_files: usize,
    pub removed_files: usize,
    pub removed_bytes: u64,
    pub tmp_removed: usize,
    pub tmp_bytes_removed: u64,
}

#[derive(Clone, Debug, Default)]
pub struct CacheUsage {
    pub total_bytes: u64,
    pub total_files: usize,
    pub protected_files: usize,
    pub protected_bytes: u64,
    pub removable_bytes: u64,
}

fn safe_file_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && name.to_ascii_lowercase().ends_with(".mp4")
}

/// 读取 `offline.json` 中记录的离线缓存文件名（仅在缓存目录内、扩展名 .mp4 的文件名有效）。
pub fn offline_protected_files(root: &Path) -> HashSet<String> {
    let mut set = HashSet::new();
    let path = root.join("offline.json");
    let Ok(text) = fs::read_to_string(&path) else { return set };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else { return set };
    let Some(items) = v.as_array() else { return set };
    for item in items {
        if let Some(file) = item.get("file").and_then(|f| f.as_str()) {
            let name = file.trim();
            if safe_file_name(name) {
                set.insert(name.to_string());
            }
        }
    }
    set
}

fn protected_set(root: &Path, current_file: &str) -> HashSet<String> {
    let mut set = offline_protected_files(root);
    if safe_file_name(current_file) {
        set.insert(current_file.to_string());
    }
    set
}

struct CachedFile {
    name: String,
    path: PathBuf,
    len: u64,
    mtime: SystemTime,
}

fn list_media(root: &Path) -> Vec<CachedFile> {
    let dir = root.join("media");
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(&dir) else { return out };
    for entry in rd.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(|s| s.to_string()) else { continue };
        if !safe_file_name(&name) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        out.push(CachedFile { name, path, len: meta.len(), mtime });
    }
    out
}

/// 供界面展示的缓存占用统计。
pub fn usage(root: &Path, current_file: &str) -> CacheUsage {
    let protected = protected_set(root, current_file);
    let files = list_media(root);
    let mut u = CacheUsage::default();
    for f in files {
        u.total_bytes = u.total_bytes.saturating_add(f.len);
        u.total_files += 1;
        if protected.contains(&f.name) {
            u.protected_files += 1;
            u.protected_bytes = u.protected_bytes.saturating_add(f.len);
        } else {
            u.removable_bytes = u.removable_bytes.saturating_add(f.len);
        }
    }
    u
}

/// 执行一次缓存维护：先清理过期临时文件，再按 LRU 将普通播放缓存压到 `limit_bytes` 以内。
pub fn maintain(
    root: &Path,
    current_file: &str,
    limit_bytes: u64,
    tmp_ttl: Duration,
    now: SystemTime,
) -> CacheReport {
    let mut report = CacheReport::default();
    let protected = protected_set(root, current_file);

    // 1) 清理超过 TTL 的未完成下载临时文件
    let tmp_dir = root.join("media-tmp");
    if let Ok(rd) = fs::read_dir(&tmp_dir) {
        for entry in rd.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
            if !name.to_ascii_lowercase().ends_with(".enc") {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let age = now.duration_since(mtime).unwrap_or(Duration::ZERO);
            if age > tmp_ttl && fs::remove_file(&path).is_ok() {
                report.tmp_removed += 1;
                report.tmp_bytes_removed = report.tmp_bytes_removed.saturating_add(meta.len());
            }
        }
    }

    // 2) 普通播放缓存 LRU 清理（保护离线缓存与当前播放文件）
    let files = list_media(root);
    report.media_files_before = files.len();
    let mut total: u64 = files.iter().map(|f| f.len).sum();
    let mut removable: Vec<&CachedFile> = files.iter().filter(|f| !protected.contains(&f.name)).collect();
    report.protected_files = files.len().saturating_sub(removable.len());
    removable.sort_by(|a, b| a.mtime.cmp(&b.mtime).then_with(|| a.name.cmp(&b.name)));
    for f in removable {
        if total <= limit_bytes {
            break;
        }
        if fs::remove_file(&f.path).is_ok() {
            total = total.saturating_sub(f.len);
            report.removed_files += 1;
            report.removed_bytes = report.removed_bytes.saturating_add(f.len);
        }
    }
    report.media_files_after = files.len().saturating_sub(report.removed_files);
    report.media_bytes_after = total;
    report
}

/// 刷新文件最近访问/修改时间（Windows）。失败时静默忽略，不影响播放。
#[cfg(windows)]
pub fn touch_file(path: &Path) {
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    unsafe extern "system" {
        fn GetSystemTimeAsFileTime(lp: *mut FileTime);
        fn SetFileTime(
            h_file: *mut core::ffi::c_void,
            creation: *const FileTime,
            access: *const FileTime,
            write: *const FileTime,
        ) -> i32;
    }
    let Ok(f) = fs::OpenOptions::new().write(true).open(path) else { return };
    let mut ft = FileTime { low: 0, high: 0 };
    unsafe {
        GetSystemTimeAsFileTime(&mut ft);
        let _ = SetFileTime(f.as_raw_handle(), std::ptr::null(), &ft, &ft);
    }
}

#[cfg(not(windows))]
pub fn touch_file(_path: &Path) {}

/// 日志用只含数量与字节数的摘要（不输出文件名/路径）。
pub fn summary(report: &CacheReport) -> String {
    format!(
        "media_files={}->{} media_bytes={} removed={} removed_bytes={} protected={} tmp_removed={} tmp_bytes={}",
        report.media_files_before,
        report.media_files_after,
        report.media_bytes_after,
        report.removed_files,
        report.removed_bytes,
        report.protected_files,
        report.tmp_removed,
        report.tmp_bytes_removed
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_root(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("hg-cache-test-{}-{}-{}", std::process::id(), tag, n));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("media")).unwrap();
        fs::create_dir_all(dir.join("media-tmp")).unwrap();
        dir
    }

    fn write_file(path: &Path, bytes: usize) {
        fs::write(path, vec![7u8; bytes]).unwrap();
    }

    #[test]
    fn lru_removes_oldest_unprotected_and_keeps_current() {
        let root = temp_root("lru");
        let media = root.join("media");
        // 顺序写入三个文件，mtime 递增
        write_file(&media.join("old.mp4"), 1000);
        std::thread::sleep(Duration::from_millis(30));
        write_file(&media.join("mid.mp4"), 1000);
        std::thread::sleep(Duration::from_millis(30));
        write_file(&media.join("new.mp4"), 1000);
        // 保护 mid.mp4（模拟正在播放），上限 2000：应删除最旧的 old.mp4
        let r = maintain(&root, "mid.mp4", 2000, TMP_TTL, SystemTime::now());
        assert_eq!(r.removed_files, 1);
        assert_eq!(r.removed_bytes, 1000);
        assert!(!media.join("old.mp4").exists());
        assert!(media.join("mid.mp4").exists());
        assert!(media.join("new.mp4").exists());
        assert_eq!(r.media_bytes_after, 2000);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn offline_manifest_files_are_never_removed() {
        let root = temp_root("offline");
        let media = root.join("media");
        write_file(&media.join("offline_old.mp4"), 1000);
        std::thread::sleep(Duration::from_millis(30));
        write_file(&media.join("online_old.mp4"), 1000);
        std::thread::sleep(Duration::from_millis(30));
        write_file(&media.join("online_new.mp4"), 1000);
        fs::write(root.join("offline.json"), r#"[{"series_id":"1","file":"offline_old.mp4"}]"#).unwrap();
        let r = maintain(&root, "", 2000, TMP_TTL, SystemTime::now());
        assert_eq!(r.protected_files, 1);
        assert_eq!(r.removed_files, 1);
        assert!(media.join("offline_old.mp4").exists());
        assert!(media.join("online_old.mp4").exists() || media.join("online_new.mp4").exists());
        assert!(!media.join("online_old.mp4").exists());
        assert!(media.join("online_new.mp4").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn under_limit_keeps_everything_and_ignores_other_files() {
        let root = temp_root("under");
        let media = root.join("media");
        write_file(&media.join("a.mp4"), 500);
        write_file(&media.join("note.txt"), 5000);
        fs::create_dir_all(media.join("subdir")).unwrap();
        let r = maintain(&root, "", 4096, TMP_TTL, SystemTime::now());
        assert_eq!(r.removed_files, 0);
        assert_eq!(r.media_files_before, 1);
        assert!(media.join("a.mp4").exists());
        assert!(media.join("note.txt").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn stale_tmp_files_are_removed_fresh_kept() {
        let root = temp_root("tmp");
        let tmp = root.join("media-tmp");
        write_file(&tmp.join("stale.enc"), 300);
        let stale_mtime = fs::metadata(tmp.join("stale.enc")).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(60));
        write_file(&tmp.join("fresh.enc"), 400);
        write_file(&tmp.join("keep.txt"), 100);
        let now = stale_mtime + TMP_TTL + Duration::from_millis(30);
        let r = maintain(&root, "", MEDIA_CACHE_LIMIT_BYTES, TMP_TTL, now);
        assert_eq!(r.tmp_removed, 1);
        assert_eq!(r.tmp_bytes_removed, 300);
        assert!(!tmp.join("stale.enc").exists());
        assert!(tmp.join("fresh.enc").exists());
        assert!(tmp.join("keep.txt").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn usage_reports_removable_and_protected_bytes() {
        let root = temp_root("usage");
        let media = root.join("media");
        write_file(&media.join("p.mp4"), 700);
        write_file(&media.join("u.mp4"), 300);
        fs::write(root.join("offline.json"), r#"[{"file":"p.mp4"}]"#).unwrap();
        let u = usage(&root, "");
        assert_eq!(u.total_files, 2);
        assert_eq!(u.total_bytes, 1000);
        assert_eq!(u.protected_files, 1);
        assert_eq!(u.protected_bytes, 700);
        assert_eq!(u.removable_bytes, 300);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn touch_file_advances_mtime() {
        let root = temp_root("touch");
        let path = root.join("media").join("a.mp4");
        write_file(&path, 128);
        let before = fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(30));
        touch_file(&path);
        let after = fs::metadata(&path).unwrap().modified().unwrap();
        assert!(after > before, "touch should advance mtime");
        let _ = fs::remove_dir_all(&root);
    }
}
