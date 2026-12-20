//! 真实上游数据接入：后台网络线程 + UI 线程状态与模型映射。
//!
//! 网络请求全部在名为 `hg-net` 的独立线程中通过 `hg-api::Upstream` 完成；
//! UI 线程只通过 `poll()` 排空事件通道并更新 Slint 属性，不阻塞事件循环。

use crate::account::{self, AccountInfo, AcctCmd, AcctEv};
use crate::covers::CoverService;
use crate::offline::{self, DlCmd, DlState, OfflineEpisode, OfflineItem, OfflineSnapshot};
use crate::{
    AppWindow, DayCell, EpisodeState, FilterDim, FilterOpt, HistoryChip, HotItem, OfflineRow, Poster,
    QualityItem, RankRow, RecordCard, StatCell,
};
use hg_account::{
    FavoriteItem, FollowingSeries, HistoryEntry, ProgressLocal, QrPhase, RemotePoint, ReservationItem, SmsStatus,
};
use std::collections::{HashMap, HashSet};
use hg_player::{PlayState, PlayerSession};
use hg_api::{
    EpisodeDetail, EpisodeItem, RankItem, SearchItem, SeriesItem, Upstream, VideoModelInfo, VideoTrack,
};
use hg_store::Store;
use serde::{Deserialize, Serialize};
use slint::{Color, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const HISTORY_FILE: &str = "search-history.json";
const PLAY_HISTORY_FILE: &str = "play-history.json";
const MEDIA_SUBDIR: &str = "media";
const MEDIA_TMP_SUBDIR: &str = "media-tmp";
const DETAIL_PAGE_SIZE: usize = 50;
const HISTORY_KEEP: usize = 6;
const HISTORY_SHOW: usize = 3;
const HOME_REC_COUNT: usize = 12;
const SEARCH_MAX_ITEMS: usize = 240;
const PLAY_HISTORY_KEEP: usize = 20;
const PLAYER_SPEEDS: [f64; 6] = [1.0, 1.25, 1.5, 2.0, 0.75, 0.5];
const PLAYER_CONTROLS_TIMEOUT: Duration = Duration::from_secs(4);
/// 短剧无上游片头时长元数据，「跳过片头」按当前进度向前跳过 5 秒处理。
const PLAYER_INTRO_SKIP_SECS: f64 = 5.0;
const DEFAULT_VOLUME: f32 = 0.64;
const RECORD_SHOW: usize = 12;
const CLOUD_PAGE_SIZE: usize = 5;
const PROFILE_LATEST_SHOW: usize = 12;
const THEATRE_TABS: usize = 4;
const THEATRE_GENRES: [&str; 3] = ["short_play", "comic_series", "ai_series"];
/// 热播榜使用 hot 榜单（comic_series_hot_play），上游 offset 分页可持续返回不重复条目。
const THEATRE_RANK_BOARD: &str = "hot";
const THEATRE_TAB_NAMES: [&str; 4] = ["最近更新", "漫剧", "AI 剧", "热播榜"];

// ---------------------------------------------------------------------------
// 后台网络线程
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum Cmd {
    Home,
    Search { seq: u64, query: String, offset: u32, append: bool },
    Detail { seq: u64, series_id: String },
    VideoModel { seq: u64, video_id: String },
    PlaySeries { seq: u64, series_id: String, episode_index: u32 },
    TheatreLatest {
        seq: u64,
        tab: usize,
        offset: u32,
        seen: Vec<String>,
        filters: Vec<(String, Vec<String>)>,
        session: String,
    },
    TheatreFilters { seq: u64, tab: usize },
    TheatreRank { seq: u64, offset: u32, session: Option<String>, base: u32 },
    PrepareMedia { seq: u64, video_id: String, main_url: String, encrypt: bool, spade_a: String, cache_key: String },
    CloudFavoritesMeta { seq: u64, series_ids: Vec<String> },
}

/// 云收藏条目缺失的剧集元数据（通过公开详情接口补充标题/封面/集数）。
pub(crate) struct FavoriteMeta {
    series_id: String,
    title: String,
    cover: String,
    episode_count: u32,
}

pub(crate) struct MediaReady {
    path: std::path::PathBuf,
    video_id: String,
    cache_key: String,
    cached: bool,
    stats: String,
}

pub(crate) struct PlaybackData {
    detail: EpisodeDetail,
    episode: EpisodeItem,
    model: VideoModelInfo,
}

pub(crate) enum Ev {
    Offline(OfflineSnapshot),
    Account(AcctEv),
    Home {
        latest: Result<Vec<SeriesItem>, String>,
        rank: Result<Vec<RankItem>, String>,
    },
    Search {
        seq: u64,
        query: String,
        offset: u32,
        append: bool,
        result: Result<hg_api::SearchPage, String>,
    },
    Detail {
        seq: u64,
        result: Result<EpisodeDetail, String>,
    },
    VideoModel {
        seq: u64,
        result: Result<VideoModelInfo, String>,
    },
    Playback {
        seq: u64,
        result: Result<PlaybackData, String>,
    },
    TheatreLatest {
        seq: u64,
        tab: usize,
        result: Result<hg_api::LatestPage, String>,
    },
    TheatreFilters {
        seq: u64,
        tab: usize,
        result: Result<hg_api::FilterPanel, String>,
    },
    TheatreRank {
        seq: u64,
        result: Result<hg_api::RankFeedPage, String>,
    },
    MediaReady {
        seq: u64,
        result: Result<MediaReady, String>,
    },
    CloudFavoritesMeta {
        seq: u64,
        result: Result<Vec<FavoriteMeta>, String>,
    },
}

fn worker_loop(rx: Receiver<Cmd>, tx: Sender<Ev>) {
    let upstream = Upstream::open_default().map_err(|e| format!("初始化上游失败：{e}"));
    while let Ok(cmd) = rx.recv() {
        let ev = match cmd {
            Cmd::Home => {
                let latest = match upstream.as_ref() {
                    Ok(up) => up.latest("short_play", 0, &[]).map(|p| p.items).map_err(err_text),
                    Err(e) => Err(e.clone()),
                };
                let rank = match upstream.as_ref() {
                    Ok(up) => up.rank("recommend", 10).map_err(err_text),
                    Err(e) => Err(e.clone()),
                };
                Ev::Home { latest, rank }
            }
            Cmd::Search { seq, query, offset, append } => {
                let result = match upstream.as_ref() {
                    Ok(up) => up.search(&query, offset).map_err(err_text),
                    Err(e) => Err(e.clone()),
                };
                Ev::Search { seq, query, offset, append, result }
            }
            Cmd::Detail { seq, series_id } => {
                let result = match upstream.as_ref() {
                    Ok(up) => up.episodes(&series_id).map_err(err_text),
                    Err(e) => Err(e.clone()),
                };
                Ev::Detail { seq, result }
            }
            Cmd::VideoModel { seq, video_id } => {
                let result = match upstream.as_ref() {
                    Ok(up) => up.video_model(&video_id).map_err(err_text),
                    Err(e) => Err(e.clone()),
                };
                Ev::VideoModel { seq, result }
            }
            Cmd::PlaySeries { seq, series_id, episode_index } => {
                let result = match upstream.as_ref() {
                    Ok(up) => play_series_blocking(up, &series_id, episode_index),
                    Err(e) => Err(e.clone()),
                };
                Ev::Playback { seq, result }
            }
            Cmd::TheatreLatest { seq, tab, offset, seen, filters, session } => {
                let result = match upstream.as_ref() {
                    Ok(up) => {
                        let genre = THEATRE_GENRES[tab.min(THEATRE_GENRES.len() - 1)];
                        if filters.is_empty() {
                            up.latest(genre, offset, &seen).map_err(err_text)
                        } else {
                            up.latest_filtered(genre, &filters, offset, &session, &seen)
                                .map_err(err_text)
                        }
                    }
                    Err(e) => Err(e.clone()),
                };
                Ev::TheatreLatest { seq, tab, result }
            }
            Cmd::TheatreFilters { seq, tab } => {
                let result = match upstream.as_ref() {
                    Ok(up) => {
                        let genre = THEATRE_GENRES[tab.min(THEATRE_GENRES.len() - 1)];
                        up.latest_filters(genre).map_err(err_text)
                    }
                    Err(e) => Err(e.clone()),
                };
                Ev::TheatreFilters { seq, tab, result }
            }
            Cmd::TheatreRank { seq, offset, session, base } => {
                let result = match upstream.as_ref() {
                    Ok(up) => up
                        .rank_feed_page(THEATRE_RANK_BOARD, offset, session.as_deref(), base)
                        .map_err(err_text),
                    Err(e) => Err(e.clone()),
                };
                Ev::TheatreRank { seq, result }
            }
            Cmd::PrepareMedia { seq, video_id, main_url, encrypt, spade_a, cache_key } => {
                let result = match upstream.as_ref() {
                    Ok(up) => prepare_media_blocking(up, &video_id, &main_url, encrypt, &spade_a, &cache_key),
                    Err(e) => Err(e.clone()),
                };
                Ev::MediaReady { seq, result }
            }
            Cmd::CloudFavoritesMeta { seq, series_ids } => {
                let result = match upstream.as_ref() {
                    Ok(up) => {
                        let mut out = Vec::new();
                        for id in &series_ids {
                            if let Ok(meta) = up.video_detail(id) {
                                out.push(FavoriteMeta {
                                    series_id: meta.series_id,
                                    title: meta.title,
                                    cover: meta.cover,
                                    episode_count: meta.episode_count,
                                });
                            }
                        }
                        Ok(out)
                    }
                    Err(e) => Err(e.clone()),
                };
                Ev::CloudFavoritesMeta { seq, result }
            }
        };
        if tx.send(ev).is_err() {
            break;
        }
    }
}

fn play_series_blocking(up: &Upstream, series_id: &str, episode_index: u32) -> Result<PlaybackData, String> {
    let detail = up.episodes(series_id).map_err(|e| format!("加载剧集失败：{e}"))?;
    let episode = if episode_index == 0 {
        detail.episodes.iter().min_by_key(|e| e.index).cloned()
    } else {
        detail.episodes.iter().find(|e| e.index == episode_index).cloned()
    }
    .ok_or_else(|| {
        format!(
            "第 {} 集不存在（该剧共 {} 集）",
            if episode_index == 0 { 1 } else { episode_index },
            detail.episodes.len()
        )
    })?;
    let model = up.video_model(&episode.vid).map_err(|e| format!("获取播放地址失败：{e}"))?;
    Ok(PlaybackData { detail, episode, model })
}

fn prepare_media_blocking(
    up: &Upstream,
    video_id: &str,
    main_url: &str,
    encrypt: bool,
    spade_a: &str,
    cache_key: &str,
) -> Result<MediaReady, String> {
    let root = up.store().root().to_path_buf();
    let media_path = root.join(MEDIA_SUBDIR).join(format!("{cache_key}.mp4"));
    if let Ok(meta) = std::fs::metadata(&media_path) {
        if meta.len() > 1024 {
            return Ok(MediaReady {
                path: media_path,
                video_id: video_id.to_string(),
                cache_key: cache_key.to_string(),
                cached: true,
                stats: format!("cache {} bytes", meta.len()),
            });
        }
    }
    let tmp_dir = root.join(MEDIA_TMP_SUBDIR);
    let enc_path = tmp_dir.join(format!("{cache_key}.enc"));
    let t = std::time::Instant::now();
    let bytes = hg_media::download_to_file(main_url, &enc_path).map_err(|e| format!("下载失败：{e}"))?;
    let head = std::fs::read(&enc_path).map(|b| b[..b.len().min(16)].to_vec()).unwrap_or_default();
    if !hg_media::looks_like_mp4(&head) {
        let _ = std::fs::remove_file(&enc_path);
        return Err("下载内容不是 MP4 媒体".into());
    }
    let dl_ms = t.elapsed().as_millis();
    let t = std::time::Instant::now();
    let stats = if encrypt {
        hg_media::decrypt_file(&enc_path, &media_path, spade_a)?
    } else {
        hg_media::copy_plain(&enc_path, &media_path)?
    };
    let _ = std::fs::remove_file(&enc_path);
    let summary = if stats.encrypted {
        format!(
            "decrypted codec={} v_samples={} a_samples={} flag={}",
            stats.video_codec, stats.video_samples, stats.audio_samples, stats.key_flag
        )
    } else {
        "unencrypted copy".to_string()
    };
    println!(
        "[m2] media prepared: video={video_id} key={cache_key} bytes={bytes} dl={dl_ms}ms dec={}ms {summary}",
        t.elapsed().as_millis()
    );
    Ok(MediaReady {
        path: media_path,
        video_id: video_id.to_string(),
        cache_key: cache_key.to_string(),
        cached: false,
        stats: summary,
    })
}

fn err_text(e: hg_api::ApiError) -> String {
    e.to_string()
}

// ---------------------------------------------------------------------------
// UI 线程状态
// ---------------------------------------------------------------------------

struct PlayerCtx {
    series_id: String,
    title: String,
    cover: String,
    episode_count: u32,
    episode_index: u32,
    episode_title: String,
    video_id: String,
    tracks: Vec<VideoTrack>,
    track_idx: usize,
    duration: f64,
}

/// 剧场卡片（来自最新上架或热播榜，统一映射成 Poster）。
#[derive(Clone)]
struct TheatreItem {
    series_id: String,
    title: String,
    cover: String,
    meta: String,
    tag: String,
    eps: String,
    hot: bool,
}

impl TheatreItem {
    fn from_series(s: &SeriesItem) -> Self {
        let mut meta = s.tags.iter().take(2).cloned().collect::<Vec<_>>().join(" · ");
        if meta.is_empty() {
            meta = if !s.copyright.trim().is_empty() {
                s.copyright.trim().to_string()
            } else {
                "短剧".to_string()
            };
        }
        let tag: String = if s.today {
            "今日上新".to_string()
        } else {
            s.hot_text.trim().chars().take(8).collect()
        };
        let eps = if s.episode_count > 0 {
            format!("全 {} 集", s.episode_count)
        } else {
            String::new()
        };
        let hot = s.today || tag.contains('热') || tag.contains('爆');
        Self {
            series_id: s.series_id.clone(),
            title: s.title.clone(),
            cover: s.cover.clone(),
            meta,
            tag,
            eps,
            hot,
        }
    }

    fn from_rank(r: &RankItem) -> Self {
        let tag: String = if r.rank > 0 && r.rank <= 3 {
            format!("TOP {}", r.rank)
        } else {
            let t: String = r.hot_text.trim().chars().take(8).collect();
            if t.is_empty() { "热播".to_string() } else { t }
        };
        let mut parts: Vec<String> = Vec::new();
        if r.play_count > 0 {
            parts.push(format!("{} 次播放", fmt_wan(r.play_count)));
        }
        if !r.score.trim().is_empty() {
            parts.push(format!("{} 分", r.score.trim()));
        }
        if parts.is_empty() {
            parts.push("短剧".to_string());
        }
        let eps = if r.episode_count > 0 {
            format!("全 {} 集", r.episode_count)
        } else {
            String::new()
        };
        let hot = (r.rank > 0 && r.rank <= 3) || tag.contains('热') || tag.contains('爆');
        Self {
            series_id: r.series_id.clone(),
            title: r.title.clone(),
            cover: r.cover.clone(),
            meta: parts.join(" · "),
            tag,
            eps,
            hot,
        }
    }
}

/// 剧场单个 Tab 的状态：`items` 为已从上游取回的池子，前端直接作为无限 feed 展示。
struct TheatreTab {
    items: Vec<TheatreItem>,
    next_offset: u32,
    has_more: bool,
    loaded: bool,
    loading: bool,
    pending_seq: u64,
    error: Option<String>,
    /// 榜单无限 feed 的会话标识（翻页时原样回传给上游）。
    rank_session: Option<String>,
    /// 筛选分页会话标识（latest 返回的 session_id）。
    feed_session: String,
    /// 分类筛选面板（每个体裁维度不同）。
    filter_rows: Vec<hg_api::FilterRow>,
    filter_loaded: bool,
    filter_loading: bool,
    filter_pending: u64,
    /// 已选筛选条件：(维度 key, 选中值列表)，单维单选。
    selections: Vec<(String, Vec<String>)>,
}

impl TheatreTab {
    fn new() -> Self {
        Self {
            items: Vec::new(),
            next_offset: 0,
            has_more: false,
            loaded: false,
            loading: false,
            pending_seq: 0,
            error: None,
            rank_session: None,
            feed_session: String::new(),
            filter_rows: Vec::new(),
            filter_loaded: false,
            filter_loading: false,
            filter_pending: 0,
            selections: Vec::new(),
        }
    }

    /// 清空 feed 内容（保留筛选面板与已选条件），用于筛选变更 / 刷新 / 重试。
    fn reset_feed(&mut self) {
        self.items.clear();
        self.next_offset = 0;
        self.has_more = false;
        self.loaded = false;
        self.loading = false;
        self.pending_seq = 0;
        self.error = None;
        self.rank_session = None;
        self.feed_session.clear();
    }

    /// 合并无限 feed 的一页结果：按 series_id 去重，并在上游未推进 offset 或整页重复时停止继续加载。
    fn merge_page(&mut self, incoming: Vec<TheatreItem>, next_offset: u32, upstream_more: bool) -> (usize, usize) {
        let old_offset = self.next_offset;
        let before = self.items.len();
        for it in incoming {
            if !self.items.iter().any(|x| x.series_id == it.series_id) {
                self.items.push(it);
            }
        }
        let added = self.items.len() - before;
        self.next_offset = next_offset;
        self.has_more = upstream_more && added > 0 && next_offset > old_offset;
        self.loaded = true;
        self.loading = false;
        self.pending_seq = 0;
        self.error = None;
        (added, self.items.len())
    }
}

/// 本地播放历史记录（`play-history.json`，只保存真实播放过的剧集）。
#[derive(Clone, Serialize, Deserialize)]
struct PlayRecord {
    series_id: String,
    title: String,
    #[serde(default)]
    cover: String,
    episode_index: u32,
    #[serde(default)]
    episode_count: u32,
    #[serde(default)]
    episode_title: String,
    #[serde(default)]
    video_id: String,
    #[serde(default)]
    position_ms: u64,
    #[serde(default)]
    watched_at_ms: u64,
    #[serde(default)]
    updated_at_ms: u64,
}

pub struct AppState {
    tx: Sender<Cmd>,
    rx: Receiver<Ev>,
    store: Option<Store>,
    covers: CoverService,

    // 首页
    home_latest: Vec<SeriesItem>,
    home_rank: Vec<RankItem>,
    home_latest_loaded: bool,
    home_latest_error: Option<String>,

    // 搜索
    search_seq: u64,
    last_query: String,
    search_items: Vec<SearchItem>,
    search_next_offset: u32,
    search_has_more: bool,
    search_loading: bool,
    history: Vec<String>,

    // 详情
    detail_seq: u64,
    detail_series_id: String,
    detail: Option<EpisodeDetail>,
    detail_page: usize,
    selected_ep: u32,
    detail_return_page: i32,
    detail_notice: Option<(String, bool)>,
    detail_fav_on: bool,
    detail_follow_on: bool,
    detail_reserve_on: bool,

    // 播放器
    player_seq: u64,
    player: Option<PlayerCtx>,
    player_session: Option<PlayerSession>,
    player_media_key: String,
    player_pending_start: f64,
    player_loading_media: bool,
    player_ended: bool,
    player_logged_playing: bool,
    player_offline: bool,
    player_return_page: i32,
    // 播放器选项：倍速、音量、自动清晰度、控制栏自动隐藏
    player_speed: f64,
    player_volume: f32,
    player_volume_logged: f32,
    player_auto_quality: bool,
    player_quality_height: Option<u32>,
    player_controls_visible: bool,
    player_last_activity: Instant,

    // 播放历史 / 我的
    play_history: Vec<PlayRecord>,
    device_id: Option<String>,

    // 离线缓存 / 我的
    dl_tx: Option<Sender<DlCmd>>,
    offline: OfflineSnapshot,
    offline_rev: u64,
    cache_mode: bool,

    // 账号 / 登录页（M4）
    account: Option<AccountInfo>,
    acct_tx: Option<Sender<AcctCmd>>,
    login_tab: i32,
    qr: Option<hg_account::QrSnapshot>,
    qr_image: Option<Image>,
    qr_has_image: bool,
    login_return_page: i32,
    profile_notice: Option<String>,
    settings_status: String,
    settings_status_error: bool,
    // 手机号短信登录（M5）
    sms_status: SmsStatus,
    sms_error: Option<String>,
    sms_busy: bool,
    sms_busy_op: i32,
    sms_pending_seq: Option<u64>,
    sms_seq: u64,

    // 云片单（M6）：云收藏 / 云历史与进度同步 / 追更 / 预约
    cloud_tab: i32,
    cloud_page: usize,
    cloud_status: String,
    cloud_status_error: bool,
    cloud_loading: bool,
    cloud_busy: bool,
    cloud_list_seq: u64,
    cloud_meta_seq: u64,
    cloud_action_seq: u64,
    cloud_receipt_note: Option<(String, bool)>,
    cloud_favorites: Vec<FavoriteItem>,
    cloud_favorites_loaded: bool,
    cloud_favorites_complete: bool,
    cloud_favorites_more: bool,
    cloud_history: Vec<HistoryEntry>,
    cloud_history_offset: i64,
    cloud_history_more: bool,
    cloud_history_loaded: bool,
    cloud_following: Vec<FollowingSeries>,
    cloud_following_cursor: String,
    cloud_following_more: bool,
    cloud_following_loaded: bool,
    cloud_following_full: bool,
    cloud_following_albums: usize,
    cloud_reservations: Vec<ReservationItem>,
    cloud_reservations_loaded: bool,
    cloud_reservations_more: bool,
    cloud_reservations_unsupported: usize,
    cloud_sync_local: Option<ProgressLocal>,
    cloud_sync_baseline: Option<RemotePoint>,
    cloud_sync_ready: bool,
    cloud_sync_message: String,
    known_favorites: HashSet<String>,
    known_following: HashSet<String>,
    known_reservations: HashSet<String>,
    reservation_ids: HashMap<String, String>,

    // 剧场
    theatre_tab: usize,
    theatre_tabs: Vec<TheatreTab>,
    theatre_seq: u64,
    /// 当前打开的筛选维度 key（None 表示筛选面板关闭）。
    theatre_filter_open: Option<String>,
    last_page: i32,
}

impl AppState {
    pub fn new(store: Option<Store>) -> Self {
        let (tx, rx_cmd) = mpsc::channel::<Cmd>();
        let (tx_ev, rx) = mpsc::channel::<Ev>();
        let tx_ev_net = tx_ev.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("hg-net".into())
            .spawn(move || worker_loop(rx_cmd, tx_ev_net))
        {
            eprintln!("[m1] 启动网络线程失败: {e}");
        }
        let (account, profile_notice) = match store.as_ref() {
            Some(s) => account::restore(s),
            None => (None, None),
        };
        let dl_tx = store.as_ref().map(|s| offline::spawn(s.clone(), tx_ev.clone()));
        let acct_tx = store.as_ref().map(|s| account::spawn(s.clone(), tx_ev));
        let history: Vec<String> = store
            .as_ref()
            .and_then(|s| s.read_json::<Vec<String>>(HISTORY_FILE).ok().flatten())
            .unwrap_or_default()
            .into_iter()
            .map(|q| q.trim().to_string())
            .filter(|q| !q.is_empty() && q.chars().count() <= 60)
            .take(HISTORY_KEEP)
            .collect();
        let play_history: Vec<PlayRecord> = store
            .as_ref()
            .and_then(|s| s.read_json::<Vec<PlayRecord>>(PLAY_HISTORY_FILE).ok().flatten())
            .unwrap_or_default()
            .into_iter()
            .filter(|r| {
                !r.series_id.trim().is_empty()
                    && r.episode_index >= 1
                    && r.episode_index <= 100_000
                    && r.title.chars().count() <= 200
            })
            .take(PLAY_HISTORY_KEEP)
            .collect();
        let device_id = store
            .as_ref()
            .and_then(|s| s.load_device_identity())
            .map(|id| id.device_id);
        let cache_dir = store.as_ref().map(|s| s.root().join(crate::covers::CACHE_SUBDIR));
        if let Some(s) = store.as_ref() {
            let report = crate::cache::maintain(
                s.root(),
                "",
                crate::cache::MEDIA_CACHE_LIMIT_BYTES,
                crate::cache::TMP_TTL,
                SystemTime::now(),
            );
            println!("[m6] cache startup: {}", crate::cache::summary(&report));
        }
        Self {
            tx,
            rx,
            store,
            covers: CoverService::new(cache_dir),
            home_latest: Vec::new(),
            home_rank: Vec::new(),
            home_latest_loaded: false,
            home_latest_error: None,
            search_seq: 0,
            last_query: String::new(),
            search_items: Vec::new(),
            search_next_offset: 0,
            search_has_more: false,
            search_loading: false,
            history,
            detail_seq: 0,
            detail_series_id: String::new(),
            detail: None,
            detail_page: 0,
            selected_ep: 0,
            detail_return_page: 0,
            detail_notice: None,
            detail_fav_on: false,
            detail_follow_on: false,
            detail_reserve_on: false,
            player_seq: 0,
            player: None,
            player_session: None,
            player_media_key: String::new(),
            player_pending_start: 0.0,
            player_loading_media: false,
            player_ended: false,
            player_logged_playing: false,
            player_offline: false,
            player_return_page: 0,
            player_speed: 1.0,
            player_volume: DEFAULT_VOLUME,
            player_volume_logged: -1.0,
            player_auto_quality: true,
            player_quality_height: None,
            player_controls_visible: true,
            player_last_activity: Instant::now(),
            play_history,
            device_id,
            dl_tx,
            offline: OfflineSnapshot::default(),
            offline_rev: 0,
            cache_mode: false,
            account,
            acct_tx,
            login_tab: 0,
            qr: None,
            qr_image: None,
            qr_has_image: false,
            login_return_page: 3,
            profile_notice,
            settings_status: String::new(),
            settings_status_error: false,
            sms_status: sms_default(),
            sms_error: None,
            sms_busy: false,
            sms_busy_op: 0,
            sms_pending_seq: None,
            sms_seq: 0,
            cloud_tab: 0,
            cloud_page: 0,
            cloud_status: String::new(),
            cloud_status_error: false,
            cloud_loading: false,
            cloud_busy: false,
            cloud_list_seq: 0,
            cloud_meta_seq: 0,
            cloud_action_seq: 0,
            cloud_receipt_note: None,
            cloud_favorites: Vec::new(),
            cloud_favorites_loaded: false,
            cloud_favorites_complete: false,
            cloud_favorites_more: false,
            cloud_history: Vec::new(),
            cloud_history_offset: 0,
            cloud_history_more: false,
            cloud_history_loaded: false,
            cloud_following: Vec::new(),
            cloud_following_cursor: String::new(),
            cloud_following_more: false,
            cloud_following_loaded: false,
            cloud_following_full: false,
            cloud_following_albums: 0,
            cloud_reservations: Vec::new(),
            cloud_reservations_loaded: false,
            cloud_reservations_more: false,
            cloud_reservations_unsupported: 0,
            cloud_sync_local: None,
            cloud_sync_baseline: None,
            cloud_sync_ready: false,
            cloud_sync_message: String::new(),
            known_favorites: HashSet::new(),
            known_following: HashSet::new(),
            known_reservations: HashSet::new(),
            reservation_ids: HashMap::new(),
            theatre_tab: 0,
            theatre_tabs: (0..THEATRE_TABS).map(|_| TheatreTab::new()).collect(),
            theatre_seq: 0,
            theatre_filter_open: None,
            last_page: -1,
        }
    }

    pub fn init_ui(&mut self, ui: &AppWindow) {
        self.render_history(ui);
        ui.set_hot_empty(true);
        ui.set_search_show_empty(true);
        ui.set_player_has_frame(false);
        ui.set_player_paused(false);
        ui.set_player_ended(false);
        ui.set_player_speed_label(format!("{:.2}x", self.player_speed).into());
        ui.set_player_volume(self.player_volume);
        ui.set_player_controls_visible(true);
        ui.set_detail_cache_mode(false);
        ui.set_detail_ep_hint("点击集数即可播放".into());
        ui.set_player_ended_label("已播完最后一集 · 点击重播".into());
        self.render_theatre(ui);
        self.render_profile(ui);
        self.render_login(ui);
        self.render_cloud(ui);
        println!(
            "[m1] init: play_history={} search_history={} device={} logged_in={}",
            self.play_history.len(),
            self.history.len(),
            if self.device_id.is_some() { "ok" } else { "none" },
            self.account.is_some()
        );
    }

    /// UI 线程定时调用：排空后台线程事件、处理页面切换、收取封面并更新界面。
    pub fn poll(&mut self, ui: &AppWindow) {
        loop {
            match self.rx.try_recv() {
                Ok(ev) => self.apply_event(ui, ev),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
        let page = ui.get_page();
        if page != self.last_page {
            let prev = self.last_page;
            self.last_page = page;
            if prev == 4 && page != 4 {
                self.stop_player(ui);
            }
            if prev == 7 && page != 7 {
                if let Some(tx) = &self.acct_tx {
                    let _ = tx.send(AcctCmd::CancelQr);
                }
                self.qr = None;
                self.qr_image = None;
                self.qr_has_image = false;
            }
            if page == 1 {
                self.enter_theatre(ui);
            } else if page == 3 {
                self.render_profile(ui);
            } else if page == 7 {
                self.enter_login(ui, prev);
            } else if page == 8 {
                self.enter_cloud(ui, prev);
            }
        }
        if self.covers.poll() {
            self.rerender_loaded(ui);
        }
        self.poll_player(ui);
    }

    /// 封面到达后按已有数据重渲染（不触发新的上游请求）。
    fn rerender_loaded(&mut self, ui: &AppWindow) {
        if !self.home_latest.is_empty() {
            self.render_home_latest(ui);
        }
        if !self.home_rank.is_empty() {
            self.render_rank(ui);
        }
        if !self.search_items.is_empty() {
            self.render_search_results(ui);
        }
        if self.detail.is_some() {
            self.render_detail(ui);
        }
        self.render_theatre(ui);
        self.render_profile(ui);
        if ui.get_page() == 8 {
            self.render_cloud(ui);
        }
    }

    // ------------------------------ 首页 ------------------------------

    pub fn request_home(&mut self, ui: &AppWindow) {
        ui.set_home_status("正在加载最新上架与热播榜…".into());
        ui.set_home_status_error(false);
        let _ = self.tx.send(Cmd::Home);
    }

    pub fn retry_home(&mut self, ui: &AppWindow) {
        self.request_home(ui);
    }

    pub fn play_hero(&mut self, ui: &AppWindow) {
        let Some(first) = self.home_latest.first().cloned() else { return };
        let count = if first.episode_count > 0 { first.episode_count } else { 0 };
        self.player_return_page = 0;
        self.request_play_series(ui, &first.series_id, &first.title, count, 1);
    }

    fn apply_home(
        &mut self,
        ui: &AppWindow,
        latest: Result<Vec<SeriesItem>, String>,
        rank: Result<Vec<RankItem>, String>,
    ) {
        let mut errors: Vec<String> = Vec::new();
        match latest {
            Ok(items) => {
                self.home_latest = items;
                self.home_latest_loaded = true;
                self.home_latest_error = None;
                self.render_home_latest(ui);
            }
            Err(e) => {
                self.home_latest_error = Some(e.clone());
                errors.push(format!("最新上架：{e}"));
            }
        }
        match rank {
            Ok(items) => {
                self.home_rank = items;
                self.render_rank(ui);
                self.render_hot_words(ui);
            }
            Err(e) => errors.push(format!("热播榜：{e}")),
        }
        if errors.is_empty() {
            ui.set_home_status("".into());
            ui.set_home_status_error(false);
            println!(
                "[m1] home loaded: latest={} rank={}",
                self.home_latest.len(),
                self.home_rank.len()
            );
        } else {
            ui.set_home_status(format!("加载失败（{}）", errors.join("；")).into());
            ui.set_home_status_error(true);
        }
        self.render_profile(ui);
    }

    fn render_home_latest(&mut self, ui: &AppWindow) {
        for s in self.home_latest.iter() {
            self.covers.ensure(&s.cover);
        }
        let Some(hero) = self.home_latest.first() else { return };
        ui.set_hero_title(hero.title.as_str().into());

        let pill1 = if hero.today {
            "今日上新".to_string()
        } else if !hero.hot_text.trim().is_empty() {
            hero.hot_text.trim().chars().take(8).collect()
        } else {
            "热播".to_string()
        };
        ui.set_hero_pill1(pill1.into());
        ui.set_hero_pill2(hero.tags.first().cloned().unwrap_or_default().into());
        let eps = if hero.episode_count > 0 {
            format!("全 {} 集", hero.episode_count)
        } else {
            String::new()
        };
        ui.set_hero_pill3(eps.clone().into());

        let meta1 = if hero.play_count > 0 {
            format!("{} 次播放", fmt_wan(hero.play_count))
        } else if hero.today {
            "今日上新".to_string()
        } else if !hero.score.is_empty() {
            format!("{} 分", hero.score)
        } else {
            String::new()
        };
        ui.set_hero_meta1(meta1.into());
        ui.set_hero_meta2(eps.into());
        ui.set_hero_meta3(hero.tags.iter().take(3).cloned().collect::<Vec<_>>().join(" / ").into());
        ui.set_hero_desc(
            if hero.intro.trim().is_empty() {
                "暂无简介".to_string()
            } else {
                hero.intro.chars().take(160).collect::<String>()
            }
            .into(),
        );

        let cover = |item: Option<&SeriesItem>| -> Poster {
            item.map(|s| self.series_poster(s)).unwrap_or_default()
        };
        ui.set_hero_cover1(cover(self.home_latest.get(1)).into());
        ui.set_hero_cover2(cover(self.home_latest.get(2)).into());
        ui.set_hero_cover3(cover(self.home_latest.get(3)).into());

        let recs: Vec<Poster> = self
            .home_latest
            .iter()
            .skip(1)
            .take(HOME_REC_COUNT)
            .map(|s| self.series_poster(s))
            .collect();
        ui.set_home_recommendations(model(recs));
    }

    fn render_rank(&mut self, ui: &AppWindow) {
        for r in self.home_rank.iter().take(3) {
            self.covers.ensure(&r.cover);
        }
        let top: Vec<&RankItem> = self.home_rank.iter().take(3).collect();
        let max_play = top.iter().map(|r| r.play_count).max().unwrap_or(0).max(1);
        let rows: Vec<RankRow> = top
            .iter()
            .map(|r| {
                let (c1, c2) = palette(&r.series_id, &r.title);
                let mut parts: Vec<String> = Vec::new();
                if !r.hot_text.trim().is_empty() {
                    parts.push(r.hot_text.trim().chars().take(12).collect());
                }
                if r.play_count > 0 {
                    parts.push(format!("{} 次播放", fmt_wan(r.play_count)));
                }
                let pct = ((r.play_count as f64 / max_play as f64) * 100.0).round() as i32;
                let img = self.covers.image_for(&r.cover);
                RankRow {
                    series_id: r.series_id.as_str().into(),
                    title: r.title.as_str().into(),
                    glyph: glyph(&r.title).to_string().into(),
                    c1,
                    c2,
                    rank: r.rank as i32,
                    fans: parts.join(" · ").into(),
                    pct: pct.clamp(10, 100),
                    score: r.score.as_str().into(),
                    has_cover: img.is_some(),
                    cover: img.unwrap_or_default(),
                }
            })
            .collect();
        ui.set_home_rank_rows(model(rows));
    }

    fn render_hot_words(&self, ui: &AppWindow) {
        let words: Vec<HotItem> = self
            .home_rank
            .iter()
            .take(12)
            .enumerate()
            .map(|(i, r)| {
                let rank = if r.rank > 0 { r.rank as i32 } else { (i + 1) as i32 };
                let (flag, tone) = match rank {
                    1 => ("爆", 1),
                    2 | 3 => ("热", 2),
                    _ => ("", 0),
                };
                HotItem {
                    rank,
                    word: r.title.as_str().into(),
                    flag: flag.into(),
                    tone,
                    top: rank <= 3,
                }
            })
            .collect();
        let empty = words.is_empty();
        ui.set_hot_words(model(words));
        ui.set_hot_empty(empty);
    }

    // ------------------------------ 搜索 ------------------------------

    pub fn search(&mut self, ui: &AppWindow, raw: &str) {
        let query = raw.trim();
        if query.is_empty() {
            self.search_loading = false;
            self.search_has_more = false;
            ui.set_search_status("".into());
            ui.set_search_status_error(false);
            ui.set_search_show_empty(true);
            ui.set_search_empty_hint("请输入搜索关键词".into());
            ui.set_search_has_more(false);
            ui.set_search_loading(false);
            ui.set_search_more_label("".into());
            return;
        }
        if query.chars().count() > 60 {
            ui.set_search_status("搜索词过长（最多 60 个字符）".into());
            ui.set_search_status_error(true);
            return;
        }
        self.search_seq += 1;
        let seq = self.search_seq;
        self.last_query = query.to_string();
        self.search_items.clear();
        self.search_next_offset = 0;
        self.search_has_more = false;
        self.search_loading = true;
        ui.set_search_query(query.into());
        ui.set_search_status(format!("正在搜索 “{query}”…").into());
        ui.set_search_status_error(false);
        ui.set_search_result_label("搜索中…".into());
        ui.set_search_show_empty(false);
        ui.set_search_items(model(Vec::<Poster>::new()));
        ui.set_search_has_more(false);
        ui.set_search_loading(true);
        ui.set_search_more_label("搜索中…".into());
        let _ = self.tx.send(Cmd::Search { seq, query: query.to_string(), offset: 0, append: false });
    }

    /// 搜索结果分页：按 `next_offset` 继续拉取并追加到现有结果。
    pub fn search_load_more(&mut self, ui: &AppWindow) {
        if self.search_loading || !self.search_has_more {
            return;
        }
        let query = self.last_query.clone();
        if query.is_empty() {
            return;
        }
        let seq = self.search_seq;
        let offset = self.search_next_offset;
        self.search_loading = true;
        ui.set_search_loading(true);
        ui.set_search_more_label("加载中…".into());
        ui.set_search_status("".into());
        ui.set_search_status_error(false);
        println!("[m1] search more requested: query={query:?} offset={offset}");
        let _ = self.tx.send(Cmd::Search { seq, query, offset, append: true });
    }

    pub fn retry_search(&mut self, ui: &AppWindow) {
        let q = self.last_query.clone();
        if !q.is_empty() {
            self.search(ui, &q);
        }
    }

    fn apply_search(
        &mut self,
        ui: &AppWindow,
        seq: u64,
        query: String,
        offset: u32,
        append: bool,
        result: Result<hg_api::SearchPage, String>,
    ) {
        if seq != self.search_seq {
            return;
        }
        self.search_loading = false;
        ui.set_search_loading(false);
        match result {
            Ok(page) => {
                let page_len = page.items.len();
                let mut added = 0usize;
                if append {
                    for it in page.items {
                        if !self.search_items.iter().any(|x| x.series_id == it.series_id) {
                            self.search_items.push(it);
                            added += 1;
                        }
                    }
                } else {
                    added = page.items.len();
                    self.search_items = page.items;
                }
                let more = search_more_after(
                    page.has_more,
                    page.next_offset,
                    offset,
                    page_len,
                    append,
                    added,
                    self.search_items.len(),
                );
                self.search_next_offset = page.next_offset;
                self.search_has_more = more;
                let total = self.search_items.len();
                self.render_search_results(ui);
                ui.set_search_has_more(more);
                ui.set_search_more_label(
                    if more {
                        "加载更多".to_string()
                    } else if total > 0 {
                        format!("已全部加载 · 共 {total} 部")
                    } else {
                        String::new()
                    }
                    .into(),
                );
                if total == 0 {
                    ui.set_search_show_empty(true);
                    ui.set_search_empty_hint(format!("没有找到与 “{query}” 相关的短剧，换个关键词试试").into());
                    ui.set_search_result_label(format!("“{query}” 共 0 部").into());
                } else {
                    let label = if more {
                        format!("“{query}” 已加载 {total} 部")
                    } else {
                        format!("“{query}” 共 {total} 部")
                    };
                    ui.set_search_result_label(label.into());
                }
                if append {
                    ui.set_search_status(
                        if added > 0 {
                            format!("已加载更多，当前共 {total} 部")
                        } else {
                            "没有更多新结果了".to_string()
                        }
                        .into(),
                    );
                } else {
                    ui.set_search_status("".into());
                }
                ui.set_search_status_error(false);
                println!(
                    "[m1] search ok: query={query:?} offset={offset} append={append} page={page_len} added={added} total={total} has_more={more}"
                );
                if !append {
                    self.push_history(ui, &query);
                }
            }
            Err(e) => {
                if append {
                    // 追加失败保留已加载结果，继续允许点击「加载更多」重试。
                    self.search_has_more = true;
                    ui.set_search_has_more(true);
                    ui.set_search_more_label("加载更多".into());
                    ui.set_search_status(format!("加载更多失败：{e}").into());
                    ui.set_search_status_error(true);
                    println!("[m1] search more failed: query={query:?} offset={offset} err={e}");
                } else {
                    self.search_items.clear();
                    self.search_next_offset = 0;
                    self.search_has_more = false;
                    ui.set_search_items(model(Vec::<Poster>::new()));
                    ui.set_search_has_more(false);
                    ui.set_search_more_label("".into());
                    ui.set_search_show_empty(true);
                    ui.set_search_empty_hint("搜索失败，可点击上方「重试」".into());
                    ui.set_search_status(format!("搜索失败：{e}").into());
                    ui.set_search_status_error(true);
                    ui.set_search_result_label(format!("“{query}” 搜索失败").into());
                    println!("[m1] search failed: query={query:?} err={e}");
                }
            }
        }
    }

    fn render_search_results(&mut self, ui: &AppWindow) {
        if self.search_items.is_empty() {
            ui.set_search_items(model(Vec::<Poster>::new()));
            return;
        }
        for it in self.search_items.iter() {
            self.covers.ensure(&it.cover);
        }
        // 搜索结果直接交给前端瀑布流网格，按窗口宽度自动换列，不再手工拆成两行。
        let posters: Vec<Poster> = self.search_items.iter().map(|it| self.search_poster(it)).collect();
        ui.set_search_items(model(posters));
        ui.set_search_show_empty(false);
    }

    fn push_history(&mut self, ui: &AppWindow, query: &str) {
        let q = query.trim().to_string();
        if q.is_empty() {
            return;
        }
        self.history.retain(|x| x != &q);
        self.history.insert(0, q);
        self.history.truncate(HISTORY_KEEP);
        if let Some(store) = self.store.as_ref() {
            if let Err(e) = store.write_json(HISTORY_FILE, &self.history) {
                eprintln!("[m1] 保存搜索历史失败: {e}");
            }
        }
        self.render_history(ui);
        self.render_profile(ui);
    }

    fn render_history(&self, ui: &AppWindow) {
        let chips: Vec<HistoryChip> = self
            .history
            .iter()
            .take(HISTORY_SHOW)
            .map(|q| HistoryChip {
                label: truncate_chars(q, 6).into(),
                query: q.as_str().into(),
            })
            .collect();
        let has = !chips.is_empty();
        ui.set_search_history(model(chips));
        ui.set_search_has_history(has);
    }

    // ------------------------------ 详情 ------------------------------

    pub fn open_detail(&mut self, ui: &AppWindow, raw_series_id: &str) {
        let sid = raw_series_id.trim();
        if sid.is_empty() {
            return;
        }
        let current = ui.get_page();
        if current != 6 {
            self.detail_return_page = current;
        }
        ui.set_page(6);
        self.detail_series_id = sid.to_string();
        self.detail_seq += 1;
        let seq = self.detail_seq;
        self.detail = None;
        self.detail_page = 0;
        self.selected_ep = 0;
        self.detail_notice = None;
        self.cache_mode = false;
        ui.set_detail_cache_mode(false);
        self.render_detail_loading(ui);
        let _ = self.tx.send(Cmd::Detail { seq, series_id: sid.to_string() });
        println!("[m1] detail requested: series={sid}");
    }

    pub fn retry_detail(&mut self, ui: &AppWindow) {
        let sid = self.detail_series_id.clone();
        if !sid.is_empty() {
            self.open_detail(ui, &sid);
        }
    }

    fn render_detail_loading(&mut self, ui: &AppWindow) {
        ui.set_detail_status("正在加载剧集详情…".into());
        ui.set_detail_status_error(false);
        ui.set_detail_title("正在加载…".into());
        ui.set_detail_meta_line("".into());
        ui.set_detail_tags_line("".into());
        ui.set_detail_intro("".into());
        ui.set_detail_tags(model(Vec::<SharedString>::new()));
        ui.set_detail_cover(Poster::default());
        ui.set_detail_actor_line("".into());
        ui.set_detail_type_line("".into());
        ui.set_detail_release_line("".into());
        ui.set_detail_play_line("".into());
        ui.set_detail_ep_meta("".into());
        ui.set_detail_ep_row1(model(blank_row()));
        ui.set_detail_ep_row2(model(blank_row()));
        ui.set_detail_ep_row3(model(blank_row()));
        ui.set_detail_ep_row4(model(blank_row()));
        ui.set_detail_ep_row5(model(blank_row()));
        ui.set_detail_has_prev_page(false);
        ui.set_detail_has_next_page(false);
        ui.set_detail_page_label("".into());
        ui.set_detail_focus_title("".into());
        ui.set_detail_focus_hint("".into());
        ui.set_detail_focus_ep(1);
        ui.set_detail_related(model(Vec::<Poster>::new()));
        ui.set_detail_fav_on(false);
        ui.set_detail_follow_on(false);
        ui.set_detail_reserve_on(false);
        self.detail_fav_on = false;
        self.detail_follow_on = false;
        self.detail_reserve_on = false;
    }

    fn apply_detail(&mut self, ui: &AppWindow, seq: u64, result: Result<EpisodeDetail, String>) {
        if seq != self.detail_seq {
            return;
        }
        match result {
            Ok(detail) => {
                let count = detail.episodes.len();
                let first = detail.episodes.iter().map(|e| e.index).min().unwrap_or(0);
                self.selected_ep = first;
                self.detail_page = self.page_of_episode(&detail, first);
                self.detail_series_id = detail.meta.series_id.clone();
                println!(
                    "[m1] detail ok: series={} title={:?} episodes={count}",
                    detail.meta.series_id, detail.meta.title
                );
                self.detail = Some(detail);
                self.render_detail(ui);
            }
            Err(e) => {
                ui.set_detail_status(format!("加载剧集失败：{e}").into());
                ui.set_detail_status_error(true);
                ui.set_detail_title("加载失败".into());
                ui.set_detail_meta_line("".into());
                ui.set_detail_intro("".into());
                println!("[m1] detail failed: series={} err={e}", self.detail_series_id);
                // 待上线剧集可能暂无选集，但仍可显示并操作云收藏/追更/预约状态。
                self.sync_detail_cloud_buttons(ui);
            }
        }
    }

    fn page_of_episode(&self, detail: &EpisodeDetail, ep_index: u32) -> usize {
        let mut eps: Vec<&EpisodeItem> = detail.episodes.iter().collect();
        eps.sort_by_key(|e| e.index);
        eps.iter().position(|e| e.index == ep_index).map(|p| p / DETAIL_PAGE_SIZE).unwrap_or(0)
    }

    fn render_detail(&mut self, ui: &AppWindow) {
        let Some(cover_url) = self.detail.as_ref().map(|d| d.meta.cover.clone()) else { return };
        self.covers.ensure(&cover_url);
        for s in self.home_latest.iter() {
            self.covers.ensure(&s.cover);
        }
        for it in self.search_items.iter() {
            self.covers.ensure(&it.cover);
        }
        let Some(detail) = self.detail.as_ref() else { return };
        let detail_img = self.covers.image_for(&detail.meta.cover);
        let meta = &detail.meta;

        let mut eps: Vec<&EpisodeItem> = detail.episodes.iter().collect();
        eps.sort_by_key(|e| e.index);
        let total = if !eps.is_empty() { eps.len() } else { meta.episode_count as usize };
        let pages = if eps.is_empty() { 1 } else { (eps.len() + DETAIL_PAGE_SIZE - 1) / DETAIL_PAGE_SIZE };
        let page = self.detail_page.min(pages.saturating_sub(1));

        let selected = if eps.iter().any(|e| e.index == self.selected_ep) {
            self.selected_ep
        } else {
            eps.first().map(|e| e.index).unwrap_or(0)
        };

        // 顶部元信息
        let (c1, c2) = palette(&meta.series_id, &meta.title);
        ui.set_detail_cover(Poster {
            title: meta.title.as_str().into(),
            glyph: glyph(&meta.title).to_string().into(),
            c1,
            c2,
            series_id: meta.series_id.as_str().into(),
            has_cover: detail_img.is_some(),
            cover: detail_img.unwrap_or_default(),
            ..Poster::default()
        });
        ui.set_detail_title(meta.title.as_str().into());
        let meta_line = if total > 0 {
            format!("全 {total} 集 · {}", meta.status)
        } else {
            meta.status.clone()
        };
        ui.set_detail_meta_line(meta_line.into());
        ui.set_detail_tags_line(meta.tags.iter().take(3).cloned().collect::<Vec<_>>().join(" / ").into());
        ui.set_detail_intro(
            if meta.intro.trim().is_empty() {
                "暂无简介".to_string()
            } else {
                meta.intro.chars().take(200).collect::<String>()
            }
            .into(),
        );
        let tags: Vec<SharedString> = meta.tags.iter().take(4).map(|t| SharedString::from(t.as_str())).collect();
        ui.set_detail_tags(model(tags));
        let actors = meta.actors.iter().take(4).map(|a| a.name.clone()).collect::<Vec<_>>().join(" / ");
        ui.set_detail_actor_line(if actors.is_empty() { "暂无".to_string() } else { actors }.into());
        let type_line = meta.tags.iter().take(4).cloned().collect::<Vec<_>>().join(" / ");
        ui.set_detail_type_line(if type_line.is_empty() { "短剧".to_string() } else { type_line }.into());
        ui.set_detail_release_line(format_date(meta.create_time).into());
        ui.set_detail_play_line(
            if meta.play_count > 0 {
                format!("{} 次播放", fmt_wan(meta.play_count))
            } else {
                "—".to_string()
            }
            .into(),
        );

        // 选集分页
        let start = page * DETAIL_PAGE_SIZE;
        let end = (start + DETAIL_PAGE_SIZE).min(eps.len());
        let visible = if start < eps.len() { &eps[start..end] } else { &[][..] };
        let cache_mode = self.cache_mode;
        let cached_count = self
            .offline
            .items
            .iter()
            .filter(|it| it.series_id == meta.series_id)
            .count();
        let active_count = self
            .offline
            .tasks
            .iter()
            .filter(|t| {
                t.series_id == meta.series_id && matches!(t.state, DlState::Queued | DlState::Running)
            })
            .count();
        let mut rows: [Vec<EpisodeState>; 5] = Default::default();
        for (r, row) in rows.iter_mut().enumerate() {
            row.reserve(10);
            for c in 0..10 {
                let idx = r * 10 + c;
                if let Some(ep) = visible.get(idx) {
                    let mark = if self
                        .offline
                        .items
                        .iter()
                        .any(|it| it.series_id == meta.series_id && it.episode_index == ep.index)
                    {
                        1
                    } else if self.offline.tasks.iter().any(|t| {
                        t.series_id == meta.series_id
                            && t.episode_index == ep.index
                            && matches!(t.state, DlState::Queued | DlState::Running)
                    }) {
                        2
                    } else {
                        0
                    };
                    row.push(EpisodeState {
                        n: ep.index as i32,
                        state: if !cache_mode && ep.index == selected { 2 } else { 0 },
                        mark,
                    });
                } else {
                    row.push(EpisodeState { n: 0, state: 0, mark: 0 });
                }
            }
        }
        ui.set_detail_cache_mode(cache_mode);
        let hint = if cache_mode {
            if active_count > 0 {
                format!(
                    "缓存模式：{active_count} 集排队/缓存中 · 已缓存 {cached_count} 集 · 点击集数可取消"
                )
            } else {
                format!("缓存模式：点击集数加入或移出离线缓存（已缓存 {cached_count} 集）")
            }
        } else {
            "点击集数即可播放".to_string()
        };
        ui.set_detail_ep_hint(hint.into());
        ui.set_detail_ep_row1(model(std::mem::take(&mut rows[0])));
        ui.set_detail_ep_row2(model(std::mem::take(&mut rows[1])));
        ui.set_detail_ep_row3(model(std::mem::take(&mut rows[2])));
        ui.set_detail_ep_row4(model(std::mem::take(&mut rows[3])));
        ui.set_detail_ep_row5(model(std::mem::take(&mut rows[4])));
        ui.set_detail_ep_meta(format!("共 {} 集 · {}", eps.len(), meta.status).into());
        ui.set_detail_page_label(
            if eps.is_empty() {
                "暂无剧集".to_string()
            } else {
                format!("第 {}-{} 集 / 共 {} 集", eps[start].index, eps[end - 1].index, eps.len())
            }
            .into(),
        );
        ui.set_detail_has_prev_page(page > 0);
        ui.set_detail_has_next_page(end < eps.len());

        // “接着看”卡片
        if let Some(ep) = eps.iter().find(|e| e.index == selected) {
            let short = truncate_chars(&ep.title, 24);
            let title: String = format!("第 {} 集 · {short}", ep.index);
            ui.set_detail_focus_title(title.into());
            let hint = if ep.duration > 0 {
                format!("点击播放本集 · {} 分 {} 秒", ep.duration / 60, ep.duration % 60)
            } else {
                "点击播放本集".to_string()
            };
            ui.set_detail_focus_hint(hint.into());
            ui.set_detail_focus_ep(ep.index as i32);
        } else {
            ui.set_detail_focus_title("暂无剧集".into());
            ui.set_detail_focus_hint("".into());
            ui.set_detail_focus_ep(1);
        }

        // 相关推荐（来自已缓存的最新上架 / 搜索结果）
        let related = self.related_posters(&meta.series_id);
        ui.set_detail_related(model(related));
        self.sync_detail_cloud_buttons(ui);
        if let Some((msg, err)) = self.detail_notice.clone() {
            ui.set_detail_status(msg.into());
            ui.set_detail_status_error(err);
        } else {
            ui.set_detail_status("".into());
            ui.set_detail_status_error(false);
        }
    }

    fn related_posters(&self, current_sid: &str) -> Vec<Poster> {
        const RELATED_SHOW: usize = 12;
        let mut out: Vec<Poster> = Vec::new();
        for s in self.home_latest.iter() {
            if s.series_id != current_sid && !out.iter().any(|p| p.series_id.as_str() == s.series_id) {
                out.push(self.series_poster(s));
                if out.len() == RELATED_SHOW {
                    return out;
                }
            }
        }
        for it in self.search_items.iter() {
            if it.series_id != current_sid && !out.iter().any(|p| p.series_id.as_str() == it.series_id) {
                out.push(self.search_poster(it));
                if out.len() == RELATED_SHOW {
                    break;
                }
            }
        }
        out
    }

    pub fn episode_step(&mut self, ui: &AppWindow, delta: i32) {
        let Some(detail) = self.detail.as_ref() else { return };
        let pages = (detail.episodes.len() + DETAIL_PAGE_SIZE - 1) / DETAIL_PAGE_SIZE;
        let next = self.detail_page as i32 + delta;
        if next < 0 || next as usize >= pages.max(1) {
            return;
        }
        self.detail_page = next as usize;
        self.render_detail(ui);
    }

    // ------------------------------ 播放器 ------------------------------

    pub fn play_episode(&mut self, ui: &AppWindow, episode_index: u32) {
        let Some(detail) = self.detail.as_ref() else { return };
        let Some(ep) = detail.episodes.iter().find(|e| e.index == episode_index).cloned() else { return };
        let series_id = detail.meta.series_id.clone();
        let title = detail.meta.title.clone();
        let cover = detail.meta.cover.clone();
        let total = if detail.meta.episode_count > 0 {
            detail.meta.episode_count
        } else {
            detail.episodes.len() as u32
        };
        self.selected_ep = ep.index;
        self.player_return_page = match ui.get_page() {
            6 => 6,
            3 => 3,
            4 => self.player_return_page,
            _ => 0,
        };
        if ui.get_page() == 6 {
            self.render_detail(ui);
        }
        self.start_video_model(ui, series_id, title, cover, total, ep.index, ep.title.clone(), ep.vid.clone());
    }

    /// 「继续观看」点击：按本地播放历史续播上次看到的那一集。
    pub fn resume_play(&mut self, ui: &AppWindow, raw_series_id: &str, episode_index: u32) {
        let sid = raw_series_id.trim();
        if sid.is_empty() {
            return;
        }
        let ep = episode_index.max(1);
        self.player_return_page = if ui.get_page() == 3 { 3 } else { 0 };
        if let Some(rec) = self.play_history.iter().find(|r| r.series_id == sid).cloned() {
            self.request_play_series(ui, &rec.series_id, &rec.title, rec.episode_count, ep);
        } else {
            self.request_play_series(ui, sid, "", 0, ep);
        }
    }

    /// 清空本地播放历史（只删除本应用的 play-history.json 记录内容）。
    /// 手动清理普通播放缓存（保留离线缓存与当前正在播放的缓存文件）。
    pub fn clear_media_cache(&mut self, ui: &AppWindow) {
        let Some(store) = self.store.as_ref() else { return };
        let current = if self.player_session.is_some() && !self.player_media_key.is_empty() {
            format!("{}.mp4", self.player_media_key)
        } else {
            String::new()
        };
        let r = crate::cache::maintain(
            store.root(),
            &current,
            0,
            crate::cache::TMP_TTL,
            SystemTime::now(),
        );
        println!("[m6] manual cache clear: {}", crate::cache::summary(&r));
        self.set_settings_status(ui, "已清理可清理的媒体缓存（当前播放与离线文件保留）".into(), false);
        self.render_profile(ui);
    }

    pub fn clear_play_history(&mut self, ui: &AppWindow) {
        if self.play_history.is_empty() {
            self.set_settings_status(ui, "暂无可清理的播放记录".into(), false);
            return;
        }
        self.play_history.clear();
        if let Some(store) = self.store.as_ref() {
            if let Err(e) = store.write_json(PLAY_HISTORY_FILE, &self.play_history) {
                eprintln!("[m1] 清空播放历史失败: {e}");
            }
        }
        println!("[m1] play history cleared");
        self.set_settings_status(ui, "已清空播放记录".into(), false);
        self.render_profile(ui);
    }

    /// 清空本机搜索历史（仅本地 `search-history.json`，不访问网络）。
    pub fn clear_search_history(&mut self, ui: &AppWindow) {
        if self.history.is_empty() {
            self.set_settings_status(ui, "暂无可清理的搜索历史".into(), false);
            return;
        }
        self.history.clear();
        if let Some(store) = self.store.as_ref() {
            if let Err(e) = store.write_json(HISTORY_FILE, &self.history) {
                eprintln!("[m1] 清空搜索历史失败: {e}");
            }
        }
        println!("[m1] search history cleared");
        self.set_settings_status(ui, "已清空搜索历史".into(), false);
        self.render_history(ui);
        self.render_profile(ui);
    }

    fn set_settings_status(&mut self, ui: &AppWindow, text: String, error: bool) {
        self.settings_status = text.clone();
        self.settings_status_error = error;
        ui.set_settings_status(text.into());
        ui.set_settings_status_error(error);
    }

    fn record_play(&mut self, ui: &AppWindow, mut rec: PlayRecord) {
        if rec.series_id.is_empty() {
            return;
        }
        rec.episode_title = episode_caption(&rec.episode_title);
        self.play_history.retain(|r| r.series_id != rec.series_id);
        self.play_history.insert(0, rec);
        self.play_history.truncate(PLAY_HISTORY_KEEP);
        if let Some(store) = self.store.as_ref() {
            if let Err(e) = store.write_json(PLAY_HISTORY_FILE, &self.play_history) {
                eprintln!("[m1] 保存播放历史失败: {e}");
            }
        }
        let first = self
            .play_history
            .first()
            .map(|r| (r.episode_index, truncate_chars(&r.title, 16)));
        println!("[m1] play history: count={} latest={first:?}", self.play_history.len());
        self.render_profile(ui);
    }

    fn request_play_series(
        &mut self,
        ui: &AppWindow,
        series_id: &str,
        title: &str,
        episode_count: u32,
        episode_index: u32,
    ) {
        self.stop_player(ui);
        self.player_offline = false;
        self.player_seq += 1;
        let seq = self.player_seq;
        let cover = self
            .play_history
            .iter()
            .find(|r| r.series_id == series_id)
            .map(|r| r.cover.clone())
            .unwrap_or_default();
        self.player = Some(PlayerCtx {
            series_id: series_id.to_string(),
            title: title.to_string(),
            cover,
            episode_count,
            episode_index,
            episode_title: String::new(),
            video_id: String::new(),
            tracks: Vec::new(),
            track_idx: 0,
            duration: 0.0,
        });
        ui.set_page(4);
        ui.set_player_title(if title.is_empty() { "加载中…".into() } else { title.into() });
        ui.set_player_episode_line(
            if episode_count > 0 {
                format!("第 {episode_index} 集 · 共 {episode_count} 集 · 正在加载剧集…")
            } else {
                format!("第 {episode_index} 集 · 正在加载剧集…")
            }
            .into(),
        );
        ui.set_player_quality_label("".into());
        ui.set_player_center_big("…".into());
        ui.set_player_center_note("正在加载剧集与真实播放模型…".into());
        ui.set_player_track_info("".into());
        ui.set_player_caption("".into());
        ui.set_player_time_label("00:00 / --:--".into());
        ui.set_player_progress(0.0);
        ui.set_player_loading(true);
        ui.set_player_error(false);
        let _ = self.tx.send(Cmd::PlaySeries {
            seq,
            series_id: series_id.to_string(),
            episode_index,
        });
        println!("[m1] play requested: series={series_id} ep={episode_index}");
    }

    /// 自动化 / 直达入口：按 series_id 加载并直接播放指定集（无需先打开详情页）。
    pub fn play_series_direct(&mut self, ui: &AppWindow, series_id: &str, episode_index: u32) {
        let sid = series_id.trim();
        if sid.is_empty() {
            return;
        }
        self.player_return_page = 0;
        self.request_play_series(ui, sid, "", 0, episode_index.max(1));
    }

    fn start_video_model(
        &mut self,
        ui: &AppWindow,
        series_id: String,
        title: String,
        cover: String,
        episode_count: u32,
        episode_index: u32,
        episode_title: String,
        video_id: String,
    ) {
        self.stop_player(ui);
        self.player_offline = false;
        self.player_seq += 1;
        let seq = self.player_seq;
        self.player = Some(PlayerCtx {
            series_id,
            title: title.clone(),
            cover,
            episode_count,
            episode_index,
            episode_title: episode_title.clone(),
            video_id: video_id.clone(),
            tracks: Vec::new(),
            track_idx: 0,
            duration: 0.0,
        });
        ui.set_page(4);
        ui.set_player_title(title.into());
        ui.set_player_episode_line(
            format!("第 {episode_index} 集 · 共 {episode_count} 集 · 正在获取播放地址…").into(),
        );
        ui.set_player_quality_label("".into());
        ui.set_player_center_big("…".into());
        ui.set_player_center_note("正在请求真实播放模型…".into());
        ui.set_player_track_info("".into());
        ui.set_player_caption(episode_caption(&episode_title).into());
        ui.set_player_time_label("00:00 / --:--".into());
        ui.set_player_progress(0.0);
        ui.set_player_loading(true);
        ui.set_player_error(false);
        let _ = self.tx.send(Cmd::VideoModel { seq, video_id });
        println!("[m1] video_model requested: ep={episode_index}");
    }

    fn apply_video_model(&mut self, ui: &AppWindow, seq: u64, result: Result<VideoModelInfo, String>) {
        if seq != self.player_seq {
            return;
        }
        match result {
            Ok(model) => {
                let raw_count = model.tracks.len();
                let mut tracks: Vec<VideoTrack> = model
                    .tracks
                    .into_iter()
                    .filter(|t| !t.main_url.is_empty() && track_codec_supported(&t.codec_type))
                    .collect();
                let dropped = raw_count.saturating_sub(tracks.len());
                tracks.sort_by(|a, b| b.height.cmp(&a.height).then(b.bitrate.cmp(&a.bitrate)));
                if tracks.is_empty() {
                    self.player_error_ui(ui, "播放模型未返回可用清晰度".to_string());
                    return;
                }
                let duration = model.duration;
                if let Some(ctx) = self.player.as_mut() {
                    ctx.tracks = tracks;
                    ctx.duration = duration;
                    println!(
                        "[m1] video_model ok: video={} tracks={} dropped={} duration={:.1}s",
                        model.video_id,
                        ctx.tracks.len(),
                        dropped,
                        duration
                    );
                }
                self.apply_quality_policy();
                self.render_player(ui);
                let stamp = now_ms();
                if let Some(rec) = self.player.as_ref().map(|ctx| PlayRecord {
                    series_id: ctx.series_id.clone(),
                    title: ctx.title.clone(),
                    cover: ctx.cover.clone(),
                    episode_index: ctx.episode_index,
                    episode_count: ctx.episode_count,
                    episode_title: ctx.episode_title.clone(),
                    video_id: ctx.video_id.clone(),
                    position_ms: 0,
                    watched_at_ms: stamp,
                    updated_at_ms: stamp,
                }) {
                    self.record_play(ui, rec);
                }
                self.ensure_media(ui, 0.0, false);
            }
            Err(e) => {
                println!("[m1] video_model failed: err={e}");
                self.player_error_ui(ui, format!("获取播放地址失败：{e}"));
            }
        }
    }

    fn apply_playback(&mut self, ui: &AppWindow, seq: u64, result: Result<PlaybackData, String>) {
        if seq != self.player_seq {
            return;
        }
        match result {
            Ok(data) => {
                let raw_count = data.model.tracks.len();
                let mut tracks: Vec<VideoTrack> = data
                    .model
                    .tracks
                    .into_iter()
                    .filter(|t| !t.main_url.is_empty() && track_codec_supported(&t.codec_type))
                    .collect();
                let dropped = raw_count.saturating_sub(tracks.len());
                tracks.sort_by(|a, b| b.height.cmp(&a.height).then(b.bitrate.cmp(&a.bitrate)));
                if tracks.is_empty() {
                    self.player_error_ui(ui, "播放模型未返回可用清晰度".to_string());
                    return;
                }
                let duration = data.model.duration;
                let total = if data.detail.meta.episode_count > 0 {
                    data.detail.meta.episode_count
                } else {
                    data.detail.episodes.len() as u32
                };
                let series_id = data.detail.meta.series_id.clone();
                let title = data.detail.meta.title.clone();
                let cover = data.detail.meta.cover.clone();
                self.selected_ep = data.episode.index;
                self.detail_page = self.page_of_episode(&data.detail, data.episode.index);
                self.detail_series_id = series_id.clone();
                println!(
                    "[m1] playback ok: series={} title={:?} ep={} tracks={} dropped={} duration={:.1}s",
                    series_id,
                    title,
                    data.episode.index,
                    tracks.len(),
                    dropped,
                    duration
                );
                self.detail = Some(data.detail);
                self.render_detail(ui);
                if let Some(ctx) = self.player.as_mut() {
                    ctx.series_id = series_id;
                    ctx.title = title;
                    ctx.cover = cover;
                    ctx.episode_count = total;
                    ctx.episode_index = data.episode.index;
                    ctx.episode_title = data.episode.title.clone();
                    ctx.video_id = data.episode.vid.clone();
                    ctx.tracks = tracks;
                    ctx.duration = duration;
                }
                self.apply_quality_policy();
                self.render_player(ui);
                let stamp = now_ms();
                if let Some(rec) = self.player.as_ref().map(|ctx| PlayRecord {
                    series_id: ctx.series_id.clone(),
                    title: ctx.title.clone(),
                    cover: ctx.cover.clone(),
                    episode_index: ctx.episode_index,
                    episode_count: ctx.episode_count,
                    episode_title: ctx.episode_title.clone(),
                    video_id: ctx.video_id.clone(),
                    position_ms: 0,
                    watched_at_ms: stamp,
                    updated_at_ms: stamp,
                }) {
                    self.record_play(ui, rec);
                }
                self.ensure_media(ui, 0.0, false);
            }
            Err(e) => {
                println!("[m1] playback failed: err={e}");
                self.player_error_ui(ui, e);
            }
        }
    }

    fn player_error_ui(&self, ui: &AppWindow, message: String) {
        ui.set_player_loading(false);
        ui.set_player_error(true);
        ui.set_player_quality_open(false);
        ui.set_player_center_big("!".into());
        ui.set_player_center_note(message.into());
        ui.set_player_quality_label("".into());
        ui.set_player_track_info("".into());
        ui.set_player_time_label("00:00 / --:--".into());
    }

    /// 在停止/暂停播放前，把当前真实播放位置写回本地播放历史（供云进度同步使用）。
    fn update_current_progress(&mut self) {
        let Some(session) = self.player_session.as_ref() else { return };
        let st = session.status();
        if !st.position.is_finite() || st.position <= 0.0 {
            return;
        }
        let Some((series_id, episode_index, episode_count, episode_title, video_id)) =
            self.player.as_ref().map(|ctx| {
                (
                    ctx.series_id.clone(),
                    ctx.episode_index,
                    ctx.episode_count,
                    ctx.episode_title.clone(),
                    ctx.video_id.clone(),
                )
            })
        else {
            return;
        };
        let pos_ms = (st.position * 1000.0).round().clamp(1.0, 86_400_000.0) as u64;
        let stamp = now_ms();
        let Some(rec) = self.play_history.iter_mut().find(|r| r.series_id == series_id) else {
            return;
        };
        rec.episode_index = episode_index;
        if episode_count > 0 {
            rec.episode_count = episode_count;
        }
        if !episode_title.is_empty() {
            rec.episode_title = episode_caption(&episode_title);
        }
        if !video_id.is_empty() {
            rec.video_id = video_id;
        }
        rec.position_ms = pos_ms;
        rec.watched_at_ms = stamp;
        rec.updated_at_ms = stamp;
        if let Some(store) = self.store.as_ref() {
            if let Err(e) = store.write_json(PLAY_HISTORY_FILE, &self.play_history) {
                eprintln!("[m6] 保存播放进度失败: {e}");
            }
        }
        println!("[m6] progress captured: ep={episode_index} pos_ms={pos_ms}");
    }

    fn stop_player(&mut self, ui: &AppWindow) {
        self.update_current_progress();
        if self.player_session.take().is_some() {
            println!("[m2] player stopped");
        }
        self.player_media_key.clear();
        self.player_loading_media = false;
        self.player_pending_start = 0.0;
        self.player_ended = false;
        self.player_logged_playing = false;
        self.player_controls_visible = true;
        self.player_last_activity = Instant::now();
        ui.set_player_has_frame(false);
        ui.set_player_paused(false);
        ui.set_player_ended(false);
        ui.set_player_quality_open(false);
        ui.set_player_controls_visible(true);
        ui.set_player_frame(Image::default());
    }

    /// 按「自动 / 手动清晰度」策略为当前剧集选择轨道（tracks 已按高度降序）。
    fn apply_quality_policy(&mut self) {
        let manual = !self.player_auto_quality;
        let pref = self.player_quality_height;
        let Some(ctx) = self.player.as_mut() else { return };
        if ctx.tracks.is_empty() {
            ctx.track_idx = 0;
            return;
        }
        ctx.track_idx = if manual {
            pref.and_then(|h| ctx.tracks.iter().position(|t| t.height == h)).unwrap_or(0)
        } else {
            0
        };
    }

    /// 播放器任意交互：重置自动隐藏计时并恢复控制栏显示。
    fn player_touch(&mut self, ui: &AppWindow) {
        self.player_last_activity = Instant::now();
        if !self.player_controls_visible {
            self.player_controls_visible = true;
            ui.set_player_controls_visible(true);
        }
    }

    /// 视频区域点击：控制栏隐藏时点击可重新唤出。
    pub fn player_activity(&mut self, ui: &AppWindow) {
        self.player_touch(ui);
    }

    fn ensure_media(&mut self, ui: &AppWindow, start_secs: f64, force: bool) {
        let Some(ctx) = self.player.as_ref() else { return };
        let Some(track) = ctx.tracks.get(ctx.track_idx).cloned() else { return };
        let video_id = ctx.video_id.clone();
        let episode_index = ctx.episode_index;
        let duration = ctx.duration;
        let key = format!("{video_id}_{}", track.height);
        if !force && self.player_media_key == key && self.player_session.is_some() {
            return;
        }
        self.stop_player(ui);
        self.player_seq += 1;
        let seq = self.player_seq;
        self.player_media_key = key.clone();
        self.player_pending_start = start_secs;
        self.player_loading_media = true;
        self.player_ended = false;
        self.player_logged_playing = false;
        ui.set_player_loading(true);
        ui.set_player_error(false);
        ui.set_player_paused(false);
        ui.set_player_ended(false);
        ui.set_player_has_frame(false);
        ui.set_player_frame(Image::default());
        ui.set_player_progress(if duration > 0.0 { (start_secs / duration) as f32 } else { 0.0 });
        ui.set_player_time_label(format!("{} / {}", fmt_time(start_secs), fmt_time(duration)).into());
        let label = quality_label(&track);
        ui.set_player_center_big("…".into());
        ui.set_player_center_note(format!("正在下载并解密第 {episode_index} 集（{label}）…").into());
        let Some(store) = self.store.as_ref() else {
            self.player_loading_media = false;
            self.player_error_ui(ui, "数据目录不可用，无法缓存播放媒体".into());
            return;
        };
        let media_path = store.root().join(MEDIA_SUBDIR).join(format!("{key}.mp4"));
        if let Ok(meta) = std::fs::metadata(&media_path) {
            if meta.len() > 1024 {
                println!("[m2] cache hit: key={key} bytes={}", meta.len());
                crate::cache::touch_file(&media_path);
                self.start_player_session(ui, media_path, start_secs, duration);
                return;
            }
        }
        if track.encrypt && track.spade_a.is_empty() {
            self.player_loading_media = false;
            self.player_error_ui(ui, "该清晰度需要解密但缺少内容密钥".into());
            return;
        }
        let _ = self.tx.send(Cmd::PrepareMedia {
            seq,
            video_id: video_id.clone(),
            main_url: track.main_url.clone(),
            encrypt: track.encrypt,
            spade_a: track.spade_a.clone(),
            cache_key: key.clone(),
        });
        println!("[m2] media requested: ep={episode_index} key={key} encrypt={}", track.encrypt);
    }

    fn start_player_session(&mut self, ui: &AppWindow, path: std::path::PathBuf, start_secs: f64, duration: f64) {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        self.player_session = Some(PlayerSession::open_with_settings(
            &path,
            start_secs,
            duration,
            self.player_speed,
            self.player_volume,
        ));
        self.player_loading_media = false;
        self.player_ended = false;
        self.player_logged_playing = false;
        self.player_controls_visible = true;
        self.player_last_activity = Instant::now();
        ui.set_player_loading(true);
        ui.set_player_error(false);
        ui.set_player_paused(false);
        ui.set_player_ended(false);
        ui.set_player_controls_visible(true);
        ui.set_player_center_big("…".into());
        ui.set_player_center_note("正在准备画面与音频…".into());
        println!(
            "[m2] session opened: file={name} start={start_secs:.2}s speed={:.2}x volume={:.0}%",
            self.player_speed,
            self.player_volume * 100.0
        );
    }

    fn apply_media_ready(&mut self, ui: &AppWindow, seq: u64, result: Result<MediaReady, String>) {
        if seq != self.player_seq {
            return;
        }
        match result {
            Ok(ready) => {
                println!(
                    "[m2] media ready: video={} key={} cached={} {}",
                    ready.video_id, ready.cache_key, ready.cached, ready.stats
                );
                let start = self.player_pending_start;
                let duration = self.player.as_ref().map(|c| c.duration).unwrap_or(0.0);
                self.player_media_key = ready.cache_key;
                crate::cache::touch_file(&ready.path);
                self.start_player_session(ui, ready.path, start, duration);
                if let Some(store) = self.store.as_ref() {
                    let current = format!("{}.mp4", self.player_media_key);
                    let r = crate::cache::maintain(
                        store.root(),
                        &current,
                        crate::cache::MEDIA_CACHE_LIMIT_BYTES,
                        crate::cache::TMP_TTL,
                        SystemTime::now(),
                    );
                    if r.removed_files > 0 || r.tmp_removed > 0 {
                        println!("[m6] cache trim: {}", crate::cache::summary(&r));
                    }
                }
            }
            Err(e) => {
                println!("[m2] media failed: {e}");
                self.player_loading_media = false;
                self.player_error_ui(ui, format!("加载媒体失败：{e}"));
            }
        }
    }

    fn poll_player(&mut self, ui: &AppWindow) {
        let (frame, st) = {
            let Some(session) = self.player_session.as_mut() else { return };
            (session.take_frame(), session.status())
        };
        if let Some(frame) = frame {
            let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(frame.width, frame.height);
            let bytes = buffer.make_mut_bytes();
            if bytes.len() == frame.rgba.len() {
                bytes.copy_from_slice(&frame.rgba);
                ui.set_player_frame(Image::from_rgba8(buffer));
                ui.set_player_has_frame(true);
            }
        }
        let ctx_duration = self.player.as_ref().map(|c| c.duration).unwrap_or(0.0);
        let duration = if st.duration > 0.0 && st.duration.is_finite() { st.duration } else { ctx_duration };
        let pos = if duration > 0.0 { st.position.clamp(0.0, duration) } else { st.position.max(0.0) };
        let progress = if duration > 0.0 { (pos / duration) as f32 } else { 0.0 };
        ui.set_player_progress(progress);
        ui.set_player_time_label(format!("{} / {}", fmt_time(pos), fmt_time(duration)).into());
        match &st.state {
            PlayState::Preparing => {}
            PlayState::Playing => {
                ui.set_player_paused(false);
                ui.set_player_loading(false);
                ui.set_player_error(false);
                if !self.player_logged_playing {
                    self.player_logged_playing = true;
                    let (ep, total) = self.player.as_ref().map(|c| (c.episode_index, c.episode_count)).unwrap_or((0, 0));
                    let sum = st.summary.as_ref();
                    println!(
                        "[m2] playing: ep={}/{} pos={:.2}s frames={} audio_pcm={:.2}s size={}x{} video={} audio={}",
                        ep,
                        total,
                        pos,
                        st.frames,
                        st.audio_secs,
                        sum.map(|s| s.width).unwrap_or(0),
                        sum.map(|s| s.height).unwrap_or(0),
                        sum.map(|s| s.video_codec.as_str()).unwrap_or("?"),
                        sum.map(|s| s.audio_codec.as_str()).unwrap_or("?")
                    );
                }
            }
            PlayState::Paused => {
                ui.set_player_paused(true);
                ui.set_player_loading(false);
                ui.set_player_error(false);
                if !self.player_controls_visible {
                    self.player_controls_visible = true;
                    ui.set_player_controls_visible(true);
                    self.player_last_activity = Instant::now();
                }
            }
            PlayState::Ended => {
                ui.set_player_loading(false);
                if !self.player_ended {
                    self.player_ended = true;
                    let (series_id, ep, total) = self
                        .player
                        .as_ref()
                        .map(|c| (c.series_id.clone(), c.episode_index, c.episode_count))
                        .unwrap_or_default();
                    let offline = self.player_offline;
                    println!(
                        "[m2] ended: ep={ep}/{total} frames={} pos={:.2}s offline={offline}",
                        st.frames, pos
                    );
                    let (has_next, ended_label) = if offline {
                        let has_next = ep > 0
                            && self
                                .offline
                                .items
                                .iter()
                                .any(|it| it.series_id == series_id && it.episode_index == ep + 1);
                        let has_later = ep > 0
                            && self
                                .offline
                                .items
                                .iter()
                                .any(|it| it.series_id == series_id && it.episode_index > ep);
                        (
                            has_next,
                            if has_later {
                                "下一集未缓存 · 点击重播"
                            } else {
                                "已播完已缓存的最后一集 · 点击重播"
                            },
                        )
                    } else {
                        (
                            total > 1 && ep > 0 && ep < total,
                            "已播完最后一集 · 点击重播",
                        )
                    };
                    if has_next {
                        eprintln!("[m2] auto next episode: {} -> {}", ep, ep + 1);
                        self.player_adjacent(ui, 1);
                        return;
                    }
                    ui.set_player_ended_label(ended_label.into());
                    ui.set_player_ended(true);
                    ui.set_player_paused(true);
                    if !self.player_controls_visible {
                        self.player_controls_visible = true;
                        ui.set_player_controls_visible(true);
                        self.player_last_activity = Instant::now();
                    }
                }
            }
            PlayState::Error(msg) => {
                let m = msg.clone();
                println!("[m2] player error state: {m}");
                self.player_session = None;
                self.player_loading_media = false;
                self.player_ended = false;
                self.player_logged_playing = false;
                self.player_error_ui(ui, format!("播放失败：{m}"));
            }
        }
        let playing = matches!(st.state, PlayState::Playing);
        if playing {
            if self.player_controls_visible
                && !ui.get_player_quality_open()
                && self.player_last_activity.elapsed() >= PLAYER_CONTROLS_TIMEOUT
            {
                self.player_controls_visible = false;
                ui.set_player_controls_visible(false);
            }
        } else if !self.player_controls_visible {
            self.player_controls_visible = true;
            ui.set_player_controls_visible(true);
            self.player_last_activity = Instant::now();
        }
    }

    /// 倍速按钮：按 1.00 → 1.25 → 1.50 → 2.00 → 0.75 → 0.50 → 1.00 循环切换。
    pub fn player_cycle_speed(&mut self, ui: &AppWindow) {
        self.player_touch(ui);
        let next = next_player_speed(self.player_speed);
        self.player_speed = next;
        ui.set_player_speed_label(format!("{next:.2}x").into());
        if let Some(session) = self.player_session.as_ref() {
            session.set_speed(next);
        }
        println!("[m2] speed select -> {next:.2}x");
    }

    /// 音量滑块回调：`ratio` 为 0.0..=1.0（越界值在 Rust 侧夹紧）。
    pub fn player_set_volume(&mut self, ui: &AppWindow, ratio: f32) {
        self.player_touch(ui);
        let v = ratio.clamp(0.0, 1.0);
        self.player_volume = v;
        ui.set_player_volume(v);
        if let Some(session) = self.player_session.as_ref() {
            session.set_volume(v);
        }
        if (v - self.player_volume_logged).abs() >= 0.1 || v <= 0.001 || v >= 0.999 {
            self.player_volume_logged = v;
            println!("[m2] volume -> {:.0}%", v * 100.0);
        }
    }

    pub fn toggle_play(&mut self, ui: &AppWindow) {
        self.player_touch(ui);
        let state = match self.player_session.as_ref() {
            Some(session) => session.status().state,
            None => {
                let has_media_tracks = self.player.as_ref().map(|c| !c.tracks.is_empty()).unwrap_or(false);
                if !self.player_loading_media && has_media_tracks {
                    self.retry_player(ui);
                }
                return;
            }
        };
        match state {
            PlayState::Ended => {
                self.player_ended = false;
                if self.player_offline {
                    let target = self.player.as_ref().map(|c| (c.series_id.clone(), c.episode_index));
                    let item = target.and_then(|(sid, ep)| {
                        self.offline
                            .items
                            .iter()
                            .find(|it| it.series_id == sid && it.episode_index == ep)
                            .cloned()
                    });
                    if let Some(item) = item {
                        self.play_offline_item(ui, item);
                    }
                } else {
                    self.ensure_media(ui, 0.0, true);
                }
                return;
            }
            PlayState::Error(_) => {
                self.retry_player(ui);
                return;
            }
            _ => {}
        }
        let paused = match self.player_session.as_ref() {
            Some(session) => session.toggle_pause(),
            None => return,
        };
        ui.set_player_paused(paused);
        if paused {
            self.update_current_progress();
        }
        println!("[m2] toggle pause -> paused={paused}");
    }

    pub fn player_seek(&mut self, ui: &AppWindow, fraction: f32) {
        self.player_touch(ui);
        let Some(session) = self.player_session.as_ref() else { return };
        let st = session.status();
        let duration = if st.duration > 0.0 {
            st.duration
        } else {
            self.player.as_ref().map(|c| c.duration).unwrap_or(0.0)
        };
        if duration <= 0.0 {
            return;
        }
        let f = fraction.clamp(0.0, 1.0);
        let target = ((f as f64) * duration).clamp(0.0, (duration - 0.2).max(0.0));
        session.seek(target);
        ui.set_player_progress(f);
        ui.set_player_time_label(format!("{} / {}", fmt_time(target), fmt_time(duration)).into());
        println!("[m2] ui seek -> {target:.2}s ({:.0}%)", f * 100.0);
    }

    /// 跳过片头：无上游片头时长元数据，按当前进度向前跳过固定 5 秒（接近结尾时夹取到结尾前）。
    pub fn player_skip_intro(&mut self, ui: &AppWindow) {
        self.player_touch(ui);
        let Some(session) = self.player_session.as_ref() else { return };
        let st = session.status();
        let duration = if st.duration > 0.0 {
            st.duration
        } else {
            self.player.as_ref().map(|c| c.duration).unwrap_or(0.0)
        };
        if duration <= 0.0 {
            return;
        }
        let target = (st.position + PLAYER_INTRO_SKIP_SECS).clamp(0.0, (duration - 0.2).max(0.0));
        if target <= st.position + 0.05 {
            return;
        }
        session.seek(target);
        let f = (target / duration).clamp(0.0, 1.0) as f32;
        ui.set_player_progress(f);
        ui.set_player_time_label(format!("{} / {}", fmt_time(target), fmt_time(duration)).into());
        println!("[m2] skip intro -> {target:.2}s (+{PLAYER_INTRO_SKIP_SECS:.0}s)");
    }

    pub fn player_adjacent(&mut self, ui: &AppWindow, delta: i32) {
        self.player_touch(ui);
        let Some(ctx) = self.player.as_ref() else { return };
        let next = ctx.episode_index as i32 + delta;
        if next < 1 {
            return;
        }
        let target = next as u32;
        if ctx.episode_count > 0 && target > ctx.episode_count {
            return;
        }
        let series_id = ctx.series_id.clone();
        let title = ctx.title.clone();
        let count = ctx.episode_count;
        let from_ep = ctx.episode_index;
        if self.player_offline {
            let item = self
                .offline
                .items
                .iter()
                .find(|it| it.series_id == series_id && it.episode_index == target)
                .cloned();
            match item {
                Some(item) => {
                    println!("[m3] offline switch episode: {from_ep} -> {target}");
                    self.play_offline_item(ui, item);
                }
                None => {
                    println!("[m3] offline switch skipped: ep={target} not cached");
                }
            }
            return;
        }
        let in_detail = self
            .detail
            .as_ref()
            .map(|d| d.meta.series_id == series_id && d.episodes.iter().any(|e| e.index == target))
            .unwrap_or(false);
        println!("[m2] switch episode: {} -> {}", from_ep, target);
        if in_detail {
            self.play_episode(ui, target);
        } else {
            self.request_play_series(ui, &series_id, &title, count, target);
        }
    }

    fn render_player(&self, ui: &AppWindow) {
        let Some(ctx) = self.player.as_ref() else { return };
        let Some(track) = ctx.tracks.get(ctx.track_idx) else { return };
        let label = quality_label(track);
        let codec = if track.codec_type.trim().is_empty() {
            "未知编码".to_string()
        } else {
            track.codec_type.trim().to_ascii_uppercase()
        };
        let enc = if track.encrypt {
            if track.kid.is_empty() {
                "加密".to_string()
            } else {
                "CENC-AES-CTR 加密".to_string()
            }
        } else {
            "未加密".to_string()
        };
        let size_mb = track.size as f64 / (1024.0 * 1024.0);
        let bitrate_kbps = track.bitrate as f64 / 1000.0;

        let offline = self.player_offline;
        let auto_quality = self.player_auto_quality && !offline && ctx.tracks.len() > 1;
        let quality_button = if auto_quality {
            format!("自动·{}", quality_label(track))
        } else {
            label.clone()
        };
        ui.set_player_title(ctx.title.as_str().into());
        ui.set_player_episode_line(
            if offline {
                format!(
                    "第 {} 集 · 共 {} 集 · 离线缓存",
                    ctx.episode_index, ctx.episode_count
                )
            } else {
                format!(
                    "第 {} 集 · 共 {} 集 · {}{}",
                    ctx.episode_index,
                    ctx.episode_count,
                    if auto_quality { "自动 " } else { "" },
                    label
                )
            }
            .into(),
        );
        ui.set_player_quality_label(quality_button.into());
        ui.set_player_speed_label(format!("{:.2}x", self.player_speed).into());
        ui.set_player_volume(self.player_volume);
        ui.set_player_center_big(label.as_str().into());
        ui.set_player_center_note(
            if offline {
                format!("离线播放 · 本地缓存 · {} · 无需网络", label)
            } else {
                format!("已获取真实播放地址 · {} 档清晰度 · {} · 正在准备播放…", ctx.tracks.len(), enc)
            }
            .into(),
        );
        ui.set_player_track_info(
            if offline {
                format!("本地文件 · {:.1} MB · {} · 离线可播", size_mb, label)
            } else {
                format!(
                    "{}×{} · {} · {:.0} kbps · {:.1} MB · {}",
                    track.width, track.height, codec, bitrate_kbps, size_mb, enc
                )
            }
            .into(),
        );
        ui.set_player_caption(episode_caption(&ctx.episode_title).into());
        ui.set_player_time_label(format!("00:00 / {}", fmt_time(ctx.duration)).into());
        ui.set_player_progress(0.0);
        ui.set_player_loading(false);
        ui.set_player_error(false);
        self.render_quality_menu(ui, false);
    }

    fn render_quality_menu(&self, ui: &AppWindow, open: bool) {
        let Some(ctx) = self.player.as_ref() else {
            ui.set_player_qualities(ModelRc::new(VecModel::from(Vec::<QualityItem>::new())));
            ui.set_player_quality_open(false);
            return;
        };
        let auto_on = self.player_auto_quality;
        let mut items: Vec<QualityItem> = Vec::with_capacity(ctx.tracks.len() + 1);
        items.push(QualityItem {
            label: "自动".into(),
            tag: "推荐".into(),
            selected: auto_on,
        });
        for (i, t) in ctx.tracks.iter().enumerate() {
            let label = format!("{} {}", quality_label(t), quality_suffix(t));
            items.push(QualityItem {
                label: label.into(),
                tag: "".into(),
                selected: !auto_on && i == ctx.track_idx,
            });
        }
        let has_tracks = !ctx.tracks.is_empty();
        ui.set_player_qualities(ModelRc::new(VecModel::from(items)));
        ui.set_player_quality_open(open && has_tracks);
    }

    pub fn toggle_quality_menu(&mut self, ui: &AppWindow) {
        let has_tracks = self.player.as_ref().map(|c| !c.tracks.is_empty()).unwrap_or(false);
        if !has_tracks {
            return;
        }
        self.player_touch(ui);
        let open = !ui.get_player_quality_open();
        if open {
            // 打开菜单期间保持控制栏可见，避免自动隐藏。
            self.player_last_activity = Instant::now();
        }
        self.render_quality_menu(ui, open);
    }

    pub fn close_quality_menu(&mut self, ui: &AppWindow) {
        self.player_touch(ui);
        ui.set_player_quality_open(false);
    }

    pub fn pick_quality(&mut self, ui: &AppWindow, idx: i32) {
        self.player_touch(ui);
        let Some(ctx) = self.player.as_ref() else { return };
        let track_count = ctx.tracks.len();
        if track_count == 0 || idx < 0 || (idx as usize) > track_count {
            ui.set_player_quality_open(false);
            return;
        }
        let old_effective = ctx.track_idx;
        let (new_auto, new_idx, height) = if idx == 0 {
            self.player_auto_quality = true;
            self.player_quality_height = None;
            (true, 0usize, None)
        } else {
            let ti = idx as usize - 1;
            let h = ctx.tracks[ti].height;
            self.player_auto_quality = false;
            self.player_quality_height = Some(h);
            (false, ti, Some(h))
        };
        let label = {
            let Some(ctx) = self.player.as_mut() else { return };
            ctx.track_idx = new_idx;
            let t = &ctx.tracks[new_idx];
            if new_auto {
                format!("自动 {}", quality_label(t))
            } else {
                format!("{} {}", quality_label(t), quality_suffix(t))
            }
        };
        println!(
            "[m2] quality pick -> {label} (auto={new_auto} index={new_idx} height={})",
            height.map(|h| h.to_string()).unwrap_or_else(|| "-".into())
        );
        ui.set_player_quality_open(false);
        self.render_player(ui);
        if old_effective == new_idx {
            // 实际清晰度未变化（例如自动与最高档之间切换），无需重新加载媒体。
            return;
        }
        let pos = self
            .player_session
            .as_ref()
            .map(|s| s.status().position)
            .unwrap_or(self.player_pending_start);
        self.ensure_media(ui, pos, true);
    }

    pub fn retry_player(&mut self, ui: &AppWindow) {
        self.player_touch(ui);
        let Some(ctx) = self.player.as_ref() else { return };
        let series_id = ctx.series_id.clone();
        let ep = ctx.episode_index;
        if self.player_offline {
            let item = self
                .offline
                .items
                .iter()
                .find(|it| it.series_id == series_id && it.episode_index == ep)
                .cloned();
            match item {
                Some(item) => self.play_offline_item(ui, item),
                None => self.player_error_ui(ui, "该集的离线缓存已被移除".to_string()),
            }
            return;
        }
        let title = ctx.title.clone();
        let cover = ctx.cover.clone();
        let count = ctx.episode_count;
        let ep_title = ctx.episode_title.clone();
        let vid = ctx.video_id.clone();
        if vid.is_empty() {
            self.request_play_series(ui, &series_id, &title, count, ep.max(1));
        } else {
            self.start_video_model(ui, series_id, title, cover, count, ep, ep_title, vid);
        }
    }

    pub fn leave_player(&mut self, ui: &AppWindow) {
        self.stop_player(ui);
        let series_id = self.player.as_ref().map(|p| p.series_id.clone());
        let ret = self.player_return_page;
        let to_detail = match (self.detail.as_ref(), series_id.as_deref()) {
            (Some(d), Some(sid)) => d.meta.series_id == sid,
            _ => false,
        };
        self.player_offline = false;
        if ret == 3 {
            ui.set_page(3);
            self.render_profile(ui);
        } else if ret == 6 && to_detail {
            ui.set_page(6);
        } else {
            ui.set_page(0);
        }
    }

    pub fn detail_back(&self, ui: &AppWindow) {
        let page = if matches!(self.detail_return_page, 0 | 1 | 2 | 3 | 8) {
            self.detail_return_page
        } else {
            0
        };
        ui.set_page(page);
    }

    // ------------------------------ 剧场 ------------------------------

    fn enter_theatre(&mut self, ui: &AppWindow) {
        let tab = self.theatre_tab.min(THEATRE_TABS - 1);
        self.ensure_theatre_tab(ui, tab);
    }

    fn ensure_theatre_tab(&mut self, ui: &AppWindow, tab: usize) {
        if tab >= THEATRE_TABS {
            return;
        }
        let (loaded, loading, need_filters) = {
            let t = &self.theatre_tabs[tab];
            (
                t.loaded,
                t.loading,
                tab < THEATRE_GENRES.len() && !t.filter_loaded && !t.filter_loading,
            )
        };
        if need_filters {
            self.request_theatre_filters(tab);
        }
        if !loaded && !loading {
            if tab == 3 {
                self.request_theatre_rank();
            } else {
                self.request_theatre_page(tab);
            }
        }
        self.render_theatre(ui);
    }

    fn request_theatre_filters(&mut self, tab: usize) {
        if tab >= THEATRE_GENRES.len() {
            return;
        }
        self.theatre_seq += 1;
        let seq = self.theatre_seq;
        {
            let t = &mut self.theatre_tabs[tab];
            t.filter_loading = true;
            t.filter_pending = seq;
        }
        let _ = self.tx.send(Cmd::TheatreFilters { seq, tab });
        println!("[m1] theatre filters request: tab={tab}");
    }

    fn request_theatre_page(&mut self, tab: usize) {
        if tab >= THEATRE_GENRES.len() || self.theatre_tabs[tab].loading {
            return;
        }
        self.theatre_seq += 1;
        let seq = self.theatre_seq;
        let (offset, seen, filters, session) = {
            let t = &self.theatre_tabs[tab];
            if t.loaded {
                let seen = t.items.iter().map(|i| i.series_id.clone()).collect::<Vec<_>>();
                (t.next_offset, seen, t.selections.clone(), t.feed_session.clone())
            } else {
                (0u32, Vec::new(), t.selections.clone(), String::new())
            }
        };
        let filter_count = filters.len();
        {
            let t = &mut self.theatre_tabs[tab];
            t.loading = true;
            t.pending_seq = seq;
            t.error = None;
        }
        let _ = self.tx.send(Cmd::TheatreLatest { seq, tab, offset, seen, filters, session });
        println!(
            "[m1] theatre request: tab={tab} ({}) offset={offset} filters={filter_count}",
            THEATRE_TAB_NAMES[tab]
        );
    }

    fn request_theatre_rank(&mut self) {
        if self.theatre_tabs[3].loading {
            return;
        }
        self.theatre_seq += 1;
        let seq = self.theatre_seq;
        let (offset, session, base) = {
            let t = &self.theatre_tabs[3];
            if t.loaded {
                (t.next_offset, t.rank_session.clone(), t.items.len() as u32)
            } else {
                (0u32, None, 0u32)
            }
        };
        {
            let t = &mut self.theatre_tabs[3];
            t.loading = true;
            t.pending_seq = seq;
            t.error = None;
        }
        let _ = self.tx.send(Cmd::TheatreRank { seq, offset, session, base });
        println!("[m1] theatre rank request: offset={offset}");
    }

    pub fn theatre_tab(&mut self, ui: &AppWindow, tab: i32) {
        let tab = tab.clamp(0, THEATRE_TABS as i32 - 1) as usize;
        if self.theatre_tab == tab {
            return;
        }
        self.theatre_tab = tab;
        self.theatre_filter_open = None;
        println!("[m1] theatre tab -> {tab} ({})", THEATRE_TAB_NAMES[tab]);
        self.ensure_theatre_tab(ui, tab);
    }

    /// 无限 feed：滚动接近底部时自动请求下一页（最近更新/漫剧/AI 剧按 offset + filter_ids，热播榜按 offset + session）。
    pub fn theatre_load_more(&mut self, ui: &AppWindow) {
        let tab = self.theatre_tab.min(THEATRE_TABS - 1);
        if self.theatre_tabs[tab].loading {
            return;
        }
        if !self.theatre_tabs[tab].has_more {
            return;
        }
        println!(
            "[m1] theatre load more: tab={tab} pool={}",
            self.theatre_tabs[tab].items.len()
        );
        if tab == 3 {
            self.request_theatre_rank();
        } else {
            self.request_theatre_page(tab);
        }
        self.render_theatre(ui);
    }

    pub fn theatre_refresh(&mut self, ui: &AppWindow) {
        let tab = self.theatre_tab.min(THEATRE_TABS - 1);
        {
            let t = &mut self.theatre_tabs[tab];
            if t.loading {
                return;
            }
            t.reset_feed();
        }
        self.theatre_filter_open = None;
        println!("[m1] theatre refresh: tab={tab}");
        self.ensure_theatre_tab(ui, tab);
    }

    pub fn retry_theatre(&mut self, ui: &AppWindow) {
        let tab = self.theatre_tab.min(THEATRE_TABS - 1);
        if self.theatre_tabs[tab].loading {
            return;
        }
        self.theatre_tabs[tab].error = None;
        let need = {
            let t = &self.theatre_tabs[tab];
            !t.loaded || t.has_more
        };
        if need {
            if tab == 3 {
                self.request_theatre_rank();
            } else {
                self.request_theatre_page(tab);
            }
        }
        self.render_theatre(ui);
    }

    pub fn theatre_filter_open(&mut self, ui: &AppWindow, key: String) {
        let tab = self.theatre_tab.min(THEATRE_TABS - 1);
        if tab >= THEATRE_GENRES.len() || !self.theatre_tabs[tab].filter_rows.iter().any(|r| r.key == key) {
            return;
        }
        // 再点同一维度 chip：收起内联筛选栏。
        if self.theatre_filter_open.as_deref() == Some(key.as_str()) {
            self.theatre_filter_open = None;
        } else {
            self.theatre_filter_open = Some(key);
        }
        self.render_theatre(ui);
    }

    pub fn theatre_filter_close(&mut self, ui: &AppWindow) {
        if self.theatre_filter_open.take().is_some() {
            self.render_theatre(ui);
        }
    }

    /// 选择某个筛选维度的选项（`value` 为空表示「全部」）。
    pub fn theatre_filter_pick(&mut self, ui: &AppWindow, value: String) {
        let tab = self.theatre_tab.min(THEATRE_TABS - 1);
        let Some(key) = self.theatre_filter_open.take() else {
            return;
        };
        if tab >= THEATRE_GENRES.len() {
            self.render_theatre(ui);
            return;
        }
        let reload = {
            let t = &mut self.theatre_tabs[tab];
            let before = t.selections.clone();
            t.selections.retain(|(k, _)| k != &key);
            if !value.is_empty() {
                t.selections.push((key.clone(), vec![value.clone()]));
            }
            if t.selections != before {
                t.reset_feed();
                true
            } else {
                false
            }
        };
        if reload {
            println!(
                "[m1] theatre filter set: tab={tab} key={key} cleared={}",
                value.is_empty()
            );
            self.request_theatre_page(tab);
        }
        self.render_theatre(ui);
    }

    pub fn theatre_filter_reset(&mut self, ui: &AppWindow) {
        let tab = self.theatre_tab.min(THEATRE_TABS - 1);
        self.theatre_filter_open = None;
        if tab >= THEATRE_GENRES.len() {
            self.render_theatre(ui);
            return;
        }
        let changed = {
            let t = &mut self.theatre_tabs[tab];
            if t.selections.is_empty() {
                false
            } else {
                t.selections.clear();
                t.reset_feed();
                true
            }
        };
        if changed {
            println!("[m1] theatre filter reset: tab={tab}");
            self.request_theatre_page(tab);
        }
        self.render_theatre(ui);
    }

    fn apply_theatre_filters(
        &mut self,
        ui: &AppWindow,
        seq: u64,
        tab: usize,
        result: Result<hg_api::FilterPanel, String>,
    ) {
        if tab >= THEATRE_GENRES.len() || self.theatre_tabs[tab].filter_pending != seq {
            return;
        }
        match result {
            Ok(panel) => {
                let rows = panel.rows;
                let row_count = rows.len();
                let mut selections = std::mem::take(&mut self.theatre_tabs[tab].selections);
                selections.retain(|(k, vals)| {
                    rows.iter()
                        .any(|r| &r.key == k && vals.iter().all(|v| r.options.iter().any(|o| &o.value == v)))
                });
                let t = &mut self.theatre_tabs[tab];
                t.filter_rows = rows;
                t.selections = selections;
                t.filter_loaded = true;
                t.filter_loading = false;
                t.filter_pending = 0;
                println!("[m1] theatre filters ok: tab={tab} rows={row_count}");
            }
            Err(e) => {
                let t = &mut self.theatre_tabs[tab];
                t.filter_rows.clear();
                t.filter_loaded = true;
                t.filter_loading = false;
                t.filter_pending = 0;
                println!("[m1] theatre filters failed: tab={tab} err={e}");
            }
        }
        self.render_theatre(ui);
    }

    fn apply_theatre_latest(
        &mut self,
        ui: &AppWindow,
        seq: u64,
        tab: usize,
        result: Result<hg_api::LatestPage, String>,
    ) {
        if tab >= THEATRE_GENRES.len() || self.theatre_tabs[tab].pending_seq != seq {
            return;
        }
        match result {
            Ok(page) => {
                let incoming = page.items.len();
                let converted: Vec<TheatreItem> = page.items.iter().map(TheatreItem::from_series).collect();
                let (added, pool, has_more, next_offset);
                {
                    let t = &mut self.theatre_tabs[tab];
                    t.feed_session = page.session_id;
                    let (a, p) = t.merge_page(converted, page.next_offset, page.has_more);
                    added = a;
                    pool = p;
                    has_more = t.has_more;
                    next_offset = t.next_offset;
                }
                println!(
                    "[m1] theatre ok: tab={tab} ({}) incoming={incoming} added={added} pool={pool} next_offset={next_offset} upstream_more={has_more}",
                    THEATRE_TAB_NAMES[tab]
                );
            }
            Err(e) => {
                let t = &mut self.theatre_tabs[tab];
                t.loading = false;
                t.pending_seq = 0;
                t.error = Some(e.clone());
                println!("[m1] theatre failed: tab={tab} err={e}");
            }
        }
        self.render_theatre(ui);
    }

    fn apply_theatre_rank(&mut self, ui: &AppWindow, seq: u64, result: Result<hg_api::RankFeedPage, String>) {
        if self.theatre_tabs[3].pending_seq != seq {
            return;
        }
        match result {
            Ok(page) => {
                let incoming = page.items.len();
                let converted: Vec<TheatreItem> = page.items.iter().map(TheatreItem::from_rank).collect();
                let (added, pool, has_more, next_offset);
                {
                    let t = &mut self.theatre_tabs[3];
                    t.rank_session = Some(page.session);
                    let (a, p) = t.merge_page(converted, page.next_offset, page.has_more);
                    added = a;
                    pool = p;
                    has_more = t.has_more;
                    next_offset = t.next_offset;
                }
                println!(
                    "[m1] theatre rank ok: incoming={incoming} added={added} pool={pool} next_offset={next_offset} upstream_more={has_more}"
                );
            }
            Err(e) => {
                let t = &mut self.theatre_tabs[3];
                t.loading = false;
                t.pending_seq = 0;
                t.error = Some(e.clone());
                println!("[m1] theatre rank failed: err={e}");
            }
        }
        self.render_theatre(ui);
    }

    fn theatre_poster(&self, it: &TheatreItem) -> Poster {
        let (c1, c2) = palette(&it.series_id, &it.title);
        let img = self.covers.image_for(&it.cover);
        Poster {
            title: it.title.as_str().into(),
            meta: it.meta.as_str().into(),
            glyph: glyph(&it.title).to_string().into(),
            c1,
            c2,
            tag: it.tag.as_str().into(),
            eps: it.eps.as_str().into(),
            hot: it.hot,
            series_id: it.series_id.as_str().into(),
            has_cover: img.is_some(),
            cover: img.unwrap_or_default(),
            ..Poster::default()
        }
    }

    fn render_theatre(&mut self, ui: &AppWindow) {
        let tab = self.theatre_tab.min(THEATRE_TABS - 1);
        let (pool, loaded, loading, error, upstream_more) = {
            let t = &self.theatre_tabs[tab];
            (
                t.items.len(),
                t.loaded,
                t.loading,
                t.error.clone(),
                t.has_more,
            )
        };
        let urls: Vec<String> = self.theatre_tabs[tab].items.iter().map(|i| i.cover.clone()).collect();
        for u in &urls {
            self.covers.ensure(u);
        }
        let posters: Vec<Poster> = self.theatre_tabs[tab]
            .items
            .iter()
            .map(|it| self.theatre_poster(it))
            .collect();
        ui.set_theatre_items(model(posters));
        ui.set_theatre_tab(tab as i32);
        ui.set_theatre_loading(loading);

        let show_empty = pool == 0 && (loaded || error.is_some());
        ui.set_theatre_show_empty(show_empty);
        let empty_hint = if error.is_some() && !loaded {
            "加载失败，点击上方「重试」".to_string()
        } else {
            "该分类暂无内容".to_string()
        };
        ui.set_theatre_empty_hint(empty_hint.into());

        let (status, status_error) = if let Some(e) = error.as_ref() {
            (format!("加载失败：{e}"), true)
        } else if loading && !loaded {
            (format!("正在加载{}…", THEATRE_TAB_NAMES[tab]), false)
        } else {
            (String::new(), false)
        };
        ui.set_theatre_status(status.into());
        ui.set_theatre_status_error(status_error);

        let count_label = if loaded {
            if loading {
                format!("已加载 {pool} 部 · 加载中…")
            } else {
                format!("已加载 {pool} 部")
            }
        } else {
            String::new()
        };
        ui.set_theatre_count_label(count_label.into());

        let can_more = !show_empty && upstream_more && error.is_none();
        ui.set_theatre_has_more(can_more);
        let more_label = if loading {
            if loaded {
                "正在加载更多…".to_string()
            } else {
                format!("正在加载{}…", THEATRE_TAB_NAMES[tab])
            }
        } else if error.is_some() {
            if loaded {
                "加载失败，可点击上方「重试」".to_string()
            } else {
                "加载失败，点击上方「重试」".to_string()
            }
        } else if show_empty {
            String::new()
        } else if can_more {
            "继续上滑，自动加载更多".to_string()
        } else {
            format!("已全部加载 · 共 {pool} 部")
        };
        ui.set_theatre_more_label(more_label.into());
        self.render_theatre_filters(ui);
    }

    fn render_theatre_filters(&mut self, ui: &AppWindow) {
        let tab = self.theatre_tab.min(THEATRE_TABS - 1);
        let rows = if tab < THEATRE_GENRES.len() {
            self.theatre_tabs[tab].filter_rows.clone()
        } else {
            Vec::new()
        };
        let selections = self.theatre_tabs[tab].selections.clone();
        let mut dims: Vec<FilterDim> = Vec::new();
        for row in &rows {
            let sel_label = selections
                .iter()
                .find(|(k, _)| k == &row.key)
                .and_then(|(_, vals)| vals.first())
                .and_then(|v| row.options.iter().find(|o| &o.value == v))
                .map(|o| o.label.clone());
            let dim_label = filter_dim_label(&row.key, &row.label);
            let active = sel_label.is_some();
            let text = match &sel_label {
                Some(l) => format!("{dim_label}：{l}"),
                None => dim_label.clone(),
            };
            dims.push(FilterDim {
                key: row.key.clone().into(),
                label: dim_label.into(),
                text: text.into(),
                active,
            });
        }
        let active_count = dims.iter().filter(|d| d.active).count() as i32;
        ui.set_theatre_filters(model(dims));
        ui.set_theatre_filter_active(active_count);

        let mut open_valid = false;
        let mut open_selected = false;
        if let Some(key) = self.theatre_filter_open.clone() {
            if let Some(row) = rows.iter().find(|r| r.key == key) {
                let sel_val = selections
                    .iter()
                    .find(|(k, _)| k == &key)
                    .and_then(|(_, vals)| vals.first())
                    .cloned();
                open_selected = sel_val.is_some();
                let opts: Vec<FilterOpt> = row
                    .options
                    .iter()
                    .map(|o| FilterOpt {
                        value: o.value.clone().into(),
                        label: o.label.clone().into(),
                        selected: sel_val.as_deref() == Some(o.value.as_str()),
                    })
                    .collect();
                let dim_label = filter_dim_label(&row.key, &row.label);
                ui.set_theatre_filter_options(model(opts));
                ui.set_theatre_filter_title(format!("筛选 · {dim_label}").into());
                open_valid = true;
            }
        }
        if !open_valid {
            self.theatre_filter_open = None;
            ui.set_theatre_filter_options(model(Vec::<FilterOpt>::new()));
            ui.set_theatre_filter_title("".into());
        }
        ui.set_theatre_filter_selected(open_selected);
        ui.set_theatre_filter_open(open_valid);
        let open_key = if open_valid {
            self.theatre_filter_open.clone().unwrap_or_default()
        } else {
            String::new()
        };
        ui.set_theatre_filter_open_key(open_key.into());
    }

    // ------------------------------ 离线缓存 ------------------------------

    fn offline_item(&self, series_id: &str, episode_index: u32) -> Option<&OfflineItem> {
        self.offline
            .items
            .iter()
            .find(|it| it.series_id == series_id && it.episode_index == episode_index)
    }

    fn apply_offline(&mut self, ui: &AppWindow, snap: OfflineSnapshot) {
        if snap.rev < self.offline_rev {
            return;
        }
        let count_changed = snap.items.len() != self.offline.items.len()
            || snap.tasks.len() != self.offline.tasks.len();
        let old = std::mem::replace(&mut self.offline, snap);
        self.offline_rev = self.offline.rev;
        if count_changed {
            println!(
                "[m3] offline state: items={} tasks={}",
                self.offline.items.len(),
                self.offline.tasks.len()
            );
        }
        let page = ui.get_page();
        if page == 6 {
            if let Some(sid) = self.detail.as_ref().map(|d| d.meta.series_id.clone()) {
                // 详情页只显示缓存/排队标记，进度刷新不必重建选集行（避免频繁替换模型吞掉点击）
                if offline_detail_sig(&old, &sid) != offline_detail_sig(&self.offline, &sid) {
                    self.render_detail(ui);
                }
            }
        }
        if page == 3 {
            self.render_profile(ui);
        }
    }

    /// 详情页「缓存」按钮：切换普通播放选择与离线缓存选择模式。
    pub fn toggle_cache_mode(&mut self, ui: &AppWindow) {
        if self.detail.is_none() {
            return;
        }
        self.cache_mode = !self.cache_mode;
        println!("[m3] cache mode -> {}", self.cache_mode);
        self.render_detail(ui);
    }

    /// 缓存模式下点击集数：已缓存/进行中则移除（取消），否则加入下载队列。
    pub fn toggle_offline_episode(&mut self, _ui: &AppWindow, episode_index: u32) {
        let Some(detail) = self.detail.as_ref() else { return };
        let Some(ep) = detail
            .episodes
            .iter()
            .find(|e| e.index == episode_index)
            .cloned()
        else {
            return;
        };
        let series_id = detail.meta.series_id.clone();
        let series_title = detail.meta.title.clone();
        let cover = detail.meta.cover.clone();
        let episode_count = if detail.meta.episode_count > 0 {
            detail.meta.episode_count
        } else {
            detail.episodes.len() as u32
        };
        let Some(tx) = self.dl_tx.as_ref() else {
            eprintln!("[m3] offline command failed: 下载线程不可用");
            return;
        };
        let cached = self.offline_item(&series_id, episode_index).is_some();
        let active = self.offline.tasks.iter().any(|t| {
            t.series_id == series_id
                && t.episode_index == episode_index
                && matches!(t.state, DlState::Queued | DlState::Running)
        });
        if cached || active {
            println!(
                "[m3] offline remove request: series={series_id} ep={episode_index} cached={cached} active={active}"
            );
            let _ = tx.send(DlCmd::RemoveEpisode { series_id, episode_index });
        } else {
            println!(
                "[m3] offline enqueue request: series={series_id} ep={episode_index} title={:?}",
                ep.title
            );
            let _ = tx.send(DlCmd::Enqueue {
                series_id,
                series_title,
                cover,
                episode_count,
                episodes: vec![OfflineEpisode {
                    index: ep.index,
                    title: ep.title.clone(),
                    vid: ep.vid.clone(),
                }],
            });
        }
    }

    /// 详情页缓存模式「缓存全部」：把当前剧集全部未缓存/非进行中的分集加入下载队列。
    pub fn cache_all_episodes(&mut self, _ui: &AppWindow) {
        let Some(detail) = self.detail.as_ref() else { return };
        if detail.episodes.is_empty() {
            return;
        }
        let series_id = detail.meta.series_id.clone();
        let series_title = detail.meta.title.clone();
        let cover = detail.meta.cover.clone();
        let episode_count = if detail.meta.episode_count > 0 {
            detail.meta.episode_count
        } else {
            detail.episodes.len() as u32
        };
        let episodes: Vec<OfflineEpisode> = detail
            .episodes
            .iter()
            .filter(|ep| ep.index > 0 && !ep.vid.trim().is_empty())
            .map(|ep| OfflineEpisode {
                index: ep.index,
                title: ep.title.clone(),
                vid: ep.vid.clone(),
            })
            .collect();
        let total = episodes.len();
        let Some(tx) = self.dl_tx.as_ref() else {
            eprintln!("[m3] offline command failed: 下载线程不可用");
            return;
        };
        println!(
            "[m3] offline enqueue-all request: series={series_id} episodes={total}"
        );
        let _ = tx.send(DlCmd::Enqueue {
            series_id,
            series_title,
            cover,
            episode_count,
            episodes,
        });
    }

    /// 重试某剧集所有失败任务（保留已有进度临时文件，最高清晰度路径按当前模型选择）。
    pub fn retry_offline_series(&mut self, _ui: &AppWindow, series_id: &str) {
        let sid = series_id.trim();
        if sid.is_empty() {
            return;
        }
        let Some(tx) = self.dl_tx.as_ref() else { return };
        let _ = tx.send(DlCmd::RetryFailed { series_id: sid.to_string() });
        println!("[m3] offline retry request: series={sid}");
    }

    pub fn remove_offline_series(&mut self, _ui: &AppWindow, series_id: &str) {
        let sid = series_id.trim();
        if sid.is_empty() {
            return;
        }
        let Some(tx) = self.dl_tx.as_ref() else { return };
        let _ = tx.send(DlCmd::RemoveSeries { series_id: sid.to_string() });
        println!("[m3] offline remove series request: {sid}");
    }

    pub fn clear_offline(&mut self, _ui: &AppWindow) {
        let Some(tx) = self.dl_tx.as_ref() else { return };
        let _ = tx.send(DlCmd::ClearAll);
        println!("[m3] offline clear request");
    }

    pub fn play_offline_series(&mut self, ui: &AppWindow, series_id: &str, episode_index: u32) {
        let sid = series_id.trim();
        if sid.is_empty() {
            return;
        }
        let item = self
            .offline
            .items
            .iter()
            .find(|it| it.series_id == sid && it.episode_index == episode_index)
            .or_else(|| {
                self.offline
                    .items
                    .iter()
                    .filter(|it| it.series_id == sid)
                    .min_by_key(|it| it.episode_index)
            })
            .cloned();
        match item {
            Some(item) => self.play_offline_item(ui, item),
            None => eprintln!(
                "[m3] offline play skipped: no cached item for series={sid} ep={episode_index}"
            ),
        }
    }

    /// 直接打开本地明文缓存文件播放（不访问网络）。
    fn play_offline_item(&mut self, ui: &AppWindow, item: OfflineItem) {
        let Some(store) = self.store.as_ref() else { return };
        let path = store.root().join(MEDIA_SUBDIR).join(&item.file);
        let exists = std::fs::metadata(&path).map(|m| m.len() > 1024).unwrap_or(false);
        if !exists {
            eprintln!("[m3] offline play failed: missing file {}", item.file);
            self.stop_player(ui);
            self.player_error_ui(ui, "离线缓存文件不存在或已损坏".into());
            return;
        }
        let ret = if ui.get_page() == 4 { self.player_return_page } else { 3 };
        self.stop_player(ui);
        self.player_seq += 1;
        self.player_offline = true;
        self.player_return_page = ret;
        let total = item.episode_count.max(item.episode_index);
        let label = if item.quality.trim().is_empty() {
            format!("{}P", item.height)
        } else {
            item.quality.trim().to_string()
        };
        let track = VideoTrack {
            main_url: String::new(),
            backup_url: String::new(),
            definition: label.clone(),
            quality: label,
            vtype: String::new(),
            width: 0,
            height: item.height,
            size: item.size_bytes,
            bitrate: 0,
            codec_type: String::new(),
            file_hash: String::new(),
            encrypt: false,
            kid: String::new(),
            spade_a: String::new(),
        };
        self.player = Some(PlayerCtx {
            series_id: item.series_id.clone(),
            title: item.series_title.clone(),
            cover: item.cover.clone(),
            episode_count: total,
            episode_index: item.episode_index,
            episode_title: item.episode_title.clone(),
            video_id: item.video_id.clone(),
            tracks: vec![track],
            track_idx: 0,
            duration: item.duration_secs,
        });
        ui.set_page(4);
        self.render_player(ui);
        self.start_player_session(ui, path, 0.0, item.duration_secs);
        let stamp = now_ms();
        if let Some(rec) = self.player.as_ref().map(|ctx| PlayRecord {
            series_id: ctx.series_id.clone(),
            title: ctx.title.clone(),
            cover: ctx.cover.clone(),
            episode_index: ctx.episode_index,
            episode_count: ctx.episode_count,
            episode_title: ctx.episode_title.clone(),
            video_id: ctx.video_id.clone(),
            position_ms: 0,
            watched_at_ms: stamp,
            updated_at_ms: stamp,
        }) {
            self.record_play(ui, rec);
        }
        println!(
            "[m3] offline play: series={} ep={} file={} dur={:.2}s",
            item.series_id, item.episode_index, item.file, item.duration_secs
        );
    }

    /// 按剧集聚合离线条目与下载任务，生成「我的」页离线面板行（最近活动优先，展示全部剧集）。
    fn offline_rows(&self) -> Vec<OfflineRow> {
        struct Group {
            series_id: String,
            series_title: String,
            cover: String,
            episodes: Vec<u32>,
            total_bytes: u64,
            latest_ms: u64,
            order: u64,
            live: bool,
            queued: usize,
            running: Option<(u32, f32)>,
            running_count: usize,
            failed: Option<String>,
            failed_count: usize,
        }
        let new_group = |series_id: &str, series_title: &str, cover: &str| Group {
            series_id: series_id.to_string(),
            series_title: series_title.to_string(),
            cover: cover.to_string(),
            episodes: Vec::new(),
            total_bytes: 0,
            latest_ms: 0,
            order: 0,
            live: false,
            queued: 0,
            running: None,
            running_count: 0,
            failed: None,
            failed_count: 0,
        };
        let mut groups: Vec<Group> = Vec::new();
        let mut order = 0u64;
        for it in &self.offline.items {
            order += 1;
            if !groups.iter().any(|g| g.series_id == it.series_id) {
                groups.push(new_group(&it.series_id, &it.series_title, &it.cover));
            }
            let g = groups.iter_mut().find(|g| g.series_id == it.series_id).unwrap();
            g.episodes.push(it.episode_index);
            g.total_bytes += it.size_bytes;
            g.latest_ms = g.latest_ms.max(it.created_at_ms);
            g.order = g.order.max(order);
            if g.series_title.trim().is_empty() {
                g.series_title = it.series_title.clone();
            }
            if g.cover.trim().is_empty() {
                g.cover = it.cover.clone();
            }
        }
        for t in &self.offline.tasks {
            order += 1;
            if !groups.iter().any(|g| g.series_id == t.series_id) {
                groups.push(new_group(&t.series_id, &t.series_title, &t.cover));
            }
            let g = groups.iter_mut().find(|g| g.series_id == t.series_id).unwrap();
            g.order = g.order.max(order);
            if g.series_title.trim().is_empty() {
                g.series_title = t.series_title.clone();
            }
            if g.cover.trim().is_empty() {
                g.cover = t.cover.clone();
            }
            match &t.state {
                DlState::Queued => {
                    g.queued += 1;
                    g.live = true;
                }
                DlState::Running => {
                    g.running_count += 1;
                    g.live = true;
                    if g.running.is_none() {
                        g.running = Some((t.episode_index, t.percent()));
                    }
                }
                DlState::Failed(msg) => {
                    g.failed_count += 1;
                    g.live = true;
                    if g.failed.is_none() {
                        g.failed = Some(msg.clone());
                    }
                }
            }
        }
        groups.sort_by(|a, b| {
            (b.live, b.latest_ms, b.order).cmp(&(a.live, a.latest_ms, a.order))
        });
        groups
            .into_iter()
            .map(|g| {
                let title_base = if g.series_title.trim().is_empty() {
                    "离线剧集".to_string()
                } else {
                    g.series_title.trim().to_string()
                };
                let mut episodes = g.episodes.clone();
                episodes.sort_unstable();
                episodes.dedup();
                let cached = episodes.len();
                let active_count = g.queued + g.running_count;
                let expected = cached + active_count + g.failed_count;
                let done = cached as f32 + g.running.map(|(_, p)| p).unwrap_or(0.0);
                let percent = if expected > 0 {
                    (done / expected as f32).clamp(0.0, 1.0)
                } else {
                    1.0
                };
                let title = if cached > 0 {
                    format!("{title_base} · {}", offline::episode_summary(&episodes))
                } else {
                    format!("{title_base} · 等待缓存")
                };
                let subtitle = if let Some((ep, p)) = g.running {
                    if g.running_count > 1 {
                        format!(
                            "正在缓存第 {ep} 集 {:.0}%（另 {} 集等待）",
                            p * 100.0,
                            g.running_count - 1
                        )
                    } else {
                        format!("正在缓存第 {ep} 集 {:.0}%", p * 100.0)
                    }
                } else if g.queued > 0 {
                    format!("排队中 {} 集", g.queued)
                } else if let Some(msg) = g.failed.as_ref() {
                    format!("{} 集失败：{}", g.failed_count, truncate_chars(msg, 16))
                } else {
                    format!(
                        "{} 集 · {} · 点击离线播放",
                        cached,
                        offline::format_bytes(g.total_bytes)
                    )
                };
                let playable = cached > 0;
                let (c1, c2) = palette(&g.series_id, &title_base);
                let img = self.covers.image_for(&g.cover);
                let episode = episodes.first().copied().unwrap_or(1);
                OfflineRow {
                    series_id: g.series_id.as_str().into(),
                    episode: episode as i32,
                    title: title.into(),
                    subtitle: subtitle.into(),
                    percent,
                    glyph: glyph(&title_base).to_string().into(),
                    c1,
                    c2,
                    active: g.live,
                    playable,
                    has_cover: img.is_some(),
                    cover: img.unwrap_or_default(),
                    failed: g.failed_count > 0,
                }
            })
            .collect()
    }

    // ------------------------------ 我的 ------------------------------

    fn continue_card(&self, r: &PlayRecord) -> RecordCard {
        let (c1, c2) = palette(&r.series_id, &r.title);
        let img = self.covers.image_for(&r.cover);
        let count = r.episode_count.max(r.episode_index).max(1);
        let percent = if r.episode_count > 0 {
            (r.episode_index as f32 / count as f32).clamp(0.04, 1.0)
        } else {
            0.04
        };
        let sub = if r.episode_count == 0 {
            if r.episode_title.trim().is_empty() {
                format!("第 {} 集", r.episode_index)
            } else {
                format!("第 {} 集 · {}", r.episode_index, truncate_chars(&r.episode_title, 14))
            }
        } else if r.episode_title.trim().is_empty() {
            format!("看到第 {} 集 / 共 {} 集", r.episode_index, r.episode_count)
        } else {
            format!(
                "第 {} 集 · {} · 共 {} 集",
                r.episode_index,
                truncate_chars(&r.episode_title, 12),
                r.episode_count
            )
        };
        RecordCard {
            series_id: r.series_id.as_str().into(),
            episode: r.episode_index as i32,
            title: r.title.as_str().into(),
            subtitle: sub.into(),
            badge: format!("第 {} 集", r.episode_index).into(),
            glyph: glyph(&r.title).to_string().into(),
            c1,
            c2,
            percent,
            has_cover: img.is_some(),
            cover: img.unwrap_or_default(),
        }
    }

    // ------------------------------ 云片单（M6） ------------------------------

    fn reset_cloud_state(&mut self) {
        self.cloud_list_seq = self.cloud_list_seq.wrapping_add(1);
        self.cloud_meta_seq = self.cloud_meta_seq.wrapping_add(1);
        self.cloud_action_seq = self.cloud_action_seq.wrapping_add(1);
        self.cloud_page = 0;
        self.cloud_status.clear();
        self.cloud_status_error = false;
        self.cloud_loading = false;
        self.cloud_busy = false;
        self.cloud_receipt_note = None;
        self.cloud_favorites.clear();
        self.cloud_favorites_loaded = false;
        self.cloud_favorites_complete = false;
        self.cloud_favorites_more = false;
        self.cloud_history.clear();
        self.cloud_history_offset = 0;
        self.cloud_history_more = false;
        self.cloud_history_loaded = false;
        self.cloud_following.clear();
        self.cloud_following_cursor.clear();
        self.cloud_following_more = false;
        self.cloud_following_loaded = false;
        self.cloud_following_full = false;
        self.cloud_following_albums = 0;
        self.cloud_reservations.clear();
        self.cloud_reservations_loaded = false;
        self.cloud_reservations_more = false;
        self.cloud_reservations_unsupported = 0;
        self.cloud_sync_local = None;
        self.cloud_sync_baseline = None;
        self.cloud_sync_ready = false;
        self.cloud_sync_message.clear();
        self.known_favorites.clear();
        self.known_following.clear();
        self.known_reservations.clear();
        self.reservation_ids.clear();
    }

    fn current_detail_sid(&self) -> Option<String> {
        if let Some(d) = self.detail.as_ref() {
            return Some(d.meta.series_id.clone());
        }
        if !self.detail_series_id.is_empty() {
            return Some(self.detail_series_id.clone());
        }
        None
    }

    fn sync_detail_cloud_buttons(&mut self, ui: &AppWindow) {
        let sid = self.current_detail_sid().unwrap_or_default();
        let fav = !sid.is_empty() && self.known_favorites.contains(&sid);
        let fol = !sid.is_empty() && self.known_following.contains(&sid);
        let res = !sid.is_empty() && self.known_reservations.contains(&sid);
        self.detail_fav_on = fav;
        self.detail_follow_on = fol;
        self.detail_reserve_on = res;
        ui.set_detail_fav_on(fav);
        ui.set_detail_follow_on(fol);
        ui.set_detail_reserve_on(res);
    }

    fn cloud_login_required(&mut self, ui: &AppWindow, msg: &str) {
        self.cloud_status = msg.to_string();
        self.cloud_status_error = true;
        if ui.get_page() == 6 {
            self.detail_notice = Some((msg.to_string(), true));
            self.render_detail(ui);
        }
        if ui.get_page() == 8 {
            self.render_cloud(ui);
        }
    }

    fn cloud_action_begin(&mut self) -> Option<(Sender<AcctCmd>, u64)> {
        if self.cloud_busy {
            return None;
        }
        let tx = self.acct_tx.clone()?;
        self.cloud_action_seq = self.cloud_action_seq.wrapping_add(1);
        let seq = self.cloud_action_seq;
        self.cloud_busy = true;
        Some((tx, seq))
    }

    fn cloud_after_busy_ui(&mut self, ui: &AppWindow) {
        self.sync_detail_cloud_buttons(ui);
        if ui.get_page() == 6 {
            self.render_detail(ui);
        }
        if ui.get_page() == 8 {
            self.render_cloud(ui);
        }
    }

    fn enter_cloud(&mut self, ui: &AppWindow, _prev: i32) {
        if self.account.is_none() {
            self.cloud_status = "请先登录红果账号后查看云片单".to_string();
            self.cloud_status_error = false;
            self.render_cloud(ui);
            return;
        }
        let loaded = match self.cloud_tab {
            0 => self.cloud_favorites_loaded,
            1 => self.cloud_history_loaded,
            2 => self.cloud_following_loaded,
            3 => self.cloud_reservations_loaded,
            _ => false,
        };
        if loaded {
            self.render_cloud(ui);
        } else {
            self.cloud_request_tab(ui);
        }
    }

    pub fn cloud_tab_clicked(&mut self, ui: &AppWindow, tab: i32) {
        let tab = tab.clamp(0, 3);
        self.cloud_sync_ready = false;
        self.cloud_receipt_note = None;
        if self.cloud_tab != tab {
            self.cloud_tab = tab;
            self.cloud_page = 0;
            self.cloud_status.clear();
            self.cloud_status_error = false;
        }
        ui.set_cloud_tab(tab);
        if self.account.is_none() {
            self.cloud_status = "请先登录红果账号后查看云片单".to_string();
            self.cloud_status_error = false;
            self.render_cloud(ui);
            return;
        }
        let loaded = match tab {
            0 => self.cloud_favorites_loaded,
            1 => self.cloud_history_loaded,
            2 => self.cloud_following_loaded,
            3 => self.cloud_reservations_loaded,
            _ => false,
        };
        if loaded && !self.cloud_loading {
            self.render_cloud(ui);
        } else {
            self.cloud_request_tab(ui);
        }
        println!("[m6] cloud tab: {tab}");
    }

    pub fn cloud_refresh(&mut self, ui: &AppWindow) {
        self.cloud_receipt_note = None;
        if self.account.is_none() {
            self.cloud_status = "请先登录红果账号后查看云片单".to_string();
            self.cloud_status_error = false;
            self.render_cloud(ui);
            return;
        }
        self.cloud_request_tab(ui);
    }

    fn cloud_request_tab(&mut self, ui: &AppWindow) {
        if self.account.is_none() {
            self.cloud_status = "请先登录红果账号后查看云片单".to_string();
            self.cloud_status_error = false;
            if ui.get_page() == 8 {
                self.render_cloud(ui);
            }
            return;
        }
        let Some(tx) = self.acct_tx.clone() else {
            self.cloud_status = "账号后台不可用，请稍后重试".to_string();
            self.cloud_status_error = true;
            if ui.get_page() == 8 {
                self.render_cloud(ui);
            }
            return;
        };
        self.cloud_list_seq = self.cloud_list_seq.wrapping_add(1);
        let seq = self.cloud_list_seq;
        self.cloud_page = 0;
        self.cloud_loading = true;
        self.cloud_status = "正在读取手机数据…".to_string();
        self.cloud_status_error = false;
        match self.cloud_tab {
            0 => {
                let _ = tx.send(AcctCmd::CloudFavoritesList { seq });
            }
            1 => {
                let _ = tx.send(AcctCmd::CloudHistoryList { seq, offset: 0 });
            }
            2 => {
                self.cloud_following_cursor.clear();
                self.cloud_following_more = false;
                self.cloud_following_full = false;
                let _ = tx.send(AcctCmd::CloudFollowingList { seq, cursor: String::new() });
            }
            3 => {
                let _ = tx.send(AcctCmd::CloudReservationsList { seq });
            }
            _ => {}
        }
        if ui.get_page() == 8 {
            self.render_cloud(ui);
        }
    }

    pub fn cloud_load_more(&mut self, ui: &AppWindow) {
        if self.account.is_none() || self.cloud_busy || self.cloud_loading {
            return;
        }
        let Some(tx) = self.acct_tx.clone() else { return };
        self.cloud_receipt_note = None;
        match self.cloud_tab {
            1 if self.cloud_history_more => {
                self.cloud_list_seq = self.cloud_list_seq.wrapping_add(1);
                let seq = self.cloud_list_seq;
                let offset = self.cloud_history_offset;
                self.cloud_loading = true;
                self.cloud_status = "正在加载更多云历史…".to_string();
                self.cloud_status_error = false;
                let _ = tx.send(AcctCmd::CloudHistoryList { seq, offset });
                self.render_cloud(ui);
            }
            2 if self.cloud_following_more => {
                self.cloud_list_seq = self.cloud_list_seq.wrapping_add(1);
                let seq = self.cloud_list_seq;
                let cursor = self.cloud_following_cursor.clone();
                self.cloud_loading = true;
                self.cloud_status = "正在加载更多追更…".to_string();
                self.cloud_status_error = false;
                let _ = tx.send(AcctCmd::CloudFollowingList { seq, cursor });
                self.render_cloud(ui);
            }
            _ => {}
        }
    }

    pub fn cloud_page_prev(&mut self, ui: &AppWindow) {
        if self.cloud_page > 0 {
            self.cloud_page -= 1;
            self.render_cloud(ui);
        }
    }

    pub fn cloud_page_next(&mut self, ui: &AppWindow) {
        let total = match self.cloud_tab {
            0 => self.cloud_favorites.len(),
            1 => self.cloud_history.len(),
            2 => self.cloud_following.len(),
            3 => self.cloud_reservations.len(),
            _ => 0,
        };
        let pages = (total + CLOUD_PAGE_SIZE - 1) / CLOUD_PAGE_SIZE;
        if pages > 0 && self.cloud_page + 1 < pages {
            self.cloud_page += 1;
            self.render_cloud(ui);
        }
    }

    pub fn cloud_pending(&mut self, ui: &AppWindow) {
        if self.account.is_none() {
            self.cloud_login_required(ui, "请先登录红果账号后核对未决操作");
            return;
        }
        let Some((tx, seq)) = self.cloud_action_begin() else { return };
        let _ = tx.send(AcctCmd::CloudPending { seq });
        self.cloud_status = "正在核对未决操作…".to_string();
        self.cloud_status_error = false;
        println!("[m6] cloud pending requested");
        self.render_cloud(ui);
    }

    pub fn cloud_open_login(&mut self, ui: &AppWindow) {
        if self.account.is_some() {
            return;
        }
        ui.set_page(7);
    }

    fn start_favorite_toggle(&mut self, ui: &AppWindow, series_id: &str, wanted: bool) -> bool {
        if self.account.is_none() {
            self.cloud_login_required(ui, "请先登录红果账号后收藏");
            return false;
        }
        let Some((tx, seq)) = self.cloud_action_begin() else { return false };
        let _ = tx.send(AcctCmd::CloudFavoriteToggle {
            seq,
            series_id: series_id.to_string(),
            wanted,
        });
        self.cloud_status = "正在提交收藏操作…".to_string();
        self.cloud_status_error = false;
        self.detail_notice = Some(("正在提交收藏操作…".to_string(), false));
        println!("[m6] cloud favorite requested: wanted={wanted}");
        self.cloud_after_busy_ui(ui);
        true
    }

    fn start_following_toggle(&mut self, ui: &AppWindow, series_id: &str, following: bool) -> bool {
        if self.account.is_none() {
            self.cloud_login_required(ui, "请先登录红果账号后追更");
            return false;
        }
        let Some((tx, seq)) = self.cloud_action_begin() else { return false };
        let _ = tx.send(AcctCmd::CloudFollowingToggle {
            seq,
            series_id: series_id.to_string(),
            following,
        });
        self.cloud_status = "正在提交追更操作…".to_string();
        self.cloud_status_error = false;
        self.detail_notice = Some(("正在提交追更操作…".to_string(), false));
        println!("[m6] cloud following requested: following={following}");
        self.cloud_after_busy_ui(ui);
        true
    }

    fn start_reservation_toggle(
        &mut self,
        ui: &AppWindow,
        series_id: &str,
        item_id: &str,
        reserved: bool,
    ) -> bool {
        if self.account.is_none() {
            self.cloud_login_required(ui, "请先登录红果账号后预约");
            return false;
        }
        let target = item_id.trim();
        if !valid_sync_id(target) {
            self.cloud_status = "该剧未提供预约对象，无法提交预约；可在预约列表取消已有预约。".to_string();
            self.cloud_status_error = true;
            self.detail_notice = Some((self.cloud_status.clone(), true));
            println!("[m6] cloud reservation skipped: reason=no_item_id");
            if ui.get_page() == 6 {
                self.render_detail(ui);
            }
            if ui.get_page() == 8 {
                self.render_cloud(ui);
            }
            return false;
        }
        let Some((tx, seq)) = self.cloud_action_begin() else { return false };
        let _ = tx.send(AcctCmd::CloudReservationToggle {
            seq,
            series_id: series_id.to_string(),
            item_id: target.to_string(),
            reserved,
        });
        self.cloud_status = "正在提交预约操作…".to_string();
        self.cloud_status_error = false;
        self.detail_notice = Some(("正在提交预约操作…".to_string(), false));
        println!("[m6] cloud reservation requested: reserved={reserved}");
        self.cloud_after_busy_ui(ui);
        true
    }

    pub fn detail_cloud_favorite(&mut self, ui: &AppWindow) {
        let Some(sid) = self.current_detail_sid() else { return };
        let wanted = !self.known_favorites.contains(&sid);
        let _ = self.start_favorite_toggle(ui, &sid, wanted);
    }

    pub fn detail_cloud_follow(&mut self, ui: &AppWindow) {
        let Some(sid) = self.current_detail_sid() else { return };
        let wanted = !self.known_following.contains(&sid);
        let _ = self.start_following_toggle(ui, &sid, wanted);
    }

    pub fn detail_cloud_reserve(&mut self, ui: &AppWindow) {
        let Some(sid) = self.current_detail_sid() else { return };
        let wanted = !self.known_reservations.contains(&sid);
        let item_id = self.reservation_ids.get(&sid).cloned().unwrap_or_default();
        let _ = self.start_reservation_toggle(ui, &sid, &item_id, wanted);
    }

    pub fn cloud_row_action(&mut self, ui: &AppWindow, raw_sid: &str) {
        let sid = raw_sid.trim();
        if sid.is_empty() {
            return;
        }
        if self.account.is_none() {
            self.cloud_login_required(ui, "请先登录红果账号后操作云片单");
            return;
        }
        match self.cloud_tab {
            0 => {
                self.start_favorite_toggle(ui, sid, false);
            }
            2 => {
                self.start_following_toggle(ui, sid, false);
            }
            3 => {
                let item_id = self
                    .reservation_ids
                    .get(sid)
                    .cloned()
                    .or_else(|| {
                        self.cloud_reservations
                            .iter()
                            .find(|it| it.series_id == sid && !it.reservation_id.is_empty())
                            .map(|it| it.reservation_id.clone())
                    })
                    .unwrap_or_default();
                self.start_reservation_toggle(ui, sid, &item_id, false);
            }
            _ => {}
        }
    }

    fn invalidate_cloud_list(&mut self, kind: &str) {
        match kind {
            "favorite" => self.cloud_favorites_loaded = false,
            "following" => {
                self.cloud_following_loaded = false;
                self.cloud_following_full = false;
            }
            "reservation" => self.cloud_reservations_loaded = false,
            _ => {}
        }
    }

    fn apply_verified_known(&mut self, kind: &str, series_id: &str, wanted: bool, target_id: &str) {
        match kind {
            "favorite" => {
                if wanted {
                    self.known_favorites.insert(series_id.to_string());
                } else {
                    self.known_favorites.remove(series_id);
                }
            }
            "following" => {
                if wanted {
                    self.known_following.insert(series_id.to_string());
                } else {
                    self.known_following.remove(series_id);
                }
            }
            "reservation" => {
                if wanted {
                    self.known_reservations.insert(series_id.to_string());
                    let item_id = target_id.trim();
                    if valid_sync_id(item_id) {
                        self.reservation_ids.insert(series_id.to_string(), item_id.to_string());
                    }
                } else {
                    // 取消后保留本次会话已知的预约对象，便于在详情页用同一对象恢复预约。
                    self.known_reservations.remove(series_id);
                }
            }
            _ => {}
        }
    }

    fn finish_cloud_list_status(&mut self, base: String, error: bool) {
        if let Some((note, note_error)) = self.cloud_receipt_note.take() {
            self.cloud_status = format!("{note} · {base}");
            self.cloud_status_error = error || note_error;
        } else {
            self.cloud_status = base;
            self.cloud_status_error = error;
        }
    }

    fn apply_cloud_favorites(&mut self, ui: &AppWindow, seq: u64, result: Result<hg_account::FavoritesPage, String>) {
        if seq != self.cloud_list_seq {
            return;
        }
        self.cloud_loading = false;
        match result {
            Ok(page) => {
                self.cloud_favorites_complete = page.complete;
                self.cloud_favorites_more = page.has_more;
                if page.complete {
                    self.known_favorites = page.items.iter().map(|it| it.series_id.clone()).collect();
                } else {
                    for it in &page.items {
                        self.known_favorites.insert(it.series_id.clone());
                    }
                }
                let count = page.items.len();
                let incomplete = !page.complete || page.has_more;
                self.cloud_favorites = page.items;
                self.cloud_favorites_loaded = true;
                self.request_favorite_meta();
                let mut s = format!("手机收藏 {count} 部");
                if incomplete {
                    s.push_str(" · 列表未完整读取，可能还有更多");
                }
                self.finish_cloud_list_status(s, false);
            }
            Err(e) => {
                self.finish_cloud_list_status(format!("手机收藏读取失败：{e}"), true);
            }
        }
        self.sync_detail_cloud_buttons(ui);
        if ui.get_page() == 8 {
            self.render_cloud(ui);
        }
    }

    /// 线上收藏条目只有 series_id；通过公开详情接口补充标题、封面与集数（最多 24 条）。
    fn request_favorite_meta(&mut self) {
        let ids: Vec<String> = self
            .cloud_favorites
            .iter()
            .filter(|it| it.title.trim().is_empty())
            .take(24)
            .map(|it| it.series_id.clone())
            .collect();
        if ids.is_empty() {
            return;
        }
        self.cloud_meta_seq = self.cloud_meta_seq.wrapping_add(1);
        let seq = self.cloud_meta_seq;
        let count = ids.len();
        let _ = self.tx.send(Cmd::CloudFavoritesMeta { seq, series_ids: ids });
        println!("[m6] cloud favorites meta requested: count={count}");
    }

    fn apply_cloud_favorites_meta(&mut self, ui: &AppWindow, seq: u64, result: Result<Vec<FavoriteMeta>, String>) {
        if seq != self.cloud_meta_seq {
            return;
        }
        match result {
            Ok(metas) => {
                let mut filled = 0usize;
                for m in metas {
                    if let Some(it) = self.cloud_favorites.iter_mut().find(|it| it.series_id == m.series_id) {
                        let mut changed = false;
                        if it.title.trim().is_empty() && !m.title.trim().is_empty() {
                            it.title = m.title;
                            changed = true;
                        }
                        if it.cover.trim().is_empty() && !m.cover.trim().is_empty() {
                            it.cover = m.cover;
                            changed = true;
                        }
                        if it.episode_count == 0 && m.episode_count > 0 {
                            it.episode_count = m.episode_count;
                            changed = true;
                        }
                        if changed {
                            filled += 1;
                        }
                    }
                }
                println!("[m6] cloud favorites meta: filled={filled}");
            }
            Err(e) => println!("[m6] cloud favorites meta failed: {e}"),
        }
        if ui.get_page() == 8 {
            self.render_cloud(ui);
        }
    }

    fn apply_cloud_history(
        &mut self,
        ui: &AppWindow,
        seq: u64,
        offset: i64,
        result: Result<hg_account::HistoryListPage, String>,
    ) {
        if seq != self.cloud_list_seq {
            return;
        }
        self.cloud_loading = false;
        match result {
            Ok(page) => {
                if offset == 0 {
                    self.cloud_history = page.entries;
                } else {
                    for e in page.entries {
                        if !self
                            .cloud_history
                            .iter()
                            .any(|x| x.series_id == e.series_id && x.video_id == e.video_id && x.episode == e.episode)
                        {
                            self.cloud_history.push(e);
                        }
                    }
                }
                self.cloud_history_offset = page.next_offset;
                self.cloud_history_more = page.has_more;
                self.cloud_history_loaded = true;
                let count = self.cloud_history.len();
                let mut s = format!("云历史 {count} 条");
                if page.has_more {
                    s.push_str(" · 可加载更多");
                }
                self.finish_cloud_list_status(s, false);
            }
            Err(e) => {
                self.finish_cloud_list_status(format!("云历史读取失败：{e}"), true);
            }
        }
        if ui.get_page() == 8 {
            self.render_cloud(ui);
        }
    }

    fn apply_cloud_following(
        &mut self,
        ui: &AppWindow,
        seq: u64,
        cursor: String,
        result: Result<hg_account::FollowingPage, String>,
    ) {
        if seq != self.cloud_list_seq {
            return;
        }
        self.cloud_loading = false;
        match result {
            Ok(page) => {
                let first = cursor.is_empty();
                if first {
                    self.cloud_following.clear();
                    self.cloud_following_albums = 0;
                    self.cloud_following_full = false;
                    self.known_following.clear();
                }
                for it in page.items {
                    let sid = it.series_id.clone();
                    if !self.cloud_following.iter().any(|x| x.series_id == sid) {
                        self.cloud_following.push(it);
                    }
                    self.known_following.insert(sid);
                }
                self.cloud_following_albums += page.albums.len();
                self.cloud_following_cursor = page.cursor.clone();
                self.cloud_following_more = page.has_more;
                self.cloud_following_loaded = true;
                if !page.has_more {
                    self.cloud_following_full = true;
                    self.known_following = self.cloud_following.iter().map(|x| x.series_id.clone()).collect();
                }
                let count = self.cloud_following.len();
                let mut s = format!("追更 {count} 部");
                if self.cloud_following_albums > 0 {
                    s.push_str(&format!(" · 另有 {} 个合集（请在手机端查看）", self.cloud_following_albums));
                }
                if page.has_more {
                    s.push_str(" · 可加载更多");
                }
                self.finish_cloud_list_status(s, false);
            }
            Err(e) => {
                self.finish_cloud_list_status(format!("追更读取失败：{e}"), true);
            }
        }
        self.sync_detail_cloud_buttons(ui);
        if ui.get_page() == 8 {
            self.render_cloud(ui);
        }
    }

    fn apply_cloud_reservations(
        &mut self,
        ui: &AppWindow,
        seq: u64,
        result: Result<account::ReservationBundle, String>,
    ) {
        if seq != self.cloud_list_seq {
            return;
        }
        self.cloud_loading = false;
        match result {
            Ok(bundle) => {
                self.cloud_reservations_more = bundle.has_more;
                self.cloud_reservations_unsupported = bundle.unsupported_count;
                if !bundle.has_more && bundle.unsupported_count == 0 {
                    self.known_reservations = bundle.items.iter().map(|it| it.series_id.clone()).collect();
                } else {
                    for it in &bundle.items {
                        self.known_reservations.insert(it.series_id.clone());
                    }
                }
                // 保留本次会话中已取消预约的对象映射，详情页可用同一对象恢复预约。
                for it in &bundle.items {
                    if valid_sync_id(&it.reservation_id) {
                        self.reservation_ids
                            .insert(it.series_id.clone(), it.reservation_id.clone());
                    }
                }
                let offline = bundle.items.iter().filter(|it| !it.online).count();
                let online = bundle.items.iter().filter(|it| it.online).count();
                self.cloud_reservations = bundle.items;
                self.cloud_reservations_loaded = true;
                let mut s = format!("预约 {offline} 部待上线 · 已上线 {online} 部");
                if bundle.has_more || bundle.unsupported_count > 0 {
                    s.push_str(" · 列表未完整读取，可能还有更多");
                }
                self.finish_cloud_list_status(s, false);
            }
            Err(e) => {
                self.finish_cloud_list_status(format!("预约读取失败：{e}"), true);
            }
        }
        self.sync_detail_cloud_buttons(ui);
        if ui.get_page() == 8 {
            self.render_cloud(ui);
        }
    }

    fn apply_cloud_receipt(&mut self, ui: &AppWindow, seq: u64, result: Result<account::CloudReceipt, String>) {
        if self.cloud_busy && seq == self.cloud_action_seq {
            self.cloud_busy = false;
        }
        match result {
            Ok(item) => {
                let receipt = item.receipt.clone();
                let is_error = matches!(receipt.state.as_str(), "rejected" | "unknown");
                if receipt.state == "verified" {
                    self.apply_verified_known(&item.kind, &item.series_id, receipt.wanted, &receipt.target_id);
                }
                let list_changed = receipt.state == "verified" || receipt.state == "acknowledged";
                if list_changed {
                    self.invalidate_cloud_list(&item.kind);
                }
                self.cloud_status = receipt.message.clone();
                self.cloud_status_error = is_error;
                let detail_match = self
                    .detail
                    .as_ref()
                    .map(|d| d.meta.series_id == item.series_id)
                    .unwrap_or(false)
                    || (self.detail.is_none() && self.detail_series_id == item.series_id);
                if detail_match {
                    self.detail_notice = Some((receipt.message.clone(), is_error));
                }
                let tab_for_kind = match item.kind.as_str() {
                    "favorite" => 0,
                    "following" => 2,
                    "reservation" => 3,
                    _ => -1,
                };
                let mut refreshing = false;
                if list_changed && ui.get_page() == 8 && self.cloud_tab == tab_for_kind {
                    self.cloud_receipt_note = Some((receipt.message.clone(), is_error));
                    self.cloud_request_tab(ui);
                    refreshing = true;
                }
                println!(
                    "[m6] cloud receipt applied: kind={} state={} wanted={}",
                    item.kind, receipt.state, receipt.wanted
                );
                if !refreshing {
                    self.cloud_after_busy_ui(ui);
                }
            }
            Err(e) => {
                self.cloud_status = format!("云操作失败：{e}");
                self.cloud_status_error = true;
                if ui.get_page() == 6 {
                    self.detail_notice = Some((format!("云操作失败：{e}"), true));
                    self.sync_detail_cloud_buttons(ui);
                    self.render_detail(ui);
                }
                if ui.get_page() == 8 {
                    self.render_cloud(ui);
                }
            }
        }
    }

    fn apply_cloud_progress(
        &mut self,
        ui: &AppWindow,
        seq: u64,
        commit: bool,
        result: Result<hg_account::ProgressOutcome, String>,
    ) {
        if self.cloud_busy && seq == self.cloud_action_seq {
            self.cloud_busy = false;
        }
        match result {
            Ok(outcome) => {
                self.cloud_sync_message = outcome.message.clone();
                if outcome.state == "ready" {
                    if let Some(local) = outcome.local.clone() {
                        self.cloud_sync_local = Some(local);
                    }
                    self.cloud_sync_baseline = outcome.remote.clone();
                    self.cloud_sync_ready = !commit;
                } else {
                    self.cloud_sync_ready = false;
                    if matches!(outcome.state.as_str(), "readback" | "history_only") {
                        self.cloud_sync_baseline = outcome.remote.clone();
                    }
                }
                println!("[m6] cloud progress applied: commit={commit} state={}", outcome.state);
            }
            Err(e) => {
                self.cloud_sync_ready = false;
                self.cloud_sync_message = format!("进度同步失败：{e}");
                println!("[m6] cloud progress rejected: commit={commit}");
            }
        }
        if ui.get_page() == 8 {
            self.render_cloud(ui);
        }
    }

    fn apply_cloud_pending(&mut self, ui: &AppWindow, seq: u64, result: Result<Vec<account::CloudReceipt>, String>) {
        if self.cloud_busy && seq == self.cloud_action_seq {
            self.cloud_busy = false;
        }
        match result {
            Ok(list) => {
                let total = list.len();
                let verified = list.iter().filter(|r| r.receipt.state == "verified").count();
                let rejected = list.iter().filter(|r| r.receipt.state == "rejected").count();
                let mut has_fav = false;
                let mut has_fol = false;
                let mut has_res = false;
                for item in &list {
                    match item.kind.as_str() {
                        "favorite" => has_fav = true,
                        "following" => has_fol = true,
                        "reservation" => has_res = true,
                        _ => {}
                    }
                    if item.receipt.state != "verified" {
                        continue;
                    }
                    match item.kind.as_str() {
                        "favorite" | "following" => {
                            let sid = if item.series_id.is_empty() {
                                &item.receipt.target_id
                            } else {
                                &item.series_id
                            };
                            self.apply_verified_known(
                                &item.kind,
                                sid,
                                item.receipt.wanted,
                                &item.receipt.target_id,
                            );
                        }
                        "reservation" => {
                            let matched = self
                                .reservation_ids
                                .iter()
                                .find(|(_, v)| v.as_str() == item.receipt.target_id.as_str())
                                .map(|(k, _)| k.clone());
                            if let Some(sid) = matched {
                                self.apply_verified_known(
                                    "reservation",
                                    &sid,
                                    item.receipt.wanted,
                                    &item.receipt.target_id,
                                );
                            } else if !item.receipt.wanted {
                                self.known_reservations.remove(&item.receipt.target_id);
                            }
                        }
                        _ => {}
                    }
                }
                if has_fav {
                    self.cloud_favorites_loaded = false;
                }
                if has_fol {
                    self.cloud_following_loaded = false;
                    self.cloud_following_full = false;
                }
                if has_res {
                    self.cloud_reservations_loaded = false;
                }
                let summary = if total == 0 {
                    "没有未决的云操作".to_string()
                } else {
                    let mut s = format!("未决核对：共 {total} 条，已确认 {verified} 条");
                    if rejected > 0 {
                        s.push_str(&format!("，被拒绝 {rejected} 条"));
                    }
                    s
                };
                self.cloud_status = summary.clone();
                self.cloud_status_error = false;
                println!("[m6] cloud pending applied: count={total} verified={verified}");
                let tab_needs_refresh = ui.get_page() == 8
                    && total > 0
                    && ((self.cloud_tab == 0 && has_fav)
                        || (self.cloud_tab == 2 && has_fol)
                        || (self.cloud_tab == 3 && has_res));
                if tab_needs_refresh {
                    self.cloud_receipt_note = Some((summary, false));
                    self.cloud_request_tab(ui);
                } else {
                    self.cloud_receipt_note = None;
                    self.cloud_after_busy_ui(ui);
                }
            }
            Err(e) => {
                self.cloud_status = format!("核对未决操作失败：{e}");
                self.cloud_status_error = true;
                if ui.get_page() == 8 {
                    self.render_cloud(ui);
                }
            }
        }
    }

    fn latest_sync_record(&self) -> Option<(ProgressLocal, String)> {
        for r in &self.play_history {
            if r.position_ms < 1 || r.position_ms > 86_400_000 {
                continue;
            }
            if !valid_sync_id(&r.series_id) || !valid_sync_id(&r.video_id) {
                continue;
            }
            if !(1..=99_999).contains(&r.episode_index) {
                continue;
            }
            let watched = if r.watched_at_ms > 0 {
                r.watched_at_ms
            } else {
                r.updated_at_ms.max(1)
            };
            return Some((
                ProgressLocal {
                    series_id: r.series_id.clone(),
                    video_id: r.video_id.clone(),
                    episode: r.episode_index,
                    position_ms: r.position_ms,
                    watched_at_ms: watched,
                },
                r.title.clone(),
            ));
        }
        None
    }

    pub fn cloud_sync_preview(&mut self, ui: &AppWindow) {
        if self.account.is_none() {
            self.cloud_sync_message = "请先登录红果账号后同步进度".to_string();
            self.cloud_sync_ready = false;
            if ui.get_page() == 8 {
                self.render_cloud(ui);
            }
            return;
        }
        if self.cloud_busy {
            return;
        }
        let Some((local, _)) = self.latest_sync_record() else {
            self.cloud_sync_ready = false;
            self.cloud_sync_local = None;
            self.cloud_sync_message =
                "暂无可同步的本地进度：请先播放几秒后暂停或退出播放器，再点击「预览同步」".to_string();
            if ui.get_page() == 8 {
                self.render_cloud(ui);
            }
            return;
        };
        let Some((tx, seq)) = self.cloud_action_begin() else { return };
        self.cloud_sync_local = Some(local.clone());
        self.cloud_sync_baseline = None;
        self.cloud_sync_ready = false;
        self.cloud_sync_message = "正在读取手机历史并检查进度…".to_string();
        let _ = tx.send(AcctCmd::CloudProgressPreview { seq, local });
        println!("[m6] cloud progress preview requested");
        if ui.get_page() == 8 {
            self.render_cloud(ui);
        }
    }

    pub fn cloud_sync_commit(&mut self, ui: &AppWindow) {
        if self.account.is_none() {
            self.cloud_sync_message = "请先登录红果账号后同步进度".to_string();
            if ui.get_page() == 8 {
                self.render_cloud(ui);
            }
            return;
        }
        if self.cloud_busy {
            return;
        }
        if !self.cloud_sync_ready {
            self.cloud_sync_message = "请先点击「预览同步」并确认结果，再提交同步".to_string();
            if ui.get_page() == 8 {
                self.render_cloud(ui);
            }
            return;
        }
        let Some(local) = self.cloud_sync_local.clone() else {
            self.cloud_sync_ready = false;
            self.cloud_sync_message = "请先点击「预览同步」".to_string();
            if ui.get_page() == 8 {
                self.render_cloud(ui);
            }
            return;
        };
        let Some((tx, seq)) = self.cloud_action_begin() else { return };
        let baseline = self.cloud_sync_baseline.clone();
        self.cloud_sync_ready = false;
        self.cloud_sync_message = "正在提交进度并读回核对…".to_string();
        let _ = tx.send(AcctCmd::CloudProgressCommit { seq, local, baseline });
        println!("[m6] cloud progress commit requested");
        if ui.get_page() == 8 {
            self.render_cloud(ui);
        }
    }

    fn favorite_card(&self, it: &FavoriteItem) -> RecordCard {
        let title = if it.title.trim().is_empty() { "收藏剧集" } else { it.title.as_str() };
        let (c1, c2) = palette(&it.series_id, title);
        let img = self.covers.image_for(&it.cover);
        let sub = if it.episode_count > 0 {
            format!("手机收藏 · 全 {} 集", it.episode_count)
        } else {
            "手机收藏".to_string()
        };
        RecordCard {
            series_id: it.series_id.as_str().into(),
            episode: 0,
            title: title.into(),
            subtitle: sub.into(),
            badge: "收藏".into(),
            glyph: glyph(title).to_string().into(),
            c1,
            c2,
            percent: 0.0,
            has_cover: img.is_some(),
            cover: img.unwrap_or_default(),
        }
    }

    fn history_card(&self, it: &HistoryEntry) -> RecordCard {
        let (c1, c2) = palette(&it.series_id, &it.title);
        let img = self.covers.image_for(&it.cover);
        let ep = it.episode.max(1);
        let pos = fmt_time(it.position_ms as f64 / 1000.0);
        let mut parts = vec![format!("第 {ep} 集 · {pos}")];
        if it.episode_count > 0 {
            parts.push(format!("共 {} 集", it.episode_count));
        }
        if it.updated_at_ms > 0 {
            parts.push(format_date(it.updated_at_ms as i64));
        }
        let sub = parts.join(" · ");
        RecordCard {
            series_id: it.series_id.as_str().into(),
            episode: ep as i32,
            title: it.title.as_str().into(),
            subtitle: sub.into(),
            badge: format!("第 {ep} 集").into(),
            glyph: glyph(&it.title).to_string().into(),
            c1,
            c2,
            percent: 0.0,
            has_cover: img.is_some(),
            cover: img.unwrap_or_default(),
        }
    }

    fn following_card(&self, it: &FollowingSeries) -> RecordCard {
        let (c1, c2) = palette(&it.series_id, &it.title);
        let count = it.episode_count;
        let sub = match it.last_episode {
            Some(last) if count > 0 => {
                if it.caught_up == Some(true) {
                    format!("已看完 · 看到第 {last} 集 / 共 {count} 集")
                } else {
                    format!("看到第 {last} 集 / 共 {count} 集")
                }
            }
            _ if count > 0 => format!("共 {count} 集"),
            _ => "手机追更".to_string(),
        };
        let percent = match (it.last_episode, count) {
            (Some(last), n) if n > 0 => (last as f32 / n as f32).clamp(0.0, 1.0),
            _ => 0.0,
        };
        RecordCard {
            series_id: it.series_id.as_str().into(),
            episode: it.last_episode.unwrap_or(0) as i32,
            title: it.title.as_str().into(),
            subtitle: sub.into(),
            badge: if it.caught_up == Some(true) { "已追完".into() } else { "追更".into() },
            glyph: glyph(&it.title).to_string().into(),
            c1,
            c2,
            percent,
            has_cover: false,
            cover: Image::default(),
        }
    }

    fn reservation_card(&self, it: &ReservationItem) -> RecordCard {
        let (c1, c2) = palette(&it.series_id, &it.title);
        let img = self.covers.image_for(&it.cover);
        let mut parts = vec![if it.online { "已上线".to_string() } else { "待上线".to_string() }];
        if let Some(ts) = it.publish_at {
            parts.push(format!("预计 {}", format_date(ts as i64)));
        }
        if it.episode_count > 0 {
            parts.push(format!("全 {} 集", it.episode_count));
        }
        if !it.note.trim().is_empty() {
            parts.push(truncate_chars(it.note.trim(), 16));
        }
        let sub = parts.join(" · ");
        RecordCard {
            series_id: it.series_id.as_str().into(),
            episode: 0,
            title: it.title.as_str().into(),
            subtitle: sub.into(),
            badge: if it.online { "已上线".into() } else { "预约".into() },
            glyph: glyph(&it.title).to_string().into(),
            c1,
            c2,
            percent: 0.0,
            has_cover: img.is_some(),
            cover: img.unwrap_or_default(),
        }
    }

    fn render_cloud(&mut self, ui: &AppWindow) {
        let urls: Vec<String> = match self.cloud_tab {
            0 => self.cloud_favorites.iter().map(|it| it.cover.clone()).collect(),
            1 => self.cloud_history.iter().map(|it| it.cover.clone()).collect(),
            3 => self.cloud_reservations.iter().map(|it| it.cover.clone()).collect(),
            _ => Vec::new(),
        };
        for u in urls {
            if !u.trim().is_empty() {
                self.covers.ensure(&u);
            }
        }
        let logged = self.account.is_some();
        let items: Vec<RecordCard> = match self.cloud_tab {
            0 => self.cloud_favorites.iter().map(|it| self.favorite_card(it)).collect(),
            1 => self.cloud_history.iter().map(|it| self.history_card(it)).collect(),
            2 => self.cloud_following.iter().map(|it| self.following_card(it)).collect(),
            3 => self.cloud_reservations.iter().map(|it| self.reservation_card(it)).collect(),
            _ => Vec::new(),
        };
        let empty = items.is_empty();
        let count = items.len();
        let (action_label, show_action) = match self.cloud_tab {
            0 => ("取消收藏", true),
            2 => ("取消追更", true),
            3 => ("取消预约", true),
            _ => ("", false),
        };
        let has_more = match self.cloud_tab {
            1 => self.cloud_history_more,
            2 => self.cloud_following_more,
            _ => false,
        };
        let more_label = if self.cloud_loading { "加载中…" } else { "加载更多" };
        let count_label = match self.cloud_tab {
            0 => format!("{count} 部"),
            1 => format!("{count} 条"),
            2 => format!("{count} 部"),
            3 => format!("{count} 部"),
            _ => String::new(),
        };
        let empty_hint = if !logged {
            "请先登录红果账号后查看云片单".to_string()
        } else if self.cloud_loading && empty {
            "正在读取手机数据…".to_string()
        } else if self.cloud_status_error && empty {
            "读取失败，可点击上方「重试」".to_string()
        } else {
            match self.cloud_tab {
                0 => "手机收藏为空：在剧集详情页点击「收藏」即可加入".to_string(),
                1 => "云历史为空：播放过的剧集记录会显示在这里".to_string(),
                2 => "手机追更为空：在剧集详情页点击「追更」即可加入".to_string(),
                3 => "手机预约为空：待上线剧集预约需在手机端添加后在此查看".to_string(),
                _ => String::new(),
            }
        };
        let sync_summary = match self.latest_sync_record() {
            Some((local, title)) => format!(
                "本地最近进度：{} · 第 {} 集 · {}",
                truncate_chars(&title, 14),
                local.episode,
                fmt_time(local.position_ms as f64 / 1000.0)
            ),
            None => "暂无可同步的本地进度：播放几秒后暂停或退出播放器再试".to_string(),
        };
        let sync_ready = self.cloud_sync_ready && logged && !self.cloud_busy;
        let page_count = ((count + CLOUD_PAGE_SIZE - 1) / CLOUD_PAGE_SIZE).max(1);
        let page = self.cloud_page.min(page_count - 1);
        self.cloud_page = page;
        let start = page * CLOUD_PAGE_SIZE;
        let visible: Vec<RecordCard> = items.into_iter().skip(start).take(CLOUD_PAGE_SIZE).collect();
        let has_prev_page = page > 0;
        let has_next_page = (page + 1) * CLOUD_PAGE_SIZE < count;
        let page_label = if count > 0 {
            format!("第 {}/{} 页", page + 1, page_count)
        } else {
            String::new()
        };
        ui.set_cloud_tab(self.cloud_tab);
        ui.set_cloud_status(self.cloud_status.as_str().into());
        ui.set_cloud_status_error(self.cloud_status_error);
        ui.set_cloud_loading(self.cloud_loading);
        ui.set_cloud_busy(self.cloud_busy);
        ui.set_cloud_items(model(visible));
        ui.set_cloud_has_prev_page(has_prev_page);
        ui.set_cloud_has_next_page(has_next_page);
        ui.set_cloud_page_label(page_label.into());
        ui.set_cloud_empty_hint(empty_hint.into());
        ui.set_cloud_action_label(action_label.into());
        ui.set_cloud_show_action(show_action && logged);
        ui.set_cloud_has_more(has_more);
        ui.set_cloud_more_label(more_label.into());
        ui.set_cloud_count_label(count_label.into());
        ui.set_cloud_sync_summary(sync_summary.into());
        ui.set_cloud_sync_message(self.cloud_sync_message.as_str().into());
        ui.set_cloud_sync_ready(sync_ready);
    }

    // ------------------------------ 账号 / 登录页 ------------------------------

    /// 从我的页账号卡打开登录页（已登录时不重复打开）。
    pub fn open_login(&mut self, ui: &AppWindow) {
        if self.account.is_some() {
            return;
        }
        ui.set_page(7);
    }

    fn enter_login(&mut self, ui: &AppWindow, prev: i32) {
        if matches!(prev, 0 | 1 | 2 | 3 | 8) {
            self.login_return_page = prev;
        }
        self.login_tab = 0;
        ui.set_login_tab(0);
        self.qr_image = None;
        self.qr_has_image = false;
        ui.set_login_qr_has_image(false);
        if self.acct_tx.is_some() {
            self.qr = Some(qr_default(QrPhase::Creating, ""));
            self.render_login(ui);
            if let Some(tx) = &self.acct_tx {
                let _ = tx.send(AcctCmd::StartQr);
            }
            println!("[m4] enter login page: start qr requested");
        } else {
            self.qr = Some(qr_default(QrPhase::Error, "数据目录不可用，无法登录"));
            self.render_login(ui);
        }
    }

    pub fn login_tab(&mut self, ui: &AppWindow, tab: i32) {
        let tab = if tab == 1 { 1 } else { 0 };
        if self.login_tab == tab {
            return;
        }
        self.login_tab = tab;
        ui.set_login_tab(tab);
        if tab == 0 {
            let need_restart = match self.qr.as_ref() {
                None => true,
                Some(s) => s.phase.is_terminal(),
            };
            if need_restart {
                self.restart_qr(ui);
            } else {
                self.render_login(ui);
            }
        } else {
            self.render_login_sms(ui);
        }
    }

    pub fn refresh_qr(&mut self, ui: &AppWindow) {
        self.restart_qr(ui);
    }

    fn restart_qr(&mut self, ui: &AppWindow) {
        let Some(tx) = self.acct_tx.clone() else {
            return;
        };
        self.qr_image = None;
        self.qr_has_image = false;
        ui.set_login_qr_has_image(false);
        self.qr = Some(qr_default(QrPhase::Creating, ""));
        self.render_login(ui);
        let _ = tx.send(AcctCmd::StartQr);
        println!("[m4] qr refresh requested");
    }

    pub fn close_login(&mut self, ui: &AppWindow) {
        if ui.get_page() != 7 {
            return;
        }
        let target = if matches!(self.login_return_page, 0 | 1 | 2 | 3 | 8) {
            self.login_return_page
        } else {
            3
        };
        ui.set_page(target);
    }

    pub fn logout(&mut self, ui: &AppWindow) {
        if self.account.is_none() {
            return;
        }
        if let Some(tx) = &self.acct_tx {
            let _ = tx.send(AcctCmd::Logout);
            println!("[m4] logout requested");
        }
        self.render_profile(ui);
    }

    fn apply_qr(&mut self, ui: &AppWindow, snapshot: hg_account::QrSnapshot, image: Option<hg_account::QrImage>) {
        if let Some(img) = image {
            let buf = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&img.rgba, img.width, img.height);
            let slimg = Image::from_rgba8(buf);
            println!("[m4] qr image ready: {}x{}", img.width, img.height);
            self.qr_image = Some(slimg);
            self.qr_has_image = true;
        }
        self.qr = Some(snapshot);
        if ui.get_page() == 7 {
            self.render_login(ui);
        }
    }

    fn apply_logged_in(&mut self, ui: &AppWindow, uid: String, name: String, notice: String) {
        println!(
            "[m4] account state: logged_in uid_mask={} name_chars={}",
            account::mask_uid(&uid),
            name.chars().count()
        );
        self.account = Some(AccountInfo { uid, name: name.clone() });
        self.profile_notice = Some(if notice.is_empty() {
            format!("已登录：{name} · 会话已加密保存在本机")
        } else {
            notice
        });
        self.qr = None;
        self.qr_image = None;
        self.qr_has_image = false;
        ui.set_login_qr_has_image(false);
        self.sms_busy = false;
        self.sms_busy_op = 0;
        self.sms_pending_seq = None;
        self.sms_error = None;
        ui.set_login_sms_phone("".into());
        ui.set_login_sms_code("".into());
        self.reset_cloud_state();
        self.detail_notice = None;
        if ui.get_page() == 7 {
            let target = if self.login_return_page == 8 { 8 } else { 3 };
            ui.set_page(target);
        }
        self.sync_detail_cloud_buttons(ui);
        if ui.get_page() == 6 {
            self.render_detail(ui);
        }
        self.render_profile(ui);
    }

    fn apply_logged_out(&mut self, ui: &AppWindow, notice: String) {
        println!("[m4] account state: logged_out");
        self.account = None;
        self.profile_notice = Some(notice.clone());
        self.sms_busy = false;
        self.sms_busy_op = 0;
        self.sms_pending_seq = None;
        self.sms_error = None;
        ui.set_login_sms_phone("".into());
        ui.set_login_sms_code("".into());
        self.reset_cloud_state();
        self.cloud_busy = false;
        self.detail_notice = None;
        self.cloud_status = notice;
        self.cloud_status_error = false;
        self.sync_detail_cloud_buttons(ui);
        if ui.get_page() == 6 {
            self.render_detail(ui);
        }
        if ui.get_page() == 8 {
            self.render_cloud(ui);
        }
        self.render_profile(ui);
    }

    /// 发起短信验证码请求（首次会自动完成账号设备注册）。
    pub fn sms_send(&mut self, ui: &AppWindow, phone: String) {
        if self.account.is_some() {
            self.sms_error = Some("请先退出当前账号".to_string());
            self.render_login_sms(ui);
            return;
        }
        if self.sms_busy {
            return;
        }
        let Some(tx) = self.acct_tx.clone() else {
            self.sms_error = Some("数据目录不可用，无法登录".to_string());
            self.render_login_sms(ui);
            return;
        };
        self.sms_seq = self.sms_seq.wrapping_add(1);
        let seq = self.sms_seq;
        self.sms_busy = true;
        self.sms_busy_op = 1;
        self.sms_pending_seq = Some(seq);
        self.sms_error = None;
        let _ = tx.send(AcctCmd::SmsSend { seq, phone });
        println!("[m5] sms send requested");
        self.render_login_sms(ui);
    }

    /// 提交短信验证码登录。
    pub fn sms_login(&mut self, ui: &AppWindow, phone: String, code: String) {
        if self.account.is_some() {
            self.sms_error = Some("请先退出当前账号".to_string());
            self.render_login_sms(ui);
            return;
        }
        if self.sms_busy {
            return;
        }
        let Some(tx) = self.acct_tx.clone() else {
            self.sms_error = Some("数据目录不可用，无法登录".to_string());
            self.render_login_sms(ui);
            return;
        };
        self.sms_seq = self.sms_seq.wrapping_add(1);
        let seq = self.sms_seq;
        self.sms_busy = true;
        self.sms_busy_op = 2;
        self.sms_pending_seq = Some(seq);
        self.sms_error = None;
        let _ = tx.send(AcctCmd::SmsLogin { seq, phone, code });
        println!("[m5] sms login requested");
        self.render_login_sms(ui);
    }

    /// 用户在手机上完成官方验证后点击继续。
    pub fn sms_continue(&mut self, ui: &AppWindow) {
        if self.sms_busy {
            return;
        }
        let Some(tx) = self.acct_tx.clone() else {
            self.sms_error = Some("数据目录不可用，无法登录".to_string());
            self.render_login_sms(ui);
            return;
        };
        self.sms_seq = self.sms_seq.wrapping_add(1);
        let seq = self.sms_seq;
        self.sms_busy = true;
        self.sms_busy_op = 3;
        self.sms_pending_seq = Some(seq);
        self.sms_error = None;
        let _ = tx.send(AcctCmd::SmsContinue { seq });
        println!("[m5] sms continue requested");
        self.render_login_sms(ui);
    }

    fn apply_sms(&mut self, ui: &AppWindow, ev: account::SmsEvent) {
        if let Some(seq) = ev.seq {
            if self.sms_pending_seq == Some(seq) {
                self.sms_pending_seq = None;
                self.sms_busy = false;
                self.sms_busy_op = 0;
            }
        }
        if let Some(err) = ev.error {
            self.sms_error = Some(err);
        } else if ev.clear_error {
            self.sms_error = None;
        }
        self.sms_status = ev.status;
        if ui.get_page() == 7 {
            self.render_login_sms(ui);
        }
    }

    fn render_login_sms(&mut self, ui: &AppWindow) {
        let busy = self.sms_busy;
        let op = self.sms_busy_op;
        let status = self.sms_status.clone();
        let retry = status.retry_after;
        let has_verification = status.verification.is_some();
        let phase = status.phase.as_str();

        ui.set_login_sms_busy(busy);
        ui.set_login_sms_retry(retry.min(i32::MAX as u32) as i32);
        ui.set_login_sms_phase(phase.into());
        ui.set_login_sms_has_verification(has_verification);
        ui.set_login_sms_error(self.sms_error.clone().unwrap_or_default().into());

        let (verify_dest, verify_content, verify_label) = match &status.verification {
            Some(v) => (
                v.destination.clone(),
                v.content.clone(),
                format!("验证指引剩余 {}", fmt_mmss(v.expires_in)),
            ),
            None => (String::new(), String::new(), String::new()),
        };
        ui.set_login_sms_verify_destination(verify_dest.into());
        ui.set_login_sms_verify_content(verify_content.into());
        ui.set_login_sms_verify_expires_label(verify_label.into());

        let send_label = if op == 1 {
            "发送中…".to_string()
        } else if retry > 0 {
            format!("{retry}s 后重发")
        } else {
            "获取验证码".to_string()
        };
        let login_label = if op == 2 { "登录中…".to_string() } else { "登录".to_string() };
        let continue_label = if op == 3 { "正在确认…".to_string() } else { "我已完成验证，继续".to_string() };
        let hint = if op == 1 {
            "正在准备账号设备并发送验证码，请稍候…".to_string()
        } else if op == 2 {
            "正在验证短信验证码，请稍候…".to_string()
        } else if op == 3 {
            "正在确认手机验证结果，请稍候…".to_string()
        } else {
            match phase {
                "code_sent" => "验证码已发送，请查看手机短信（5 分钟内有效）".to_string(),
                "send_failed_or_unknown" => "发送结果尚未确认，请勿连续重试；稍后可重新获取验证码".to_string(),
                "expired" => "验证码或验证已过期，请重新获取".to_string(),
                "verification_required" => String::new(),
                "authenticated" => "登录成功，正在进入账号…".to_string(),
                _ => "仅支持中国大陆手机号；验证码仅用于本次登录，不保存在本机".to_string(),
            }
        };
        ui.set_login_sms_send_label(send_label.into());
        ui.set_login_sms_login_label(login_label.into());
        ui.set_login_sms_continue_label(continue_label.into());
        ui.set_login_sms_hint(hint.into());
    }

    fn render_login(&mut self, ui: &AppWindow) {
        ui.set_login_tab(self.login_tab);
        ui.set_login_qr_has_image(self.qr_has_image);
        if let Some(img) = self.qr_image.as_ref() {
            ui.set_login_qr_image(img.clone());
        }
        let snap = self.qr.clone().unwrap_or_else(|| qr_default(QrPhase::Idle, ""));
        let phase = snap.phase;
        let loading;
        let dimmed;
        let overlay_title: String;
        let overlay_sub: String;
        let show_refresh;
        let status_title: String;
        let status_sub: String;
        let status_error;
        match phase {
            QrPhase::Idle | QrPhase::Creating => {
                loading = true;
                dimmed = false;
                overlay_title = String::new();
                overlay_sub = String::new();
                show_refresh = false;
                status_title = "正在获取二维码…".to_string();
                status_sub = "请稍候，二维码即将显示".to_string();
                status_error = false;
            }
            QrPhase::WaitingScan => {
                loading = false;
                dimmed = false;
                overlay_title = String::new();
                overlay_sub = String::new();
                show_refresh = false;
                status_title = "请使用红果 App 扫码登录".to_string();
                status_sub = if snap.message.is_empty() {
                    format!("请在有效期内扫码 · 剩余 {}", fmt_mmss(snap.expires_in))
                } else {
                    snap.message.clone()
                };
                status_error = false;
            }
            QrPhase::WaitingConfirm => {
                loading = false;
                dimmed = true;
                overlay_title = "已扫码".to_string();
                overlay_sub = "请在手机上确认登录".to_string();
                show_refresh = false;
                status_title = "已扫码，请在手机上确认登录".to_string();
                status_sub = format!("二维码剩余 {}", fmt_mmss(snap.expires_in));
                status_error = false;
            }
            QrPhase::Confirming => {
                loading = false;
                dimmed = true;
                overlay_title = "已确认".to_string();
                overlay_sub = "正在获取登录会话…".to_string();
                show_refresh = false;
                status_title = "登录确认中…".to_string();
                status_sub = "正在获取登录会话".to_string();
                status_error = false;
            }
            QrPhase::Exchanging => {
                loading = false;
                dimmed = true;
                overlay_title = "正在登录".to_string();
                overlay_sub = "正在建立安全会话…".to_string();
                show_refresh = false;
                status_title = "正在登录…".to_string();
                status_sub = "正在建立安全会话".to_string();
                status_error = false;
            }
            QrPhase::Verifying => {
                loading = false;
                dimmed = true;
                overlay_title = "正在登录".to_string();
                overlay_sub = "正在核验账号身份…".to_string();
                show_refresh = false;
                status_title = "正在登录…".to_string();
                status_sub = "正在核验账号身份".to_string();
                status_error = false;
            }
            QrPhase::Verified => {
                loading = false;
                dimmed = true;
                overlay_title = "登录成功".to_string();
                overlay_sub = "正在保存登录状态…".to_string();
                show_refresh = false;
                status_title = "登录成功".to_string();
                status_sub = snap.display_name.clone();
                status_error = false;
            }
            QrPhase::Expired => {
                loading = false;
                dimmed = true;
                overlay_title = "二维码已失效".to_string();
                overlay_sub = "点击下方按钮重新获取".to_string();
                show_refresh = true;
                status_title = "二维码已失效".to_string();
                status_sub = if snap.message.is_empty() {
                    "请刷新后重新扫码".to_string()
                } else {
                    snap.message.clone()
                };
                status_error = true;
            }
            QrPhase::Cancelled => {
                loading = false;
                dimmed = true;
                overlay_title = "已取消".to_string();
                overlay_sub = "点击下方按钮重新获取".to_string();
                show_refresh = true;
                status_title = "已取消扫码登录".to_string();
                status_sub = "点击刷新重新获取二维码".to_string();
                status_error = false;
            }
            QrPhase::Error => {
                loading = false;
                dimmed = true;
                overlay_title = "二维码暂不可用".to_string();
                overlay_sub = "点击下方按钮重试".to_string();
                show_refresh = true;
                status_title = "二维码获取失败".to_string();
                status_sub = if snap.message.is_empty() {
                    "请稍后重试".to_string()
                } else {
                    snap.message.clone()
                };
                status_error = true;
            }
        }
        ui.set_login_qr_loading(loading);
        ui.set_login_qr_dimmed(dimmed);
        ui.set_login_qr_overlay_title(overlay_title.into());
        ui.set_login_qr_overlay_sub(overlay_sub.into());
        ui.set_login_qr_show_refresh(show_refresh);
        ui.set_login_qr_status_title(status_title.into());
        ui.set_login_qr_status_sub(status_sub.into());
        ui.set_login_status_error(status_error);
        self.render_login_sms(ui);
    }

    fn render_profile(&mut self, ui: &AppWindow) {
        // 1) 为当前可见卡片申请真实封面
        let mut urls: Vec<String> = Vec::new();
        for r in self.play_history.iter().take(RECORD_SHOW) {
            urls.push(r.cover.clone());
        }
        for s in self.home_latest.iter().take(PROFILE_LATEST_SHOW + 3) {
            urls.push(s.cover.clone());
        }
        for u in urls {
            self.covers.ensure(&u);
        }
        let offline_covers: Vec<String> = self
            .offline
            .items
            .iter()
            .map(|it| it.cover.clone())
            .filter(|c| !c.trim().is_empty())
            .take(8)
            .collect();
        for u in offline_covers {
            self.covers.ensure(&u);
        }

        // 2) 账号卡：真实账号状态（未登录为本地访客；登录后展示 Passport 核验昵称与脱敏 UID）
        if let Some(acct) = self.account.clone() {
            ui.set_profile_user_name(acct.name.as_str().into());
            ui.set_profile_user_badge("已登录".into());
            let avatar: String = acct
                .name
                .chars()
                .next()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "红".to_string());
            ui.set_profile_user_avatar(avatar.into());
            ui.set_profile_user_sub1(format!("红果账号 UID {}", account::mask_uid(&acct.uid)).into());
            ui.set_profile_user_sub2("会话已加密保存在本机 · 30 天内有效".into());
            ui.set_profile_logged_in(true);
            ui.set_profile_account_pill("账号已登录".into());
        } else {
            ui.set_profile_user_name("本地访客".into());
            ui.set_profile_user_badge("未登录".into());
            ui.set_profile_user_avatar("访".into());
            let sub1 = match self.device_id.as_deref() {
                Some(id) => format!("匿名设备 ID {}", mask_id(id)),
                None => "匿名设备未注册".to_string(),
            };
            ui.set_profile_user_sub1(sub1.into());
            ui.set_profile_user_sub2("数据仅保存在本机".into());
            ui.set_profile_logged_in(false);
            ui.set_profile_account_pill("匿名设备模式".into());
        }

        // 3) 状态条（账号操作提示优先，其次为最新上架加载状态）
        let (status, status_error) = if let Some(notice) = self.profile_notice.clone() {
            (notice, false)
        } else if let Some(e) = self.home_latest_error.as_ref() {
            (format!("最新上架加载失败：{e}"), true)
        } else if !self.home_latest_loaded {
            ("正在加载最新上架…".to_string(), false)
        } else {
            (String::new(), false)
        };
        ui.set_profile_status(status.into());
        ui.set_profile_status_error(status_error);

        // 4) 统计卡：全部来自真实本地数据
        let today_count = self.home_latest.iter().filter(|s| s.today).count();
        let stats = vec![
            StatCell {
                num: self.play_history.len().to_string().into(),
                unit: "部".into(),
                label: "播放记录".into(),
                icon: 11,
            },
            StatCell {
                num: self.history.len().to_string().into(),
                unit: "条".into(),
                label: "搜索历史".into(),
                icon: 12,
            },
            StatCell {
                num: today_count.to_string().into(),
                unit: "部".into(),
                label: "今日上新".into(),
                icon: 14,
            },
            StatCell {
                num: self.offline.items.len().to_string().into(),
                unit: "集".into(),
                label: "离线缓存".into(),
                icon: 13,
            },
        ];
        ui.set_profile_stats(model(stats));

        // 5) 继续观看：真实本地播放历史
        let continues: Vec<RecordCard> = self
            .play_history
            .iter()
            .take(RECORD_SHOW)
            .map(|r| self.continue_card(r))
            .collect();
        let has_continues = !continues.is_empty();
        ui.set_profile_continues(model(continues));
        ui.set_profile_has_continues(has_continues);

        // 6) 最新上架：来自真实 latest(short_play)，使用海报卡片进入瀑布流
        let latest: Vec<Poster> = self
            .home_latest
            .iter()
            .take(PROFILE_LATEST_SHOW)
            .map(|s| self.series_poster(s))
            .collect();
        let has_latest = !latest.is_empty();
        ui.set_profile_latest(model(latest));
        ui.set_profile_has_latest(has_latest);
        let latest_empty = if self.home_latest_error.is_some() {
            "加载失败，点击上方「重试」".to_string()
        } else if self.home_latest_loaded {
            "上游暂无最新上架数据".to_string()
        } else {
            "正在加载最新上架…".to_string()
        };
        ui.set_profile_latest_empty(latest_empty.into());

        // 6.5) 离线缓存面板：按剧集分组，展示真实缓存条目与下载进度
        let offline_rows = self.offline_rows();
        let offline_bytes: u64 = self.offline.items.iter().map(|it| it.size_bytes).sum();
        let active_tasks = self
            .offline
            .tasks
            .iter()
            .filter(|t| matches!(t.state, DlState::Queued | DlState::Running))
            .count();
        let offline_summary = if self.offline.items.is_empty() && self.offline.tasks.is_empty() {
            "0 集".to_string()
        } else if self.offline.items.is_empty() {
            format!("{} 集缓存中", active_tasks.max(self.offline.tasks.len()))
        } else if active_tasks > 0 {
            format!(
                "{} 集 · {} · {} 集进行中",
                self.offline.items.len(),
                offline::format_bytes(offline_bytes),
                active_tasks
            )
        } else {
            format!(
                "{} 集 · {}",
                self.offline.items.len(),
                offline::format_bytes(offline_bytes)
            )
        };
        ui.set_profile_offline_summary(offline_summary.into());
        ui.set_profile_has_offline(!offline_rows.is_empty());
        ui.set_profile_offline_any(!self.offline.items.is_empty() || !self.offline.tasks.is_empty());
        ui.set_profile_offline(model(offline_rows));
        let (cache_summary, cache_removable) = match self.store.as_ref() {
            Some(store) => {
                let current = if self.player_session.is_some() && !self.player_media_key.is_empty() {
                    format!("{}.mp4", self.player_media_key)
                } else {
                    String::new()
                };
                let u = crate::cache::usage(store.root(), &current);
                if u.total_files == 0 {
                    ("播放缓存 0 MB".to_string(), false)
                } else {
                    (
                        format!(
                            "播放缓存 {} · 可清理 {}",
                            offline::format_bytes(u.total_bytes),
                            offline::format_bytes(u.removable_bytes)
                        ),
                        u.removable_bytes > 0,
                    )
                }
            }
            None => ("播放缓存不可用".to_string(), false),
        };
        ui.set_profile_media_cache_summary(cache_summary.into());
        ui.set_profile_media_cache_removable(cache_removable);

        // 7) 上新日历：真实当前周（北京时间 UTC+8），今日高亮
        let today = beijing_today_days();
        let weekday = (today + 3).rem_euclid(7); // 0 = 周一
        let monday = today - weekday;
        const LABELS: [&str; 7] = ["一", "二", "三", "四", "五", "六", "日"];
        let mut cells: Vec<DayCell> = Vec::with_capacity(7);
        let mut first_month = 0u32;
        let mut last_month = 0u32;
        let mut year = 0i64;
        for i in 0..7i64 {
            let (y, m, d) = civil_from_days(monday + i);
            if i == 0 {
                year = y;
                first_month = m;
            }
            if i == 6 {
                last_month = m;
            }
            cells.push(DayCell {
                label: LABELS[i as usize].into(),
                day: d as i32,
                is_today: monday + i == today,
            });
        }
        ui.set_profile_calendar(model(cells));
        let month_label = if first_month == last_month {
            format!("{year} 年 {first_month} 月")
        } else {
            format!("{first_month}–{last_month} 月")
        };
        ui.set_profile_calendar_month(month_label.into());

        // 8) 日历剧目：优先真实「今日上新」，否则最新一条
        let feature = self.home_latest.iter().find(|s| s.today).or_else(|| self.home_latest.first());
        if let Some(f) = feature {
            let (c1, c2) = palette(&f.series_id, &f.title);
            let img = self.covers.image_for(&f.cover);
            let eps = if f.episode_count > 0 {
                format!("全 {} 集", f.episode_count)
            } else {
                String::new()
            };
            let head = if f.today { "今日上新" } else { "最新上架" };
            let sub = if eps.is_empty() {
                head.to_string()
            } else {
                format!("{head} · {eps}")
            };
            ui.set_profile_calendar_feature(RecordCard {
                series_id: f.series_id.as_str().into(),
                episode: 0,
                title: f.title.as_str().into(),
                subtitle: sub.as_str().into(),
                badge: "".into(),
                glyph: glyph(&f.title).to_string().into(),
                c1,
                c2,
                percent: 0.0,
                has_cover: img.is_some(),
                cover: img.unwrap_or_default(),
            });
            ui.set_profile_calendar_feature_sub(sub.into());
            ui.set_profile_has_calendar_feature(true);
        } else {
            ui.set_profile_calendar_feature(RecordCard::default());
            ui.set_profile_calendar_feature_sub("".into());
            ui.set_profile_has_calendar_feature(false);
        }
    }

    // ------------------------------ 事件分发 ------------------------------

    fn apply_event(&mut self, ui: &AppWindow, ev: Ev) {
        match ev {
            Ev::Offline(snap) => self.apply_offline(ui, snap),
            Ev::Account(ev) => match ev {
                AcctEv::Qr { snapshot, image } => self.apply_qr(ui, snapshot, image),
                AcctEv::LoggedIn { uid, name, notice } => self.apply_logged_in(ui, uid, name, notice),
                AcctEv::LoggedOut { notice } => self.apply_logged_out(ui, notice),
                AcctEv::Sms(ev) => self.apply_sms(ui, ev),
                AcctEv::CloudFavorites { seq, result } => self.apply_cloud_favorites(ui, seq, result),
                AcctEv::CloudHistory { seq, offset, result } => self.apply_cloud_history(ui, seq, offset, result),
                AcctEv::CloudFollowing { seq, cursor, result } => self.apply_cloud_following(ui, seq, cursor, result),
                AcctEv::CloudReservations { seq, result } => self.apply_cloud_reservations(ui, seq, result),
                AcctEv::CloudReceipt { seq, result } => self.apply_cloud_receipt(ui, seq, result),
                AcctEv::CloudProgress { seq, commit, result } => self.apply_cloud_progress(ui, seq, commit, result),
                AcctEv::CloudPending { seq, result } => self.apply_cloud_pending(ui, seq, result),
            },
            Ev::Home { latest, rank } => self.apply_home(ui, latest, rank),
            Ev::Search { seq, query, offset, append, result } => {
                self.apply_search(ui, seq, query, offset, append, result)
            }
            Ev::Detail { seq, result } => self.apply_detail(ui, seq, result),
            Ev::VideoModel { seq, result } => self.apply_video_model(ui, seq, result),
            Ev::Playback { seq, result } => self.apply_playback(ui, seq, result),
            Ev::TheatreLatest { seq, tab, result } => self.apply_theatre_latest(ui, seq, tab, result),
            Ev::TheatreFilters { seq, tab, result } => self.apply_theatre_filters(ui, seq, tab, result),
            Ev::TheatreRank { seq, result } => self.apply_theatre_rank(ui, seq, result),
            Ev::MediaReady { seq, result } => self.apply_media_ready(ui, seq, result),
            Ev::CloudFavoritesMeta { seq, result } => self.apply_cloud_favorites_meta(ui, seq, result),
        }
    }
}

// ---------------------------------------------------------------------------
// 映射辅助函数
// ---------------------------------------------------------------------------

fn sms_default() -> SmsStatus {
    SmsStatus {
        authenticated: false,
        phase: "idle".to_string(),
        display_name: String::new(),
        retry_after: 0,
        verification: None,
    }
}

fn qr_default(phase: hg_account::QrPhase, message: &str) -> hg_account::QrSnapshot {
    hg_account::QrSnapshot {
        phase,
        expires_in: 0,
        retry_after_ms: 0,
        pending: false,
        message: message.to_string(),
        identity_verified: false,
        display_name: String::new(),
    }
}

fn fmt_mmss(secs: u32) -> String {
    format!("{:02}:{:02}", secs / 60, secs % 60)
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

/// 剧场筛选按钮的简短维度名（上游 row_name 形如「全部主题」）。
fn filter_dim_label(key: &str, fallback: &str) -> String {
    match key {
        "category_dim_theme" => "题材".to_string(),
        "category_dim_role" => "设定".to_string(),
        "category_dim_epoch" => "背景".to_string(),
        "sort" => "排序".to_string(),
        "gender" => "受众".to_string(),
        "online_time" => "时间".to_string(),
        _ => {
            let s = fallback.trim();
            s.strip_prefix("全部").filter(|r| !r.is_empty()).unwrap_or(s).to_string()
        }
    }
}

/// 详情页可见的离线状态签名：已缓存集数 + 任务状态（不含下载进度字节数）。
fn offline_detail_sig(snap: &OfflineSnapshot, series_id: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for it in &snap.items {
        if it.series_id == series_id {
            parts.push(format!("i{}", it.episode_index));
        }
    }
    for t in &snap.tasks {
        if t.series_id == series_id {
            let kind = match t.state {
                DlState::Queued => "q",
                DlState::Running => "r",
                DlState::Failed(_) => "f",
            };
            parts.push(format!("{kind}{}", t.episode_index));
        }
    }
    parts.sort();
    parts.join(",")
}

fn blank_row() -> Vec<EpisodeState> {
    (0..10).map(|_| EpisodeState { n: 0, state: 0, mark: 0 }).collect()
}

fn poster(title: &str, series_id: &str, meta: String, tag: String, eps: String, hot: bool) -> Poster {
    let (c1, c2) = palette(series_id, title);
    Poster {
        title: title.into(),
        meta: meta.into(),
        glyph: glyph(title).to_string().into(),
        c1,
        c2,
        tag: tag.into(),
        eps: eps.into(),
        hot,
        series_id: series_id.into(),
        ..Poster::default()
    }
}

impl AppState {
    fn series_poster(&self, s: &SeriesItem) -> Poster {
        let mut p = series_poster_base(s);
        if let Some(img) = self.covers.image_for(&s.cover) {
            p.has_cover = true;
            p.cover = img;
        }
        p
    }

    fn search_poster(&self, it: &SearchItem) -> Poster {
        let mut p = search_poster_base(it);
        if let Some(img) = self.covers.image_for(&it.cover) {
            p.has_cover = true;
            p.cover = img;
        }
        p
    }
}

fn series_poster_base(s: &SeriesItem) -> Poster {
    let mut meta = s.tags.iter().take(2).cloned().collect::<Vec<_>>().join(" · ");
    if meta.is_empty() {
        meta = if !s.copyright.trim().is_empty() { s.copyright.trim().to_string() } else { "短剧".to_string() };
    }
    let tag: String = if s.today {
        "今日上新".to_string()
    } else {
        s.hot_text.trim().chars().take(8).collect()
    };
    let eps = if s.episode_count > 0 {
        format!("全 {} 集", s.episode_count)
    } else {
        String::new()
    };
    let hot = s.today || tag.contains('热') || tag.contains('爆');
    poster(&s.title, &s.series_id, meta, tag, eps, hot)
}

/// 搜索分页是否还能继续加载：上游声明还有更多、offset 确实推进、本页非空、未达条数上限，
/// 且追加页至少带来 1 条新结果（避免上游重复返回同一页导致无限翻页）。
fn search_more_after(
    upstream_more: bool,
    next_offset: u32,
    offset: u32,
    page_len: usize,
    append: bool,
    added: usize,
    total: usize,
) -> bool {
    upstream_more
        && next_offset > offset
        && page_len > 0
        && total < SEARCH_MAX_ITEMS
        && !(append && added == 0)
}

fn search_poster_base(it: &SearchItem) -> Poster {
    let mut meta = it.tags.iter().take(2).cloned().collect::<Vec<_>>().join(" · ");
    if meta.is_empty() {
        meta = it.actors.iter().take(2).cloned().collect::<Vec<_>>().join(" / ");
    }
    if meta.is_empty() {
        meta = "短剧".to_string();
    }
    let tag: String = it.hot_text.trim().chars().take(8).collect();
    let eps = if it.episode_count > 0 {
        format!("全 {} 集", it.episode_count)
    } else {
        String::new()
    };
    let hot = tag.contains('热') || tag.contains('爆');
    poster(&it.title, &it.series_id, meta, tag, eps, hot)
}

fn palette(series_id: &str, title: &str) -> (Color, Color) {
    const PALETTE: [((u8, u8, u8), (u8, u8, u8)); 8] = [
        ((0x5c, 0x24, 0x16), (0x1d, 0x0d, 0x08)),
        ((0x4d, 0x21, 0x58), (0x1a, 0x10, 0x22)),
        ((0x0f, 0x3d, 0x57), (0x08, 0x13, 0x1d)),
        ((0x12, 0x3e, 0x2f), (0x07, 0x14, 0x0f)),
        ((0x4d, 0x1c, 0x35), (0x17, 0x0a, 0x11)),
        ((0x27, 0x2c, 0x62), (0x0b, 0x0d, 0x20)),
        ((0x4f, 0x3a, 0x12), (0x18, 0x0f, 0x04)),
        ((0x1c, 0x3b, 0x4a), (0x08, 0x11, 0x17)),
    ];
    let key = if series_id.is_empty() { title } else { series_id };
    let idx = (fnv1a(key) % PALETTE.len() as u32) as usize;
    let (a, b) = PALETTE[idx];
    (Color::from_rgb_u8(a.0, a.1, a.2), Color::from_rgb_u8(b.0, b.1, b.2))
}

fn fnv1a(s: &str) -> u32 {
    let mut h: u32 = 2_166_136_261;
    for b in s.bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(16_777_619);
    }
    h
}

fn glyph(title: &str) -> char {
    title
        .chars()
        .find(|c| !c.is_whitespace() && !c.is_ascii_punctuation() && !"《》“”「」【】（）()：:·，,。".contains(*c))
        .unwrap_or('剧')
}

/// 未分集命名的短剧里，剧集行的 title 有时是整剧简介；过长时不作为本集字幕显示。
fn episode_caption(title: &str) -> String {
    let t = title.trim();
    if t.is_empty() || t.chars().count() > 18 {
        String::new()
    } else {
        t.to_string()
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push('…');
        out
    }
}

pub(crate) fn quality_label(t: &VideoTrack) -> String {
    let def = t.definition.trim();
    if !def.is_empty() {
        def.to_ascii_uppercase()
    } else if t.height > 0 {
        format!("{}P", t.height)
    } else {
        "清晰".to_string()
    }
}

fn quality_suffix(t: &VideoTrack) -> &'static str {
    let def = t.definition.trim();
    let digits: String = def.chars().take_while(|c| c.is_ascii_digit()).collect();
    let lines = digits.parse::<u32>().unwrap_or(t.height / 2);
    if lines >= 1000 {
        "高清"
    } else if lines >= 700 {
        "标清"
    } else {
        "流畅"
    }
}

