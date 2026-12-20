#![recursion_limit = "256"]
//! 账号协议（M4/M5）：红果 Web 扫码登录、手机号短信登录与 Windows DPAPI 会话/设备持久化。
//!
//! 当前范围：
//! - 扫码登录：`https://hongguoduanju.com` 的 `get_qrcode` → `check_qrconnect` → 同源兑换 →
//!   `passport/account/info/v2` 身份核验，全程纯 Rust（`reqwest` + 手动 cookie jar）。
//! - 二维码位图在本地编码（`qrcode` crate），不请求第三方图片服务。
//! - 会话使用 Windows DPAPI 加密保存到数据目录 `account-session.dpapi`，30 天有效。
//!
//! - 手机号短信登录（M5）：账号设备一次性注册（TTEncrypt 线格式，参考实现许可见
//!   `vendor/LICENSE.ssovit`）、Passport 请求签名（X-Gorgon / X-Helios / X-Ladon / X-Medusa）、
//!   已签名独立账号会话与短信验证码/续接验证状态机；设备上下文以 DPAPI 保存到
//!   `account-device.dpapi`，设备注册有独占锁与持久标记防止重复注册。
//!
//! - 需要账号签名的云业务（`cloud`）：云收藏、云历史与进度同步、追更、预约；写操作先写入
//!   DPAPI 加密的本地记账文件，再单次发送，不自动重试，未确认结果需通过只读读回核对。

pub mod cloud;
mod dpapi;
pub mod device;
mod http;
mod net;
mod qr;
mod qrimg;
mod session;
pub mod sign;
mod sign_tables;
pub mod sms;
pub mod transport;
pub mod tt_encrypt;

pub use cloud::{
    classify_response, favorite_change, favorite_pending, favorite_reconcile, fetch_favorites, fetch_following,
    fetch_history_list, fetch_reservations, following_change, following_pending, following_reconcile,
    new_request_id, progress_commit, progress_preview, reservation_change, reservation_pending,
    reservation_reconcile, FavoriteItem, FavoritesPage, FollowingAlbum, FollowingPage, FollowingSeries,
    HistoryEntry, HistoryListPage, MembershipReceipt, ProgressLocal, ProgressOutcome, RemotePoint,
    ReservationItem, ReservationPage,
};
pub use device::{initialize_for_login, DeviceError, InitOutcome, DEVICE_FILE};
pub use http::{new_session, HttpTransport};
pub use sms::{mixed, AccountFlow, SmsError, SmsStatus, SmsTransport, Verification};
pub use transport::AccountTransport;
pub use qr::{
    callback_address, parse_account_identity, parse_response, parse_start_value, start_parameters,
    valid_credentials, Clock, PollOutcome, QrAccount, QrChallenge, QrCredentials, QrError, QrPhase, QrSession,
    QrSnapshot, QrTransport, SystemClock, IDENTITY_PATH, LOGIN_COOKIE_NAMES, MAX_BODY, ORIGIN, POLL_PATH, START_PATH,
    USER_AGENT,
};
pub use qrimg::{render_qr_rgba, QrImage};
pub use session::{
    clear_session, load_session, save_session, session_binding, AccountSession, LoadOutcome, SESSION_FILE,
    SESSION_TTL_SECS,
};

/// crate 名称，供启动自检展示。
pub const CRATE_NAME: &str = "hg-account";
