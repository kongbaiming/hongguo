//! 登录会话的 Windows DPAPI 加密持久化（对应旧 `phone_account_session.py`）。
//!
//! 文件固定为数据目录下的 `account-session.dpapi`，内容为 DPAPI（当前 Windows 用户范围，
//! `CRYPTPROTECT_UI_FORBIDDEN`）加密后的 JSON：
//! `{version:1, remember:true, device, created, uid, name, token, cookies}`。
//! 会话有效期 30 天；缺失/损坏/过期/设备绑定不符时清除并按情况给出固定提示。

use crate::qr::{fail, valid_cookie_name, valid_secret, LOGIN_COOKIE_NAMES, QrError};
use hg_store::Store;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub const SESSION_FILE: &str = "account-session.dpapi";
const SESSION_TMP_FILE: &str = "account-session.tmp";
const BINDING_FILE: &str = "account-session.binding";
pub const SESSION_TTL_SECS: f64 = 30.0 * 24.0 * 3600.0;
const SESSION_LIMIT: usize = 1024 * 1024;
const MAX_COOKIE_COUNT: usize = 80;

/// 已核验的登录会话（内存表示；不实现明文 Debug）。
#[derive(Clone, PartialEq)]
pub struct AccountSession {
    pub uid: String,
    pub name: String,
    pub token: String,
    pub cookies: Vec<(String, String)>,
    pub created: f64,
}

impl std::fmt::Debug for AccountSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountSession")
            .field("uid", &"<已隐藏>")
            .field("name", &self.name)
            .field("token", &"<已隐藏>")
            .field("cookies", &format_args!("<{} 项已隐藏>", self.cookies.len()))
            .field("created", &self.created)
            .finish()
    }
}

/// 启动恢复结果。
#[derive(Clone, Debug)]
pub enum LoadOutcome {
    /// 没有保存过登录。
    Missing,
    /// 文件存在但用户关闭了记住登录（旧格式兼容）。
    RememberDisabled,
    /// 成功恢复。
    Restored(AccountSession),
    /// 无法恢复（已清除），附带固定提示文案。
    Notice(String),
}

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn session_path(store: &Store) -> PathBuf {
    store.path(SESSION_FILE)
}

fn binding_digest(parts: &[&str]) -> String {
    let payload = serde_json::to_string(parts).unwrap_or_default();
    let digest = Sha256::digest(payload.as_bytes());
    hex::encode(digest)
}