fn fmt_trim(v: f64) -> String {
    let s = format!("{v:.1}");
    s.strip_suffix(".0").map(str::to_string).unwrap_or(s)
}

fn fmt_wan(n: u64) -> String {
    if n >= 100_000_000 {
        format!("{} 亿", fmt_trim(n as f64 / 100_000_000.0))
    } else if n >= 10_000 {
        format!("{} 万", fmt_trim(n as f64 / 10_000.0))
    } else {
        n.to_string()
    }
}

fn fmt_time(secs: f64) -> String {
    let total = if secs.is_finite() && secs > 0.0 { secs.round() as u64 } else { 0 };
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

fn format_date(ts: i64) -> String {
    if ts <= 0 {
        return "—".to_string();
    }
    let secs = if ts > 100_000_000_000 { ts / 1000 } else { ts };
    // 上游时间戳为 UTC 秒；按北京时间（UTC+8）取日期
    let days = (secs + 8 * 3600).div_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 北京时间（UTC+8）自 1970-01-01 起的天数。
fn beijing_today_days() -> i64 {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (secs + 8 * 3600).div_euclid(86_400)
}

/// 轨道编码是否可播放：ByteVC2（`bytevc2` / `bvc2`）不在内置解码器支持范围，选轨时排除；
/// 缺省或其他编码保持原有路径（与旧客户端 `desktop_track_compatible` 规则一致）。
fn track_codec_supported(codec_type: &str) -> bool {
    let c = codec_type.trim().to_ascii_lowercase();
    c != "bytevc2" && c != "bvc2"
}

/// 播放器倍速循环：按 `PLAYER_SPEEDS` 顺序取下一档，末档回到首档。
/// 当前值不在列表内（如异常状态）时回到默认 1.00x。
fn next_player_speed(current: f64) -> f64 {
    match PLAYER_SPEEDS.iter().position(|s| (s - current).abs() < 1e-3) {
        Some(i) => PLAYER_SPEEDS[(i + 1) % PLAYER_SPEEDS.len()],
        None => PLAYER_SPEEDS[0],
    }
}

/// 云进度同步使用的剧集/视频标识：与账号库一致的数字标识。
fn valid_sync_id(s: &str) -> bool {
    let b = s.as_bytes();
    (8..=19).contains(&b.len())
        && (b'1'..=b'9').contains(&b[0])
        && b[1..].iter().all(|c| c.is_ascii_digit())
        && s.parse::<i64>().is_ok()
}

/// 匿名设备 ID 脱敏展示（保留首尾 4 位）。
fn mask_id(id: &str) -> String {
    let chars: Vec<char> = id.chars().collect();
    if chars.len() <= 10 {
        return id.to_string();
    }
    let head: String = chars.iter().take(4).collect();
    let tail: String = chars.iter().skip(chars.len() - 4).collect();
    format!("{head}····{tail}")
}

#[allow(dead_code)]
fn _now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_helpers() {
        assert_eq!(fmt_time(104.2), "01:44");
        assert_eq!(fmt_time(0.0), "00:00");
        assert_eq!(fmt_time(3661.0), "01:01:01");
        assert_eq!(fmt_wan(26_521_768), "2652.2 万");
        assert_eq!(fmt_wan(120_000_000), "1.2 亿");
        assert_eq!(fmt_wan(9999), "9999");
        assert_eq!(format_date(1_797_613_000), "2026-12-19");
        assert_eq!(format_date(0), "—");
        assert_eq!(truncate_chars("一二三四五六七", 6), "一二三四五六…");
        assert_eq!(glyph("《初见玫瑰》"), '初');
        assert_eq!(glyph("  "), '剧');
        assert_eq!(mask_id("123456789012"), "1234····9012");
        assert_eq!(mask_id("12345"), "12345");
        // 1970-01-01（days=0）是周四；周一为 0 时周四 = 3
        assert_eq!((0i64 + 3).rem_euclid(7), 3);
        // 2026-12-19 是周六（周一为 0 时 = 5）
        let days = 20_806i64; // 2026-12-19 距 1970-01-01 的天数（由 format_date 测试反推核对）
        let (y, m, d) = civil_from_days(days);
        assert_eq!((y, m, d), (2026, 12, 19));
        assert_eq!((days + 3).rem_euclid(7), 5);
        assert!(valid_sync_id("7719435955953749016"));
        assert!(!valid_sync_id("07719435955953749016"));
        assert!(!valid_sync_id("771943595595374901a"));
        assert!(!valid_sync_id("1234567"));
        assert!(!valid_sync_id(""));
        // 倍速循环必须完整经过低倍速档位再回到 1.00x
        let mut s = 1.0f64;
        let mut seen = Vec::new();
        for _ in 0..PLAYER_SPEEDS.len() {
            s = next_player_speed(s);
            seen.push(s);
        }
        assert_eq!(seen, vec![1.25, 1.5, 2.0, 0.75, 0.5, 1.0]);
        assert_eq!(next_player_speed(1.75), 1.0);
        // ByteVC2 轨道（大小写不敏感）不可播放，其余保持兼容
        assert!(!track_codec_supported("bytevc2"));
        assert!(!track_codec_supported(" BVC2 "));
        assert!(track_codec_supported("bytevc1"));
        assert!(track_codec_supported("h264"));
        assert!(track_codec_supported(""));
    }

    #[test]
    fn search_paging_guards() {
        // 首屏：上游还有更多且 offset 推进、结果非空 → 可继续加载
        assert!(search_more_after(true, 10, 0, 10, false, 10, 10));
        // 上游明确结束
        assert!(!search_more_after(false, 20, 10, 10, true, 10, 20));
        // offset 未推进（上游重复分页）→ 停止
        assert!(!search_more_after(true, 0, 0, 10, false, 10, 10));
        // 空页 → 停止
        assert!(!search_more_after(true, 20, 10, 0, true, 0, 10));
        // 追加整页都是重复条目（added=0）→ 停止，避免无限翻页
        assert!(!search_more_after(true, 20, 10, 10, true, 0, 10));
        // 首次结果（append=false）即使 added=0 也不会误判（由 page_len 决定）
        assert!(search_more_after(true, 10, 0, 10, false, 0, 10));
        // 达到条数上限 → 停止
        assert!(!search_more_after(true, 30, 20, 10, true, 5, SEARCH_MAX_ITEMS));
        // 跳片头固定步长 5 秒
        assert_eq!(PLAYER_INTRO_SKIP_SECS, 5.0);
    }

    #[test]
    fn theatre_infinite_feed_merge() {
        fn item(i: usize) -> TheatreItem {
            TheatreItem {
                series_id: i.to_string(),
                title: format!("剧{i}"),
                cover: String::new(),
                meta: String::new(),
                tag: String::new(),
                eps: String::new(),
                hot: false,
            }
        }
        let mut t = TheatreTab::new();
        assert!(!t.loaded);
        assert!(!t.has_more);

        // 第一页：offset 从 0 推进到 18 且 has_more=true → 可继续加载
        let (added, pool) = t.merge_page((0..18).map(item).collect(), 18, true);
        assert_eq!((added, pool), (18, 18));
        assert!(t.loaded);
        assert!(t.has_more);
        assert_eq!(t.next_offset, 18);

        // 第二页含重复 + 新条目：只追加新条目，仍可继续加载
        let second: Vec<TheatreItem> = (12..30).map(item).collect();
        let (added, pool) = t.merge_page(second, 36, true);
        assert_eq!((added, pool), (12, 30));
        assert!(t.has_more);

        // 上游不再推进 offset：即使 has_more=true 也必须停止，避免无限请求
        let (added, pool) = t.merge_page((30..40).map(item).collect(), 36, true);
        assert_eq!((added, pool), (10, 40));
        assert!(!t.has_more);

        // 整页重复：同样停止
        let mut t2 = TheatreTab::new();
        t2.merge_page((0..18).map(item).collect(), 18, true);
        let (added, _) = t2.merge_page((0..18).map(item).collect(), 36, true);
        assert_eq!(added, 0);
        assert!(!t2.has_more);

        // 上游明确结束：停止加载
        let mut t3 = TheatreTab::new();
        t3.merge_page((0..5).map(item).collect(), 5, false);
        assert!(!t3.has_more);
    }

    #[test]
    fn theatre_filter_labels_and_reset_feed() {
        assert_eq!(filter_dim_label("category_dim_theme", "全部主题"), "题材");
        assert_eq!(filter_dim_label("category_dim_role", "全部设定"), "设定");
        assert_eq!(filter_dim_label("category_dim_epoch", "全部背景"), "背景");
        assert_eq!(filter_dim_label("sort", "全部推荐"), "排序");
        assert_eq!(filter_dim_label("gender", "全部受众"), "受众");
        assert_eq!(filter_dim_label("online_time", "全部时间"), "时间");
        assert_eq!(filter_dim_label("creation_status", "全部状态"), "状态");
        assert_eq!(filter_dim_label("other_key", "全部其他"), "其他");

        // 筛选变更/刷新只清空 feed 与分页会话，保留已选筛选条件
        let mut t = TheatreTab::new();
        t.selections.push(("category_dim_theme".into(), vec!["cate_9165".into()]));
        t.feed_session = "sess".into();
        t.merge_page(
            vec![TheatreItem {
                series_id: "1".into(),
                title: "剧1".into(),
                cover: String::new(),
                meta: String::new(),
                tag: String::new(),
                eps: String::new(),
                hot: false,
            }],
            18,
            true,
        );
        assert!(t.loaded && t.has_more && t.feed_session == "sess");
        t.reset_feed();
        assert!(t.items.is_empty());
        assert!(!t.loaded && !t.has_more && !t.loading);
        assert!(t.feed_session.is_empty());
        assert!(t.next_offset == 0 && t.error.is_none());
        assert_eq!(t.selections.len(), 1);
    }
}
