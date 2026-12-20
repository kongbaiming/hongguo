//! 账号后台线程（`hg-acct`）：扫码登录/手机号短信登录状态机驱动、会话 DPAPI 持久化与退出登录。
//!
//! UI 线程只通过 `AcctCmd` 发送命令、通过 `Ev::Account` 接收事件；所有网络与磁盘操作都在
//! 本线程完成，不阻塞 Slint 事件循环。日志不输出二维码载荷、手机号、验证码、凭据、完整 UID
//! 或签名参数。

use crate::app_state::Ev;
use hg_account::{
    clear_session, favorite_change, favorite_pending, favorite_reconcile, fetch_favorites, fetch_following,
    fetch_history_list, fetch_reservations, following_change, following_pending, following_reconcile,
    initialize_for_login, load_session, new_request_id, new_session, progress_commit, progress_preview,
    render_qr_rgba, reservation_change, reservation_pending, reservation_reconcile, save_session, session_binding,
    AccountFlow, AccountSession, AccountTransport, FavoritesPage, FollowingPage, HistoryListPage, LoadOutcome,
    MembershipReceipt, ProgressLocal, ProgressOutcome, QrImage, QrPhase, QrSession, QrSnapshot, RemotePoint, SmsError,
    SmsStatus, SystemClock, Clock, DEVICE_FILE,
};
use hg_store::Store;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 已登录账号的展示信息（不含 token / cookie）。
#[derive(Clone, Debug)]
pub struct AccountInfo {
    pub uid: String,
    pub name: String,
}

/// 云业务写操作回执：`kind` 为 favorite / following / reservation；`series_id` 供界面定位剧集。
#[derive(Clone, Debug)]
pub struct CloudReceipt {
    pub kind: String,
    pub series_id: String,
    pub receipt: MembershipReceipt,
}

/// 预约分区合并结果（先离线分区、再在线分区）。
#[derive(Clone, Debug)]
pub struct ReservationBundle {
    pub items: Vec<hg_account::ReservationItem>,
    pub has_more: bool,
    pub unsupported_count: usize,
}

pub enum AcctCmd {
    StartQr,
    CancelQr,
    Logout,
    SmsSend {
        seq: u64,
        phone: String,
    },
    SmsLogin {
        seq: u64,
        phone: String,
        code: String,
    },
    SmsContinue {
        seq: u64,
    },
    CloudFavoritesList {
        seq: u64,
    },
    CloudHistoryList {
        seq: u64,
        offset: i64,
    },
    CloudFollowingList {
        seq: u64,
        cursor: String,
    },
    CloudReservationsList {
        seq: u64,
    },
    CloudFavoriteToggle {
        seq: u64,
        series_id: String,
        wanted: bool,
    },
    CloudFollowingToggle {
        seq: u64,
        series_id: String,
        following: bool,
    },
    CloudReservationToggle {
        seq: u64,
        series_id: String,
        item_id: String,
        reserved: bool,
    },
    CloudProgressPreview {
        seq: u64,
        local: ProgressLocal,
    },
    CloudProgressCommit {
        seq: u64,
        local: ProgressLocal,
        baseline: Option<RemotePoint>,
    },
    CloudPending {
        seq: u64,
    },
}

/// 短信状态事件：`seq` 存在表示由某次用户命令触发（用于清除 UI 忙碌态）；
/// `clear_error` 为真表示成功响应应清除旧错误；周期倒计时事件不改动错误提示。
pub struct SmsEvent {
    pub status: SmsStatus,
    pub error: Option<String>,
    pub clear_error: bool,
    pub seq: Option<u64>,
}

pub enum AcctEv {
    Qr {
        snapshot: QrSnapshot,
        image: Option<QrImage>,
    },
    LoggedIn {
        uid: String,
        name: String,
        notice: String,
    },
    LoggedOut {
        notice: String,
    },
    Sms(SmsEvent),
    CloudFavorites {
        seq: u64,
        result: Result<FavoritesPage, String>,
    },
    CloudHistory {
        seq: u64,
        offset: i64,
        result: Result<HistoryListPage, String>,
    },
    CloudFollowing {
        seq: u64,
        cursor: String,
        result: Result<FollowingPage, String>,
    },
    CloudReservations {
        seq: u64,
        result: Result<ReservationBundle, String>,
    },
    CloudReceipt {
        seq: u64,
        result: Result<CloudReceipt, String>,
    },
    CloudProgress {
        seq: u64,
        commit: bool,
        result: Result<ProgressOutcome, String>,
    },
    CloudPending {
        seq: u64,
        result: Result<Vec<CloudReceipt>, String>,
    },
}

