//! 数据目录与本地持久化（M1）。
//!
//! 数据目录固定为 `%LOCALAPPDATA%\HongguoRust\data`；不读取、不写入旧客户端目录
//! `%LOCALAPPDATA%\HongguoNative\data`。所有写入均为「临时文件 + 原子重命名」。

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// crate 名称，供启动自检展示。
pub const CRATE_NAME: &str = "hg-store";

/// 应用数据根目录名（`%LOCALAPPDATA%\HongguoRust`）。
pub const APP_DIR: &str = "HongguoRust";
/// 数据子目录名（`%LOCALAPPDATA%\HongguoRust\data`）。
pub const DATA_DIR: &str = "data";
/// 旧客户端数据目录名：仅用于文档说明与测试断言，本 crate 绝不访问它。
pub const LEGACY_APP_DIR: &str = "HongguoNative";
/// 匿名播放签名设备身份文件名（对应匿名设备注册返回的 `device_id/iid/cdid`）。
pub const DEVICE_IDENTITY_FILE: &str = "playback-thl-device.json";

const MAX_DEVICE_FILE_BYTES: u64 = 4096;

#[derive(Debug)]
pub enum StoreError {
    NoLocalAppData,
    Io { path: PathBuf, source: std::io::Error },
    Json { path: PathBuf, source: serde_json::Error },
    InvalidIdentity,
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::NoLocalAppData => write!(f, "环境变量 LOCALAPPDATA 未设置，无法确定数据目录"),
            StoreError::Io { path, source } => write!(f, "读写失败 {}: {source}", path.display()),
            StoreError::Json { path, source } => write!(f, "JSON 解析失败 {}: {source}", path.display()),
            StoreError::InvalidIdentity => write!(f, "设备身份文件无效"),
        }
    }
}

impl std::error::Error for StoreError {}

/// 默认数据目录：`%LOCALAPPDATA%\HongguoRust\data`（不创建目录）。
pub fn data_dir() -> Result<PathBuf, StoreError> {
    let base = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or(StoreError::NoLocalAppData)?;
    Ok(base.join(APP_DIR).join(DATA_DIR))
}

/// 匿名设备身份：THL 签名所需的注册设备标识（非账号凭据）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceIdentity {
    pub device_id: String,
    pub iid: String,
    pub cdid: String,
}

impl DeviceIdentity {
    /// 协议校验：device_id / iid 为 5–30 位数字，cdid 长度 1–64 且不含控制字符。
    pub fn is_valid(&self) -> bool {
        fn digits(value: &str, min: usize, max: usize) -> bool {
            (min..=max).contains(&value.len())
                && value.bytes().all(|b| b.is_ascii_digit())
                && !value.bytes().all(|b| b == b'0')
        }
        digits(&self.device_id, 5, 30)
            && digits(&self.iid, 5, 30)
            && !self.cdid.is_empty()
            && self.cdid.len() <= 64
            && !self.cdid.chars().any(|c| c.is_control())
    }
}