fn valid_binding_seed(seed: &str) -> bool {
    seed.len() == 32
        && seed
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn binding_seed(store: &Store) -> Option<String> {
    if let Ok(Some(seed)) = store.read_json::<String>(BINDING_FILE) {
        if valid_binding_seed(&seed) {
            return Some(seed);
        }
    }
    let seed = uuid::Uuid::new_v4().simple().to_string();
    if store.write_json(BINDING_FILE, &seed).is_ok() {
        return Some(seed);
    }
    if let Ok(Some(seed)) = store.read_json::<String>(BINDING_FILE) {
        if valid_binding_seed(&seed) {
            return Some(seed);
        }
    }
    None
}

/// 会话绑定摘要：
/// - 优先使用稳定的账号设备身份（`account-device.dpapi` 中的 `device_id/iid`）：
///   `sha256(["8662", device_id, iid])`；
/// - 无账号设备时使用数据目录内独立持久化的随机会话绑定种子：`sha256(["8662", "session", seed])`；
/// - 种子也无法读写时退回占位摘要 `sha256(["8662", "local", "local"])`。
///
/// 不再使用 `playback-thl-device.json`：播放匿名设备身份会在播放接口刷新身份时轮换，
/// 若用于会话绑定会导致正常保存的会话在重启后无法恢复。
pub fn session_binding(store: &Store) -> String {
    if let Ok(Some(context)) = crate::device::load_device_context(&store.path(crate::device::DEVICE_FILE)) {
        if let (Some(device_id), Some(iid)) = (context.params.get("device_id"), context.params.get("iid")) {
            return binding_digest(&["8662", device_id.as_str(), iid.as_str()]);
        }
    }
    match binding_seed(store) {
        Some(seed) => binding_digest(&["8662", "session", seed.as_str()]),
        None => binding_digest(&["8662", "local", "local"]),
    }
}

fn validate_session(session: &AccountSession, strict_uid: bool) -> Result<(), ()> {
    let uid_ok = if strict_uid {
        crate::qr::verify_uid(&session.uid)
    } else {
        let b = session.uid.as_bytes();
        (5..=30).contains(&b.len()) && b.iter().all(|c| c.is_ascii_digit()) && b.iter().any(|c| *c != b'0')
    };
    if !uid_ok {
        return Err(());
    }
    if session.name.chars().count() > 100 {
        return Err(());
    }
    if session.token.len() > 8192 {
        return Err(());
    }
    if session.cookies.len() > MAX_COOKIE_COUNT {
        return Err(());
    }
    let mut has_session_cookie = false;
    for (name, value) in &session.cookies {
        if !valid_cookie_name(name) || value.len() > 8192 || value.contains('\r') || value.contains('\n') {
            return Err(());
        }
        if LOGIN_COOKIE_NAMES.contains(&name.as_str()) && !value.is_empty() && valid_secret(value)
            && matches!(name.as_str(), "sessionid" | "sessionid_ss" | "sid_tt")
        {
            has_session_cookie = true;
        }
    }
    if session.token.is_empty() && !has_session_cookie {
        return Err(());
    }
    Ok(())
}

fn write_encrypted(store: &Store, value: &Value, limit: usize) -> Result<(), QrError> {
    let raw = serde_json::to_vec(value).map_err(|_| fail("登录会话保存失败"))?;
    if raw.is_empty() || raw.len() > limit {
        return Err(fail("登录会话保存失败"));
    }
    let encrypted = crate::dpapi::protect(&raw).ok_or_else(|| fail("登录会话保存失败"))?;
    let path = session_path(store);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|_| fail("登录会话保存失败"))?;
    }
    let tmp = store.path(SESSION_TMP_FILE);
    let write_result = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(&encrypted)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, &path)
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&tmp);
        return Err(fail("登录会话保存失败"));
    }
    Ok(())
}

/// 保存登录会话：先校验，再 DPAPI 加密写入临时文件 + 原子重命名。
pub fn save_session(store: &Store, session: &AccountSession, binding: &str) -> Result<(), QrError> {
    if !session.created.is_finite() {
        return Err(fail("登录会话保存失败"));
    }
    validate_session(session, true).map_err(|_| fail("登录会话保存失败"))?;
    let mut cookies = Map::new();
    for (name, value) in &session.cookies {
        cookies.insert(name.clone(), Value::String(value.clone()));
    }
    let value = json!({
        "version": 1,
        "remember": true,
        "device": binding,
        "created": session.created,
        "uid": session.uid,
        "name": session.name,
        "token": session.token,
        "cookies": Value::Object(cookies),
    });
    write_encrypted(store, &value, SESSION_LIMIT)
}

/// 清除本机保存的会话；删除失败时原子覆盖为 `remember:false`，避免残留可读凭据。
pub fn clear_session(store: &Store) {
    let path = session_path(store);
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            let value = json!({"version": 1, "remember": false});
            let _ = write_encrypted(store, &value, 4096);
        }
    }
}