/// 仅日志使用的 UID 脱敏：保留首尾各 2 位。
pub fn mask_uid(uid: &str) -> String {
    let chars: Vec<char> = uid.chars().collect();
    if chars.len() <= 4 {
        return "****".to_string();
    }
    let head: String = chars.iter().take(2).collect();
    let tail: String = chars.iter().skip(chars.len() - 2).collect();
    format!("{head}****{tail}")
}

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// 启动时从 `account-session.dpapi` 恢复登录态（不发起网络请求）。
pub fn restore(store: &Store) -> (Option<AccountInfo>, Option<String>) {
    let binding = session_binding(store);
    match load_session(store, &binding) {
        LoadOutcome::Restored(s) => {
            println!(
                "[m4] session restored: uid_mask={} name_chars={} cookies={}",
                mask_uid(&s.uid),
                s.name.chars().count(),
                s.cookies.len()
            );
            (Some(AccountInfo { uid: s.uid, name: s.name }), None)
        }
        LoadOutcome::Notice(msg) => {
            println!("[m4] session not restored: {msg}");
            (None, Some(msg))
        }
        LoadOutcome::Missing => {
            println!("[m4] session: none");
            (None, None)
        }
        LoadOutcome::RememberDisabled => (None, None),
    }
}

/// 启动账号后台线程；返回命令发送端。
pub fn spawn(store: Store, tx_ev: Sender<Ev>) -> Sender<AcctCmd> {
    let (tx, rx) = mpsc::channel::<AcctCmd>();
    if let Err(e) = std::thread::Builder::new()
        .name("hg-acct".into())
        .spawn(move || worker(rx, store, tx_ev))
    {
        eprintln!("[m4] 启动账号线程失败: {e}");
    }
    tx
}

fn valid_phone(phone: &str) -> bool {
    phone.len() == 11 && phone.starts_with('1') && phone.bytes().skip(1).all(|b| b.is_ascii_digit())
}

fn send_sms_status(
    tx: &Sender<Ev>,
    last_sms: &mut Option<SmsStatus>,
    status: SmsStatus,
    error: Option<String>,
    clear_error: bool,
    seq: Option<u64>,
) {
    *last_sms = Some(status.clone());
    let _ = tx.send(Ev::Account(AcctEv::Sms(SmsEvent { status, error, clear_error, seq })));
}

fn is_session_expired(e: &SmsError) -> bool {
    e.code() == Some("1009") && e.message().contains("会话已过期")
}

/// 非 favorites 的云接口返回会话过期时清除本机会话并通知界面回到未登录态。
fn expire_if_needed(
    store: &Store,
    sms: &mut AccountFlow<AccountTransport>,
    tx_ev: &Sender<Ev>,
    last_sms: &mut Option<SmsStatus>,
    err: &SmsError,
) {
    if !is_session_expired(err) {
        return;
    }
    clear_session(store);
    println!("[m6] cloud session expired: local session cleared");
    let status = sms.cancel();
    send_sms_status(tx_ev, last_sms, status, None, true, None);
    let _ = tx_ev.send(Ev::Account(AcctEv::LoggedOut {
        notice: "登录已过期，请重新登录".to_string(),
    }));
}

type ReconcileFn = fn(&mut AccountTransport, &Path, &str) -> Result<MembershipReceipt, SmsError>;

/// 写操作完成后，对非终态回执做一次只读核对；核对失败保留原回执（不重试写操作）。
fn reconcile_after(
    transport: &mut AccountTransport,
    device_path: &Path,
    receipt: MembershipReceipt,
    reconcile: ReconcileFn,
) -> Result<MembershipReceipt, SmsError> {
    if matches!(receipt.state.as_str(), "verified" | "rejected") {
        return Ok(receipt);
    }
    match reconcile(transport, device_path, &receipt.request_id) {
        Ok(updated) => Ok(updated),
        Err(e) if is_session_expired(&e) => Err(e),
        Err(_) => Ok(receipt),
    }
}