/// 本地数据存储句柄。只操作构造时给定的目录。
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    /// 打开默认数据目录（不存在则创建）。
    pub fn open() -> Result<Self, StoreError> {
        let root = data_dir()?;
        Self::open_at(root)
    }

    /// 打开指定目录（不存在则创建）。测试时使用。
    pub fn open_at(root: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let root = root.into();
        if !root.is_absolute() {
            return Err(StoreError::Io {
                path: root,
                source: std::io::Error::new(std::io::ErrorKind::InvalidInput, "数据目录必须是绝对路径"),
            });
        }
        fs::create_dir_all(&root).map_err(|source| StoreError::Io { path: root.clone(), source })?;
        Ok(Self { root })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    /// 读取 JSON 文件；不存在返回 `Ok(None)`。
    pub fn read_json<T: DeserializeOwned>(&self, name: &str) -> Result<Option<T>, StoreError> {
        let path = self.path(name);
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(StoreError::Io { path, source }),
        };
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|source| StoreError::Json { path, source })
    }

    /// 原子写入 JSON（先写 `.tmp` 并 fsync，再重命名覆盖）。
    pub fn write_json<T: Serialize>(&self, name: &str, value: &T) -> Result<(), StoreError> {
        let path = self.path(name);
        let tmp = self.path(&format!("{name}.tmp"));
        let data = serde_json::to_vec(value).map_err(|source| StoreError::Json { path: path.clone(), source })?;
        let mut file = fs::File::create(&tmp).map_err(|source| StoreError::Io { path: tmp.clone(), source })?;
        file.write_all(&data).map_err(|source| StoreError::Io { path: tmp.clone(), source })?;
        file.sync_all().map_err(|source| StoreError::Io { path: tmp.clone(), source })?;
        drop(file);
        fs::rename(&tmp, &path).map_err(|source| StoreError::Io { path, source })
    }

    /// 读取设备身份；文件不存在、过大或校验失败均返回 `None`（由调用方重新注册并覆盖）。
    pub fn load_device_identity(&self) -> Option<DeviceIdentity> {
        let path = self.path(DEVICE_IDENTITY_FILE);
        let meta = fs::metadata(&path).ok()?;
        if !meta.is_file() || meta.len() > MAX_DEVICE_FILE_BYTES {
            return None;
        }
        let bytes = fs::read(&path).ok()?;
        let identity: DeviceIdentity = serde_json::from_slice(&bytes).ok()?;
        identity.is_valid().then_some(identity)
    }

    pub fn save_device_identity(&self, identity: &DeviceIdentity) -> Result<(), StoreError> {
        if !identity.is_valid() {
            return Err(StoreError::InvalidIdentity);
        }
        self.write_json(DEVICE_IDENTITY_FILE, identity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(tag: &str) -> Store {
        let dir = std::env::temp_dir().join(format!(
            "hg-store-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        Store::open_at(&dir).unwrap()
    }

    #[test]
    fn default_data_dir_is_under_hongguo_rust() {
        if std::env::var_os("LOCALAPPDATA").is_none() {
            return;
        }
        let dir = data_dir().unwrap();
        assert!(dir.ends_with(Path::new(APP_DIR).join(DATA_DIR)));
        assert!(!dir.to_string_lossy().contains(LEGACY_APP_DIR));
    }

    #[test]
    fn identity_roundtrip_and_validation() {
        let store = temp_store("identity");
        let id = DeviceIdentity {
            device_id: "577665962177337".into(),
            iid: "577665962378041".into(),
            cdid: "497b84f0-79d7-401d-9c3f-0dea6f4021e3".into(),
        };
        assert!(id.is_valid());
        store.save_device_identity(&id).unwrap();
        assert_eq!(store.load_device_identity().unwrap(), id);
        assert!(store.path(DEVICE_IDENTITY_FILE).is_file());
        assert!(!store.path(&format!("{DEVICE_IDENTITY_FILE}.tmp")).exists());

        let bad = DeviceIdentity { device_id: "abc".into(), ..id.clone() };
        assert!(!bad.is_valid());
        assert!(matches!(store.save_device_identity(&bad), Err(StoreError::InvalidIdentity)));
        let _ = fs::remove_dir_all(store.root());
    }

    #[test]
    fn invalid_identity_file_is_rejected() {
        let store = temp_store("invalid");
        fs::write(store.path(DEVICE_IDENTITY_FILE), b"{\"device_id\":\"1\"}").unwrap();
        assert!(store.load_device_identity().is_none());
        fs::write(store.path(DEVICE_IDENTITY_FILE), vec![b'x'; (MAX_DEVICE_FILE_BYTES + 1) as usize]).unwrap();
        assert!(store.load_device_identity().is_none());
        let _ = fs::remove_dir_all(store.root());
    }
}