/// 启动恢复：校验文件大小、DPAPI、版本、TTL、设备绑定与字段规则。
pub fn load_session(store: &Store, binding: &str) -> LoadOutcome {
    let path = session_path(store);
    if !path.exists() {
        return LoadOutcome::Missing;
    }
    let invalid = || LoadOutcome::Notice("无法恢复本机保存的登录，请重新登录。".to_string());
    let fail_invalid = |store: &Store| {
        clear_session(store);
        invalid()
    };
    let meta = match fs::metadata(&path) {
        Ok(m) if m.is_file() && m.len() <= (SESSION_LIMIT + 4096) as u64 => m,
        _ => return fail_invalid(store),
    };
    let _ = meta;
    let raw = match fs::read(&path) {
        Ok(b) => b,
        Err(_) => return fail_invalid(store),
    };
    let decrypted = match crate::dpapi::unprotect(&raw) {
        Some(d) if !d.is_empty() && d.len() <= SESSION_LIMIT => d,
        _ => return fail_invalid(store),
    };
    let parsed: Result<Value, _> = serde_json::from_slice(&decrypted);
    let value = match parsed {
        Ok(v) if v.is_object() => v,
        _ => return fail_invalid(store),
    };
    if value.get("version").and_then(Value::as_i64) != Some(1) {
        return fail_invalid(store);
    }
    let remember = match value.get("remember").and_then(Value::as_bool) {
        Some(b) => b,
        None => return fail_invalid(store),
    };
    if !remember {
        return LoadOutcome::RememberDisabled;
    }
    let created = value.get("created").and_then(Value::as_f64);
    let now = now_unix();
    let created = match created {
        Some(c) if c.is_finite() && now - c >= 0.0 && now - c < SESSION_TTL_SECS => c,
        Some(_) => {
            clear_session(store);
            return LoadOutcome::Notice("本机保存的登录已过期，请重新登录。".to_string());
        }
        None => return fail_invalid(store),
    };
    if value.get("device").and_then(Value::as_str) != Some(binding) {
        return fail_invalid(store);
    }
    let uid = value.get("uid").and_then(Value::as_str).unwrap_or("").to_string();
    let name = value.get("name").and_then(Value::as_str).unwrap_or("").to_string();
    let token = value.get("token").and_then(Value::as_str).unwrap_or("").to_string();
    let Some(cookie_obj) = value.get("cookies").and_then(Value::as_object) else {
        return fail_invalid(store);
    };
    if cookie_obj.len() > MAX_COOKIE_COUNT {
        return fail_invalid(store);
    }
    let mut cookies: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in cookie_obj {
        let Some(s) = v.as_str() else { return fail_invalid(store) };
        if !valid_cookie_name(k) || s.len() > 8192 || s.contains('\r') || s.contains('\n') {
            return fail_invalid(store);
        }
        cookies.insert(k.to_string(), s.to_string());
    }
    let session = AccountSession {
        uid,
        name,
        token,
        cookies: cookies.into_iter().collect(),
        created,
    };
    if validate_session(&session, false).is_err() {
        return fail_invalid(store);
    }
    LoadOutcome::Restored(session)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hg_store::DeviceIdentity;

    fn temp_store(tag: &str) -> Store {
        let dir = std::env::temp_dir().join(format!(
            "hg-account-test-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        Store::open_at(&dir).unwrap()
    }

    fn sample() -> AccountSession {
        AccountSession {
            uid: "123456789".into(),
            name: "小红果".into(),
            token: "tok-secret".into(),
            cookies: vec![("sessionid".into(), "sid-value".into()), ("uid_tt".into(), "u1".into())],
            created: now_unix(),
        }
    }

    #[test]
    fn save_load_roundtrip_and_no_plaintext_on_disk() {
        let store = temp_store("roundtrip");
        let binding = session_binding(&store);
        let s = sample();
        save_session(&store, &s, &binding).unwrap();
        let raw = fs::read(store.path(SESSION_FILE)).unwrap();
        assert!(!raw.is_empty());
        assert!(!raw.windows(9).any(|w| w == b"123456789"), "DPAPI output must not contain plaintext uid");
        assert!(!raw.windows(10).any(|w| w == b"tok-secret"), "DPAPI output must not contain plaintext token");
        match load_session(&store, &binding) {
            LoadOutcome::Restored(got) => {
                assert_eq!(got.uid, s.uid);
                assert_eq!(got.name, s.name);
                assert_eq!(got.token, s.token);
                assert_eq!(got.cookies, s.cookies);
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
        assert!(!store.path(SESSION_TMP_FILE).exists());
        // 覆盖保存应原子替换旧会话
        let mut updated = s.clone();
        updated.name = "红果新昵称".into();
        updated.created = now_unix();
        save_session(&store, &updated, &binding).unwrap();
        match load_session(&store, &binding) {
            LoadOutcome::Restored(got) => {
                assert_eq!(got.name, "红果新昵称");
                // JSON 浮点往返可能有 1 ULP 误差
                assert!((got.created - updated.created).abs() < 1e-6);
            }
            other => panic!("unexpected outcome after overwrite: {other:?}"),
        }
        clear_session(&store);
        assert!(!store.path(SESSION_FILE).exists());
        assert!(matches!(load_session(&store, &binding), LoadOutcome::Missing));
        let _ = fs::remove_dir_all(store.root());
    }

    #[test]
    fn binding_mismatch_and_expired_are_cleared() {
        let store = temp_store("binding");
        let binding = session_binding(&store);
        let s = sample();
        save_session(&store, &s, &binding).unwrap();
        assert!(matches!(load_session(&store, "other-binding"), LoadOutcome::Notice(_)));
        assert!(!store.path(SESSION_FILE).exists());

        let mut old = sample();
        old.created = now_unix() - SESSION_TTL_SECS - 10.0;
        save_session(&store, &old, &binding).unwrap();
        match load_session(&store, &binding) {
            LoadOutcome::Notice(msg) => assert_eq!(msg, "本机保存的登录已过期，请重新登录。"),
            other => panic!("unexpected: {other:?}"),
        }
        assert!(!store.path(SESSION_FILE).exists());

        // 播放匿名设备身份轮换不应改变会话绑定，也不应使已保存会话失效
        let store2 = temp_store("device");
        let b1 = session_binding(&store2);
        save_session(&store2, &sample(), &b1).unwrap();
        store2
            .save_device_identity(&DeviceIdentity {
                device_id: "577665962177337".into(),
                iid: "577665962378041".into(),
                cdid: "497b84f0-79d7-401d-9c3f-0dea6f4021e3".into(),
            })
            .unwrap();
        let b2 = session_binding(&store2);
        assert_eq!(b1, b2);
        assert!(matches!(load_session(&store2, &b2), LoadOutcome::Restored(_)));
        let _ = fs::remove_dir_all(store.root());
        let _ = fs::remove_dir_all(store2.root());
    }

    #[test]
    fn binding_prefers_stable_account_device_context() {
        let store = temp_store("acctbinding");
        let seed_binding = session_binding(&store);
        assert!(store.path(BINDING_FILE).is_file());

        let state = json!({
            "schema": 1,
            "params": {
                "aid": "8662",
                "device_id": "123456789",
                "iid": "987654321",
            },
            "device_token": "",
            "cookies": {},
            "user_agent": "test-agent",
        });
        let encrypted = crate::dpapi::protect(&serde_json::to_vec(&state).unwrap()).unwrap();
        fs::write(store.path(crate::device::DEVICE_FILE), encrypted).unwrap();

        let b1 = session_binding(&store);
        let b2 = session_binding(&store);
        assert_eq!(b1, b2);
        assert_ne!(b1, seed_binding);

        // 播放匿名设备身份轮换不影响账号设备绑定
        store
            .save_device_identity(&DeviceIdentity {
                device_id: "577665962177337".into(),
                iid: "577665962378041".into(),
                cdid: "497b84f0-79d7-401d-9c3f-0dea6f4021e3".into(),
            })
            .unwrap();
        assert_eq!(session_binding(&store), b1);

        save_session(&store, &sample(), &b1).unwrap();
        assert!(matches!(load_session(&store, &b1), LoadOutcome::Restored(_)));
        let _ = fs::remove_dir_all(store.root());
    }

    /// 仅用于隔离数据目录下的界面验证：以环境变量 `HG_FIXTURE_STORE` 指定的数据目录写入一条
    /// 合成会话（不触碰真实用户数据目录），供 UI 验证「恢复登录 / 已登录账号卡 / 退出登录」。
    #[test]
    #[ignore]
    fn write_ui_fixture_session() {
        let Some(dir) = std::env::var_os("HG_FIXTURE_STORE") else {
            return;
        };
        let store = Store::open_at(PathBuf::from(dir)).unwrap();
        let binding = session_binding(&store);
        let session = AccountSession {
            uid: "100000001".into(),
            name: "界面验证账号".into(),
            token: "fixture-token".into(),
            cookies: vec![("sessionid".into(), "fixture-session".into())],
            created: now_unix(),
        };
        save_session(&store, &session, &binding).unwrap();
        match load_session(&store, &binding) {
            LoadOutcome::Restored(s) => assert_eq!(s.uid, session.uid),
            other => panic!("fixture restore failed: {other:?}"),
        }
    }

    #[test]
    fn corrupted_file_is_rejected_and_removed() {
        let store = temp_store("corrupt");
        let binding = session_binding(&store);
        fs::write(store.path(SESSION_FILE), b"not-a-dpapi-blob").unwrap();
        assert!(matches!(load_session(&store, &binding), LoadOutcome::Notice(_)));
        assert!(!store.path(SESSION_FILE).exists());
        let _ = fs::remove_dir_all(store.root());
    }
}