fn reconcile_pending(
    transport: &mut AccountTransport,
    device_path: &Path,
    base: MembershipReceipt,
    reconcile: ReconcileFn,
) -> Result<MembershipReceipt, SmsError> {
    match reconcile(transport, device_path, &base.request_id) {
        Ok(updated) => Ok(updated),
        Err(e) if is_session_expired(&e) => Err(e),
        Err(_) => Ok(base),
    }
}

fn fetch_reservation_bundle(transport: &mut AccountTransport) -> Result<ReservationBundle, SmsError> {
    let offline = fetch_reservations(transport, 0, false)?;
    let online = fetch_reservations(transport, 0, true)?;
    let mut items = offline.items.clone();
    items.extend(online.items.iter().cloned());
    let has_more = offline.has_more || online.has_more;
    let unsupported_count = offline.unsupported_count + online.unsupported_count;
    Ok(ReservationBundle { items, has_more, unsupported_count })
}

#[allow(clippy::too_many_arguments)]
fn finish_sms_login(
    store: &Store,
    sms: &mut AccountFlow<AccountTransport>,
    tx_ev: &Sender<Ev>,
    last_sms: &mut Option<SmsStatus>,
    last_sig: &mut String,
    last_log: &mut String,
    status: SmsStatus,
    seq: u64,
) {
    let uid = sms.uid().to_string();
    let name = sms.name().to_string();
    let token = sms.transport().token().to_string();
    let cookies = sms.transport().cookies().to_vec();
    let binding = session_binding(store);
    sms.transport_mut().apply_session(&uid, &token, &cookies);
    let sess = AccountSession {
        uid: uid.clone(),
        name: name.clone(),
        token,
        cookies,
        created: now_unix(),
    };
    let (notice, saved) = match save_session(store, &sess, &binding) {
        Ok(()) => (String::new(), true),
        Err(e) => (format!("登录成功，但本机保存失败（{e}）"), false),
    };
    println!(
        "[m5] sms login: ok uid_mask={} name_chars={} saved={}",
        mask_uid(&uid),
        name.chars().count(),
        saved
    );
    send_sms_status(tx_ev, last_sms, status, None, true, Some(seq));
    let _ = tx_ev.send(Ev::Account(AcctEv::LoggedIn { uid, name, notice }));
    last_sig.clear();
    last_log.clear();
}

fn worker(rx: Receiver<AcctCmd>, store: Store, tx_ev: Sender<Ev>) {
    let mut session: Option<QrSession> = None;
    let mut last_sig = String::new();
    let mut last_log = String::new();
    let clock = SystemClock;

    let device_path = store.path(DEVICE_FILE);
    let mut transport = AccountTransport::new(&device_path);
    let binding = session_binding(&store);
    if let LoadOutcome::Restored(saved) = load_session(&store, &binding) {
        transport.apply_session(&saved.uid, &saved.token, &saved.cookies);
        println!("[m6] cloud session injected: uid_mask={}", mask_uid(&saved.uid));
    }
    let mut sms = AccountFlow::new(transport);
    let mut last_sms: Option<SmsStatus> = None;

    loop {
        // 周期刷新短信倒计时/挑战过期状态（仅在状态变化时发送事件）。
        let current = sms.status();
        if last_sms.as_ref() != Some(&current) {
            send_sms_status(&tx_ev, &mut last_sms, current.clone(), None, false, None);
        }
        let sms_active = current.retry_after > 0 || current.verification.is_some();
        let wait_active = session.is_some() || sms_active;

        let cmd = if wait_active {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(c) => Some(c),
                Err(_) => break,
            }
        };

        match cmd {
            Some(AcctCmd::StartQr) => {
                if let Some(mut old) = session.take() {
                    old.cancel();
                }
                last_sig.clear();
                let mut s = new_session();
                let image = match s.start() {
                    Ok(challenge) => {
                        let remain = (challenge.expires_at - clock.unix()).max(0.0) as u32;
                        println!("[m4] qr started: expires_in={remain}s");
                        match render_qr_rgba(&challenge.text, 220) {
                            Ok(img) => Some(img),
                            Err(e) => {
                                eprintln!("[m4] qr render failed: {e}");
                                None
                            }
                        }
                    }
                    Err(e) => {
                        println!("[m4] qr start failed: {e}");
                        None
                    }
                };
                let snapshot = s.snapshot();
                emit_qr(&tx_ev, &mut last_sig, &mut last_log, snapshot, image);
                if s.is_closed() {
                    session = None;
                } else {
                    session = Some(s);
                }
            }
            Some(AcctCmd::CancelQr) => {
                if let Some(mut s) = session.take() {
                    s.cancel();
                    let snapshot = s.snapshot();
                    println!("[m4] qr cancelled");
                    emit_qr(&tx_ev, &mut last_sig, &mut last_log, snapshot, None);
                }
                last_sig.clear();
            }
            Some(AcctCmd::Logout) => {
                if let Some(mut s) = session.take() {
                    s.cancel();
                }
                clear_session(&store);
                println!("[m4] logged out: local session cleared");
                last_sig.clear();
                last_log.clear();
                let status = sms.cancel();
                println!("[m5] sms flow cancelled: phase={} retry_after={}", status.phase, status.retry_after);
                send_sms_status(&tx_ev, &mut last_sms, status, None, true, None);
                let _ = tx_ev.send(Ev::Account(AcctEv::LoggedOut {
                    notice: "已退出登录，本机登录会话已清除".to_string(),
                }));
            }
            Some(AcctCmd::SmsSend { seq, phone }) => {
                if !valid_phone(&phone) {
                    let status = sms.status();
                    send_sms_status(
                        &tx_ev,
                        &mut last_sms,
                        status,
                        Some("请输入中国大陆 11 位手机号".to_string()),
                        false,
                        Some(seq),
                    );
                    continue;
                }
                if !sms.transport().has_context() {
                    println!("[m5] sms send: device registration required");
                    match initialize_for_login(&device_path) {
                        Ok(outcome) => {
                            println!("[m5] device registration: ok reused={}", outcome.reused);
                            let transport = AccountTransport::new(&device_path);
                            sms = AccountFlow::new(transport);
                        }
                        Err(e) => {
                            println!("[m5] device registration failed: code={}", e.code());
                            let status = sms.status();
                            send_sms_status(
                                &tx_ev,
                                &mut last_sms,
                                status,
                                Some(e.message().to_string()),
                                false,
                                Some(seq),
                            );
                            continue;
                        }
                    }
                }
                match sms.send_code(&phone) {
                    Ok(status) => {
                        println!("[m5] sms send: phase={} retry_after={}", status.phase, status.retry_after);
                        send_sms_status(&tx_ev, &mut last_sms, status, None, true, Some(seq));
                    }
                    Err(e) => {
                        let status = sms.status();
                        println!(
                            "[m5] sms send failed: phase={} code={}",
                            status.phase,
                            e.code().unwrap_or("-")
                        );
                        send_sms_status(&tx_ev, &mut last_sms, status, Some(e.message().to_string()), false, Some(seq));
                    }
                }
            }
            Some(AcctCmd::SmsLogin { seq, phone, code }) => match sms.login(&phone, &code) {
                Ok(status) => {
                    if status.authenticated {
                        finish_sms_login(
                            &store,
                            &mut sms,
                            &tx_ev,
                            &mut last_sms,
                            &mut last_sig,
                            &mut last_log,
                            status,
                            seq,
                        );
                    } else {
                        println!(
                            "[m5] sms login: phase={} verification={}",
                            status.phase,
                            status.verification.is_some()
                        );
                        send_sms_status(&tx_ev, &mut last_sms, status, None, true, Some(seq));
                    }
                }
                Err(e) => {
                    let status = sms.status();
                    println!(
                        "[m5] sms login failed: phase={} code={}",
                        status.phase,
                        e.code().unwrap_or("-")
                    );
                    send_sms_status(&tx_ev, &mut last_sms, status, Some(e.message().to_string()), false, Some(seq));
                }
            },
            Some(AcctCmd::SmsContinue { seq }) => match sms.continue_verification() {
                Ok(status) => {
                    if status.authenticated {
                        finish_sms_login(
                            &store,
                            &mut sms,
                            &tx_ev,
                            &mut last_sms,
                            &mut last_sig,
                            &mut last_log,
                            status,
                            seq,
                        );
                    } else {
                        println!(
                            "[m5] sms continue: phase={} verification={}",
                            status.phase,
                            status.verification.is_some()
                        );
                        send_sms_status(&tx_ev, &mut last_sms, status, None, true, Some(seq));
                    }
                }
                Err(e) => {
                    let status = sms.status();
                    println!(
                        "[m5] sms continue failed: phase={} code={}",
                        status.phase,
                        e.code().unwrap_or("-")
                    );
                    send_sms_status(&tx_ev, &mut last_sms, status, Some(e.message().to_string()), false, Some(seq));
                }
            },
            Some(AcctCmd::CloudFavoritesList { seq }) => {
                let result = match fetch_favorites(sms.transport_mut(), None) {
                    Ok(page) => {
                        println!(
                            "[m6] cloud favorites: count={} complete={} more={}",
                            page.items.len(),
                            page.complete,
                            page.has_more
                        );
                        Ok(page)
                    }
                    Err(e) => {
                        println!("[m6] cloud favorites failed: code={}", e.code().unwrap_or("-"));
                        expire_if_needed(&store, &mut sms, &tx_ev, &mut last_sms, &e);
                        Err(e.message().to_string())
                    }
                };
                let _ = tx_ev.send(Ev::Account(AcctEv::CloudFavorites { seq, result }));
            }
            Some(AcctCmd::CloudHistoryList { seq, offset }) => {
                let result = match fetch_history_list(sms.transport_mut(), offset) {
                    Ok(page) => {
                        println!(
                            "[m6] cloud history: offset={offset} rows={} entries={} more={}",
                            page.row_count,
                            page.entries.len(),
                            page.has_more
                        );
                        Ok(page)
                    }
                    Err(e) => {
                        println!("[m6] cloud history failed: code={}", e.code().unwrap_or("-"));
                        expire_if_needed(&store, &mut sms, &tx_ev, &mut last_sms, &e);
                        Err(e.message().to_string())
                    }
                };
                let _ = tx_ev.send(Ev::Account(AcctEv::CloudHistory { seq, offset, result }));
            }
            Some(AcctCmd::CloudFollowingList { seq, cursor }) => {
                let result = match fetch_following(sms.transport_mut(), &cursor) {
                    Ok(page) => {
                        println!(
                            "[m6] cloud following: items={} albums={} more={}",
                            page.items.len(),
                            page.albums.len(),
                            page.has_more
                        );
                        Ok(page)
                    }
                    Err(e) => {
                        println!("[m6] cloud following failed: code={}", e.code().unwrap_or("-"));
                        expire_if_needed(&store, &mut sms, &tx_ev, &mut last_sms, &e);
                        Err(e.message().to_string())
                    }
                };
                let _ = tx_ev.send(Ev::Account(AcctEv::CloudFollowing { seq, cursor, result }));
            }
            Some(AcctCmd::CloudReservationsList { seq }) => {
                let result = match fetch_reservation_bundle(sms.transport_mut()) {
                    Ok(bundle) => {
                        println!(
                            "[m6] cloud reservations: count={} more={} unsupported={}",
                            bundle.items.len(),
                            bundle.has_more,
                            bundle.unsupported_count
                        );
                        Ok(bundle)
                    }
                    Err(e) => {
                        println!("[m6] cloud reservations failed: code={}", e.code().unwrap_or("-"));
                        expire_if_needed(&store, &mut sms, &tx_ev, &mut last_sms, &e);
                        Err(e.message().to_string())
                    }
                };
                let _ = tx_ev.send(Ev::Account(AcctEv::CloudReservations { seq, result }));
            }
            Some(AcctCmd::CloudFavoriteToggle { seq, series_id, wanted }) => {
                let dev_path = store.path(DEVICE_FILE);
                let request_id = new_request_id();
                let outcome = match favorite_change(sms.transport_mut(), &dev_path, &series_id, wanted, &request_id, None) {
                    Ok(r) => reconcile_after(sms.transport_mut(), &dev_path, r, favorite_reconcile),
                    Err(e) => Err(e),
                };
                let result = match outcome {
                    Ok(receipt) => {
                        println!("[m6] cloud favorite change: state={} wanted={}", receipt.state, receipt.wanted);
                        Ok(CloudReceipt { kind: "favorite".to_string(), series_id, receipt })
                    }
                    Err(e) => {
                        println!("[m6] cloud favorite change failed: code={}", e.code().unwrap_or("-"));
                        expire_if_needed(&store, &mut sms, &tx_ev, &mut last_sms, &e);
                        Err(e.message().to_string())
                    }
                };
                let _ = tx_ev.send(Ev::Account(AcctEv::CloudReceipt { seq, result }));
            }
            Some(AcctCmd::CloudFollowingToggle { seq, series_id, following }) => {
                let dev_path = store.path(DEVICE_FILE);
                let request_id = new_request_id();
                let outcome = match following_change(sms.transport_mut(), &dev_path, &series_id, following, &request_id, None) {
                    Ok(r) => reconcile_after(sms.transport_mut(), &dev_path, r, following_reconcile),
                    Err(e) => Err(e),
                };
                let result = match outcome {
                    Ok(receipt) => {
                        println!("[m6] cloud following change: state={} following={}", receipt.state, receipt.wanted);
                        Ok(CloudReceipt { kind: "following".to_string(), series_id, receipt })
                    }
                    Err(e) => {
                        println!("[m6] cloud following change failed: code={}", e.code().unwrap_or("-"));
                        expire_if_needed(&store, &mut sms, &tx_ev, &mut last_sms, &e);
                        Err(e.message().to_string())
                    }
                };
                let _ = tx_ev.send(Ev::Account(AcctEv::CloudReceipt { seq, result }));
            }
            Some(AcctCmd::CloudReservationToggle { seq, series_id, item_id, reserved }) => {
                let dev_path = store.path(DEVICE_FILE);
                let request_id = new_request_id();
                let outcome = match reservation_change(sms.transport_mut(), &dev_path, &item_id, reserved, &request_id, None) {
                    Ok(r) => reconcile_after(sms.transport_mut(), &dev_path, r, reservation_reconcile),
                    Err(e) => Err(e),
                };
                let result = match outcome {
                    Ok(receipt) => {
                        println!("[m6] cloud reservation change: state={} reserved={}", receipt.state, receipt.wanted);
                        Ok(CloudReceipt { kind: "reservation".to_string(), series_id, receipt })
                    }
                    Err(e) => {
                        println!("[m6] cloud reservation change failed: code={}", e.code().unwrap_or("-"));
                        expire_if_needed(&store, &mut sms, &tx_ev, &mut last_sms, &e);
                        Err(e.message().to_string())
                    }
                };
                let _ = tx_ev.send(Ev::Account(AcctEv::CloudReceipt { seq, result }));
            }
            Some(AcctCmd::CloudProgressPreview { seq, local }) => {
                let dev_path = store.path(DEVICE_FILE);
                let result = match progress_preview(sms.transport_mut(), &dev_path, &local, true, None) {
                    Ok(outcome) => {
                        println!("[m6] cloud progress preview: state={}", outcome.state);
                        Ok(outcome)
                    }
                    Err(e) => {
                        println!("[m6] cloud progress preview failed: code={}", e.code().unwrap_or("-"));
                        expire_if_needed(&store, &mut sms, &tx_ev, &mut last_sms, &e);
                        Err(e.message().to_string())
                    }
                };
                let _ = tx_ev.send(Ev::Account(AcctEv::CloudProgress { seq, commit: false, result }));
            }
            Some(AcctCmd::CloudProgressCommit { seq, local, baseline }) => {
                let dev_path = store.path(DEVICE_FILE);
                let result = match progress_commit(sms.transport_mut(), &dev_path, &local, true, baseline.as_ref(), None) {
                    Ok(outcome) => {
                        println!("[m6] cloud progress commit: state={}", outcome.state);
                        Ok(outcome)
                    }
                    Err(e) => {
                        println!("[m6] cloud progress commit failed: code={}", e.code().unwrap_or("-"));
                        expire_if_needed(&store, &mut sms, &tx_ev, &mut last_sms, &e);
                        Err(e.message().to_string())
                    }
                };
                let _ = tx_ev.send(Ev::Account(AcctEv::CloudProgress { seq, commit: true, result }));
            }
            Some(AcctCmd::CloudPending { seq }) => {
                let dev_path = store.path(DEVICE_FILE);
                let outcome: Result<Vec<CloudReceipt>, SmsError> = (|| {
                    let fav = favorite_pending(sms.transport(), &dev_path)?;
                    let res = reservation_pending(sms.transport(), &dev_path)?;
                    let fol = following_pending(sms.transport(), &dev_path)?;
                    let mut out = Vec::new();
                    for r in fav {
                        let updated = reconcile_pending(sms.transport_mut(), &dev_path, r.clone(), favorite_reconcile)?;
                        out.push(CloudReceipt {
                            kind: "favorite".to_string(),
                            series_id: r.target_id,
                            receipt: updated,
                        });
                    }
                    for r in res {
                        let updated = reconcile_pending(sms.transport_mut(), &dev_path, r.clone(), reservation_reconcile)?;
                        out.push(CloudReceipt {
                            kind: "reservation".to_string(),
                            series_id: r.target_id,
                            receipt: updated,
                        });
                    }
                    for r in fol {
                        let updated = reconcile_pending(sms.transport_mut(), &dev_path, r.clone(), following_reconcile)?;
                        out.push(CloudReceipt {
                            kind: "following".to_string(),
                            series_id: r.target_id,
                            receipt: updated,
                        });
                    }
                    Ok(out)
                })();
                let result = match outcome {
                    Ok(list) => {
                        let verified = list.iter().filter(|r| r.receipt.state == "verified").count();
                        println!("[m6] cloud pending reconciled: count={} verified={verified}", list.len());
                        Ok(list)
                    }
                    Err(e) => {
                        println!("[m6] cloud pending failed: code={}", e.code().unwrap_or("-"));
                        expire_if_needed(&store, &mut sms, &tx_ev, &mut last_sms, &e);
                        Err(e.message().to_string())
                    }
                };
                let _ = tx_ev.send(Ev::Account(AcctEv::CloudPending { seq, result }));
            }
            None => {
                let Some(s) = session.as_mut() else { continue };
                let snapshot = s.advance();
                if snapshot.phase == QrPhase::Verified {
                    if let Some(acct) = s.account().cloned() {
                        s.cancel();
                        let binding = session_binding(&store);
                        sms.transport_mut().apply_session(
                            &acct.uid,
                            &acct.credentials.token,
                            &acct.credentials.cookies,
                        );
                        let sess = AccountSession {
                            uid: acct.uid.clone(),
                            name: acct.name.clone(),
                            token: acct.credentials.token.clone(),
                            cookies: acct.credentials.cookies.clone(),
                            created: now_unix(),
                        };
                        let (notice, saved) = match save_session(&store, &sess, &binding) {
                            Ok(()) => (String::new(), true),
                            Err(e) => (format!("登录成功，但本机保存失败（{e}）"), false),
                        };
                        println!(
                            "[m4] qr verified: uid_mask={} name_chars={} saved={}",
                            mask_uid(&acct.uid),
                            acct.name.chars().count(),
                            saved
                        );
                        let _ = tx_ev.send(Ev::Account(AcctEv::LoggedIn {
                            uid: acct.uid,
                            name: acct.name,
                            notice,
                        }));
                        session = None;
                        last_sig.clear();
                        last_log.clear();
                        continue;
                    }
                }
                emit_qr(&tx_ev, &mut last_sig, &mut last_log, snapshot, None);
                if s.is_closed() {
                    session = None;
                }
            }
        }
    }
}

fn emit_qr(
    tx: &Sender<Ev>,
    last_sig: &mut String,
    last_log: &mut String,
    snapshot: QrSnapshot,
    image: Option<QrImage>,
) {
    let sig = format!(
        "{}|{}|{}|{}|{}|{}|{}",
        snapshot.phase.key(),
        snapshot.expires_in,
        snapshot.message,
        snapshot.identity_verified,
        snapshot.display_name.chars().count(),
        snapshot.pending,
        image.is_some()
    );
    if sig == *last_sig {
        return;
    }
    *last_sig = sig;
    let log_sig = format!("{}/{}", snapshot.phase.key(), snapshot.message);
    if log_sig != *last_log {
        *last_log = log_sig;
        println!(
            "[m4] qr phase={} expires_in={}s pending={} msg={}",
            snapshot.phase.key(),
            snapshot.expires_in,
            snapshot.pending,
            if snapshot.message.is_empty() { "-" } else { snapshot.message.as_str() }
        );
    }
    let _ = tx.send(Ev::Account(AcctEv::Qr { snapshot, image }));
}
