#![recursion_limit = "256"]
//! 真实上游接口（M1）：匿名设备注册 + THL 六头签名 + 榜单/搜索/选集/详情/最新上架/播放模型。
//!
//! 所有请求都先由 `hg-sign` 在进程内调用 `thl-sign.js` 生成签名头；匿名设备身份
//! 保存在 `hg-store` 的数据目录（`playback-thl-device.json`），不接触账号凭据。

pub mod models;
mod codec;
mod parse;
mod register;

pub use models::*;

use hg_sign::{sign_playback, Signer};
use hg_store::{DeviceIdentity, Store};
use serde_json::Value;
use std::fmt;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// crate 名称，供启动自检展示。
pub const CRATE_NAME: &str = "hg-api";

const API_HOST: &str = "https://api5-normal-sinfonlinea.fqnovel.com";
const API_HOST_B: &str = "https://api5-normal-sinfonlineb.fqnovel.com";
const PLAYER_HOST: &str = "https://reading.snssdk.com";

const SEARCH_PATH: &str = "/reading/bookapi/search/tab/v";
const EPISODES_PATH: &str = "/novel/player/multi_video_detail/v1/";
const VIDEO_DETAIL_PATH: &str = "/novel/player/video_detail/v1/";
const LATEST_PATH: &str = "/reading/distribution/category/landpage/v1/";
const RANK_PATH: &str = "/reading/bookapi/bookmall/cell/change/v";
const VIDEO_MODEL_PATH: &str = "/novel/player/video_model/v1/";
const VIDEO_TAB_PATH: &str = "/reading/bookapi/video_tab/multi_video_model/v1/";

const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

const VIDEO_UA: &str = "com.phoenix.read/71332 (Linux; U; Android 16; zh_CN; 25053RT47C; Build/BP2A.250605.031.A3; Cronet/TTNetVersion:04657795 2026-01-23 QuicVersion:c67e9834 2025-09-08)";

/// 7.3.9.32 应用配置（与 thl-sign.js 的签名配置一致，字段顺序即参与签名的顺序）。
const BASE_VALUES: &[(&str, &str)] = &[
    ("ac", "wifi"),
    ("channel", "update_64"),
    ("aid", "8662"),
    ("app_name", "novelread"),
    ("version_code", "73932"),
    ("version_name", "7.3.9.32"),
    ("device_platform", "android"),
    ("os", "android"),
    ("os_version", "16"),
    ("ssmix", "a"),
    ("device_type", "25053RT47C"),
    ("device_brand", "Redmi"),
    ("language", "zh"),
    ("os_api", "36"),
    ("manifest_version_code", "73932"),
    ("resolution", "1280*2772"),
    ("dpi", "520"),
    ("update_version_code", "73932"),
    ("host_abi", "arm64-v8a"),
    ("dragon_device_type", "phone"),
    ("pv_player", "73932"),
    ("compliance_status", "0"),
    ("need_personal_recommend", "1"),
    ("player_so_load", "1"),
    ("is_android_pad_screen", "0"),
];

const RANK_CELL_ID: &str = "7470092475068071998";

#[derive(Debug)]
pub enum ApiError {
    Store(hg_store::StoreError),
    Sign(hg_sign::SignError),
    Http(reqwest::Error),
    HttpStatus { status: u16 },
    EmptyResponse,
    ResponseTooLarge { bytes: usize },
    Json { source: serde_json::Error },
    Upstream { context: &'static str, code: i64, message: String },
    Protocol { context: &'static str, detail: String },
    InvalidInput(String),
    Registration(String),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiError::Store(e) => write!(f, "数据目录错误: {e}"),
            ApiError::Sign(e) => write!(f, "签名失败: {e}"),
            ApiError::Http(e) => write!(f, "网络请求失败: {e}"),
            ApiError::HttpStatus { status } => write!(f, "上游返回 HTTP {status}"),
            ApiError::EmptyResponse => write!(f, "上游返回空响应"),
            ApiError::ResponseTooLarge { bytes } => write!(f, "上游响应过大（{bytes} 字节）"),
            ApiError::Json { source } => write!(f, "响应 JSON 解析失败: {source}"),
            ApiError::Upstream { context, code, message } => {
                write!(f, "上游拒绝（{context}）code={code} message={message}")
            }
            ApiError::Protocol { context, detail } => write!(f, "响应不符合协议（{context}）: {detail}"),
            ApiError::InvalidInput(m) => write!(f, "参数无效: {m}"),
            ApiError::Registration(m) => write!(f, "匿名设备注册失败: {m}"),
        }
    }
}

impl std::error::Error for ApiError {}

impl From<hg_store::StoreError> for ApiError {
    fn from(e: hg_store::StoreError) -> Self {
        ApiError::Store(e)
    }
}

impl From<hg_sign::SignError> for ApiError {
    fn from(e: hg_sign::SignError) -> Self {
        ApiError::Sign(e)
    }
}

impl From<reqwest::Error> for ApiError {
    fn from(e: reqwest::Error) -> Self {
        ApiError::Http(e)
    }
}

impl From<serde_json::Error> for ApiError {
    fn from(source: serde_json::Error) -> Self {
        ApiError::Json { source }
    }
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn latest_scene(genre: &str) -> Result<&'static str, ApiError> {
    match genre {
        "short_play" => Ok("default"),
        "comic_series" => Ok("comic_series"),
        "ai_series" => Ok("ai_series"),
        _ => Err(ApiError::InvalidInput(format!("无效的 genre: {genre}"))),
    }
}

fn rank_sub(board: &str) -> Result<String, ApiError> {
    let sub = match board {
        "recommend" => "comic_series_hot_rank",
        "hot" => "comic_series_hot_play",
        "new" => "comic_series_new_rank",
        other
            if !other.is_empty()
                && other.len() <= 64
                && other.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') =>
        {
            other
        }
        _ => return Err(ApiError::InvalidInput(format!("未知榜单: {board}"))),
    };
    Ok(sub.to_string())
}

/// 真实上游客户端。可在多线程间共享（内部签名串行、HTTP 客户端线程安全）。
pub struct Upstream {
    http: reqwest::blocking::Client,
    /// ByteVC2 兼容模型请求专用客户端：不走代理、不跟随重定向、不做 Cookie/认证。
    compat_http: reqwest::blocking::Client,
    store: Store,
    signer: Signer,
    identity: Mutex<Option<DeviceIdentity>>,
}

impl Upstream {
    /// 使用给定数据目录打开上游客户端（延迟到首次请求时再加载/注册设备身份）。
    pub fn open(store: Store) -> Result<Self, ApiError> {
        let http = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(25))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let compat_http = reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()?;
        let signer = Signer::new()?;
        Ok(Self { http, compat_http, store, signer, identity: Mutex::new(None) })
    }

    /// 打开默认数据目录 `%LOCALAPPDATA%\HongguoRust\data`。
    pub fn open_default() -> Result<Self, ApiError> {
        let store = Store::open()?;
        Self::open(store)
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn data_dir(&self) -> &Path {
        self.store.root()
    }

    /// 当前匿名设备身份：优先内存缓存，其次数据目录文件，最后向上游注册并落盘。
    pub fn identity(&self) -> Result<DeviceIdentity, ApiError> {
        {
            let cached = self.identity.lock().map_err(|_| ApiError::Registration("身份锁失效".into()))?;
            if let Some(id) = cached.as_ref() {
                return Ok(id.clone());
            }
        }
        if let Some(id) = self.store.load_device_identity() {
            let mut cached = self.identity.lock().map_err(|_| ApiError::Registration("身份锁失效".into()))?;
            *cached = Some(id.clone());
            return Ok(id);
        }
        let id = self.register_identity()?;
        self.store.save_device_identity(&id)?;
        let mut cached = self.identity.lock().map_err(|_| ApiError::Registration("身份锁失效".into()))?;
        *cached = Some(id.clone());
        Ok(id)
    }

    /// 重新注册匿名设备身份并覆盖数据目录中的文件（仅在空响应等场景使用）。
    pub fn refresh_identity(&self) -> Result<DeviceIdentity, ApiError> {
        let id = self.register_identity()?;
        self.store.save_device_identity(&id)?;
        let mut cached = self.identity.lock().map_err(|_| ApiError::Registration("身份锁失效".into()))?;
        *cached = Some(id.clone());
        Ok(id)
    }

    fn base_values_with_identity(identity: &DeviceIdentity) -> Vec<(String, String)> {
        let mut values: Vec<(String, String)> = BASE_VALUES
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        values.push(("iid".into(), identity.iid.clone()));
        values.push(("cdid".into(), identity.cdid.clone()));
        values.push(("device_id".into(), identity.device_id.clone()));
        values
    }

    fn send_signed(
        &self,
        method: reqwest::Method,
        base_url: &str,
        extra: &[(String, String)],
        body: Option<Vec<u8>>,
    ) -> Result<Value, ApiError> {
        let identity = self.identity()?;
        self.send_signed_with_identity(method, base_url, extra, body, &identity)
    }

    fn send_signed_with_identity(
        &self,
        method: reqwest::Method,
        base_url: &str,
        extra: &[(String, String)],
        body: Option<Vec<u8>>,
        identity: &DeviceIdentity,
    ) -> Result<Value, ApiError> {
        let now = now_ms();
        let mut values = Self::base_values_with_identity(identity);
        values.extend(extra.iter().cloned());
        values.push(("ts".into(), (now / 1000).to_string()));
        let signed = sign_playback(
            &self.signer,
            base_url,
            &values,
            body.as_deref(),
            now,
            &identity.device_id,
            &identity.iid,
        )?;
        let mut req = self
            .http
            .request(method, &signed.url)
            .header("User-Agent", VIDEO_UA)
            .header("Accept", "application/json; charset=utf-8,application/x-protobuf")
            .header("x-xs-from-web", "0")
            .header("x-ss-req-ticket", now.to_string())
            .header("x-tt-request-tag", "t=0;n=0")
            .header("sdk-version", "2")
            .header("passport-sdk-version", "50561")
            .header("x-vc-bdturing-sdk-version", "3.7.2.cn")
            .header("x-tt-dt", "");
        for (k, v) in &signed.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(bytes) = body {
            req = req.body(bytes);
        }
        let resp = req.send()?;
        let status = resp.status().as_u16();
        if status != 200 {
            return Err(ApiError::HttpStatus { status });
        }
        let bytes = resp.bytes()?;
        if bytes.len() > MAX_RESPONSE_BYTES {
            return Err(ApiError::ResponseTooLarge { bytes: bytes.len() });
        }
        if bytes.is_empty() {
            return Err(ApiError::EmptyResponse);
        }
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// 搜索短剧（综合 tab）。
    pub fn search(&self, query: &str, offset: u32) -> Result<SearchPage, ApiError> {
        self.search_mode(query, offset, SearchMode::Short)
    }

    /// 搜索短剧/漫剧（综合 tab，单次一页）。
    pub fn search_mode(&self, query: &str, offset: u32, mode: SearchMode) -> Result<SearchPage, ApiError> {
        let query = query.trim();
        if query.is_empty() || query.chars().count() > 80 || query.chars().any(|c| (c as u32) < 32) {
            return Err(ApiError::InvalidInput("搜索词为空、过长或含控制字符".into()));
        }
        if offset > 50_000 {
            return Err(ApiError::InvalidInput("offset 超出范围".into()));
        }
        let extra: Vec<(String, String)> = vec![
            ("query".into(), query.to_string()),
            ("tab_type".into(), "11".into()),
            ("count".into(), "100".into()),
            ("offset".into(), offset.to_string()),
            ("use_correct".into(), "true".into()),
            ("bookshelf_search_plan".into(), "4".into()),
            ("search_source".into(), "1".into()),
            ("tab_name".into(), "feed".into()),
            ("bookstore_tab".into(), "16".into()),
            ("user_is_login".into(), "0".into()),
            ("selected_items".into(), mode.selected_items().to_string()),
        ];
        let root = self.send_signed(
            reqwest::Method::GET,
            &format!("{API_HOST}{SEARCH_PATH}"),
            &extra,
            None,
        )?;
        parse::parse_search(&root, offset)
    }

    /// 选集列表（含整剧元数据）。
    pub fn episodes(&self, series_id: &str) -> Result<EpisodeDetail, ApiError> {
        if !parse::valid_series_id(series_id) {
            return Err(ApiError::InvalidInput(format!("无效的 series_id: {series_id}")));
        }
        let payload = serde_json::json!({
            "biz_param": {
                "detail_page_version": 0,
                "disable_digg_stat": false,
                "disable_video_relate_book": false,
                "image_shrink_datas_str": "",
                "need_all_video_definition": false,
                "need_mp4_align": false,
                "screen_width_px": "900",
                "source": 7,
                "use_os_player": false,
                "use_server_dns": false
            },
            "series_id": series_id
        });
        let body = serde_json::to_vec(&payload)?;
        let root = self.send_signed(
            reqwest::Method::POST,
            &format!("{API_HOST}{EPISODES_PATH}"),
            &[],
            Some(body),
        )?;
        parse::parse_episodes(&root, series_id)
    }

    /// 剧集公开资料（不含视频地址）。
    pub fn video_detail(&self, series_id: &str) -> Result<SeriesMeta, ApiError> {
        if !parse::valid_series_id(series_id) {
            return Err(ApiError::InvalidInput(format!("无效的 series_id: {series_id}")));
        }
        let payload = serde_json::json!({
            "series_id": series_id,
            "biz_param": {
                "caller_scene": "single_col",
                "detail_page_version": 0,
                "from_video_id": "",
                "need_all_video_definition": false,
                "need_mp4_align": false,
                "source": 4,
                "video_id_type": 1
            }
        });
        let body = serde_json::to_vec(&payload)?;
        let root = self.send_signed(
            reqwest::Method::POST,
            &format!("{API_HOST}{VIDEO_DETAIL_PATH}"),
            &[],
            Some(body),
        )?;
        parse::parse_video_detail(&root, series_id)
    }

    /// 最新上架（按体裁）。`seen` 为已展示的 series_id，用于服务端过滤重复项。
    pub fn latest(&self, genre: &str, offset: u32, seen: &[String]) -> Result<LatestPage, ApiError> {
        let scene = latest_scene(genre)?;
        let online_time: Vec<&str> = if genre == "short_play" { vec![] } else { vec!["days_7"] };
        let payload = serde_json::json!({
            "req_scene": scene,
            "req_type": "only_content",
            "need_selector_panel": false,
            "offset": offset,
            "limit": 18,
            "session_id": "",
            "filter_ids": seen.join(","),
            "select_items": {
                "category_dim_epoch": [],
                "online_time": online_time,
                "gender": [],
                "category_dim_role": [],
                "genre": [genre],
                "creation_status": [],
                "sort": ["online_time"],
                "category_dim_theme": []
            }
        });
        let body = serde_json::to_vec(&payload)?;
        let root = self.send_signed(
            reqwest::Method::POST,
            &format!("{API_HOST}{LATEST_PATH}"),
            &[],
            Some(body),
        )?;
        parse::parse_latest(&root, offset)
    }

    /// 读取分类筛选面板（题材 / 性别 / 状态 / 排序等可选维度与选项）。
    pub fn latest_filters(&self, genre: &str) -> Result<FilterPanel, ApiError> {
        let scene = latest_scene(genre)?;
        let payload = serde_json::json!({
            "req_scene": scene,
            "need_selector_panel": false,
            "req_type": "only_panel"
        });
        let body = serde_json::to_vec(&payload)?;
        let root = self.send_signed(
            reqwest::Method::POST,
            &format!("{API_HOST}{LATEST_PATH}"),
            &[],
            Some(body),
        )?;
        parse::parse_selector_panel(&root)
    }

    /// 按分类筛选条件读取最新上架；`selections` 为 (维度 key, 选中值列表)，未选维度传空。
    pub fn latest_filtered(
        &self,
        genre: &str,
        selections: &[(String, Vec<String>)],
        offset: u32,
        session: &str,
        seen: &[String],
    ) -> Result<LatestPage, ApiError> {
        const KEYS: [&str; 8] = [
            "category_dim_epoch",
            "online_time",
            "gender",
            "category_dim_role",
            "genre",
            "creation_status",
            "sort",
            "category_dim_theme",
        ];
        let scene = latest_scene(genre)?;
        let mut selected: std::collections::BTreeMap<&str, Vec<String>> =
            KEYS.iter().map(|k| (*k, Vec::new())).collect();
        for (key, values) in selections {
            if !KEYS.contains(&key.as_str()) {
                return Err(ApiError::InvalidInput(format!("未知筛选维度: {key}")));
            }
            if key == "genre" {
                if !values.is_empty() && !(values.len() == 1 && values[0] == genre) {
                    return Err(ApiError::InvalidInput("筛选体裁不匹配".into()));
                }
                continue;
            }
            if values.len() > 5 {
                return Err(ApiError::InvalidInput("筛选值过多".into()));
            }
            for v in values {
                if v.is_empty() || v.chars().count() > 100 || v.chars().any(|c| (c as u32) < 32) {
                    return Err(ApiError::InvalidInput("筛选值无效".into()));
                }
            }
            selected.insert(key.as_str(), values.clone());
        }
        selected.insert("genre", vec![genre.to_string()]);
        let payload = serde_json::json!({
            "req_scene": scene,
            "req_type": "only_content",
            "need_selector_panel": false,
            "offset": offset,
            "limit": 18,
            "session_id": session,
            "filter_ids": seen.join(","),
            "select_items": selected
        });
        let body = serde_json::to_vec(&payload)?;
        let root = self.send_signed(
            reqwest::Method::POST,
            &format!("{API_HOST}{LATEST_PATH}"),
            &[],
            Some(body),
        )?;
        parse::parse_latest_lax(&root, offset)
    }

    /// 漫剧榜单（recommend / hot / new 或自定义 sub_selected_items）。
    pub fn rank(&self, board: &str, limit: usize) -> Result<Vec<RankItem>, ApiError> {
        let sub = rank_sub(board)?;
        let limit = limit.clamp(1, 100);
        let session = uuid::Uuid::new_v4().to_string();
        let mut out: Vec<RankItem> = Vec::new();
        let mut offset = 0u32;
        for _page in 0..8 {
            let mut extra: Vec<(String, String)> = vec![
                ("cell_id".into(), RANK_CELL_ID.into()),
                ("tab_type".into(), "26".into()),
                ("client_req_type".into(), "2".into()),
                ("client_template".into(), "2".into()),
                ("screen_width_px".into(), "1350".into()),
                ("selected_items".into(), "comic_series_rank".into()),
                ("sub_selected_items".into(), sub.clone()),
                ("session_uuid".into(), session.clone()),
            ];
            if offset > 0 {
                extra.push(("offset".into(), offset.to_string()));
            }
            let root = self.send_signed(
                reqwest::Method::GET,
                &format!("{API_HOST}{RANK_PATH}"),
                &extra,
                None,
            )?;
            let page = parse::parse_rank_page(&root, offset, out.len() as u32)?;
            let page_len = page.items.len();
            out.extend(page.items);
            if out.len() >= limit || !page.has_more || page_len == 0 || page.next_offset <= offset {
                break;
            }
            offset = page.next_offset;
        }
        out.truncate(limit);
        Ok(out)
    }

    /// 榜单无限 feed 单页读取：`offset` 翻页，`session` 首次传 None，之后传上一页返回的 session。
    /// `rank_base` 为已加载条目数，用于连续计算排名（TOP 1~3 标签）。
    pub fn rank_feed_page(
        &self,
        board: &str,
        offset: u32,
        session: Option<&str>,
        rank_base: u32,
    ) -> Result<RankFeedPage, ApiError> {
        let sub = rank_sub(board)?;
        let session = match session.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => s.to_string(),
            None => uuid::Uuid::new_v4().to_string(),
        };
        let mut extra: Vec<(String, String)> = vec![
            ("cell_id".into(), RANK_CELL_ID.into()),
            ("tab_type".into(), "26".into()),
            ("client_req_type".into(), "2".into()),
            ("client_template".into(), "2".into()),
            ("screen_width_px".into(), "1350".into()),
            ("selected_items".into(), "comic_series_rank".into()),
            ("sub_selected_items".into(), sub),
            ("session_uuid".into(), session.clone()),
        ];
        if offset > 0 {
            extra.push(("offset".into(), offset.to_string()));
        }
        let root = self.send_signed(
            reqwest::Method::GET,
            &format!("{API_HOST}{RANK_PATH}"),
            &extra,
            None,
        )?;
        let page = parse::parse_rank_page(&root, offset, rank_base)?;
        Ok(RankFeedPage {
            items: page.items,
            has_more: page.has_more,
            next_offset: page.next_offset,
            session,
        })
    }

    /// 取单集播放模型（含清晰度轨道与加密信息）。
    ///
    /// 顺序：单集接口（持久身份）→ 空响应时刷新身份重试一次 → 无请求体的 video_tab 回退。
    pub fn video_model(&self, video_id: &str) -> Result<VideoModelInfo, ApiError> {
        if !parse::valid_video_id(video_id) {
            return Err(ApiError::InvalidInput(format!("无效的 video_id: {video_id}")));
        }
        let identity = self.identity()?;
        let payload = serde_json::json!({
            "video_id": video_id,
            "content_type": 1,
            "biz_param": {
                "detail_page_version": 0,
                "device_level": 3,
                "disable_digg_stat": false,
                "need_all_video_definition": true,
                "need_mp4_align": false,
                "use_os_player": false,
                "use_server_dns": false,
                "video_platform": 1024
            }
        });
        let body = serde_json::to_vec(&payload)?;
        let single_url = format!("{PLAYER_HOST}{VIDEO_MODEL_PATH}");
        match self.send_signed_with_identity(
            reqwest::Method::POST,
            &single_url,
            &[],
            Some(body.clone()),
            &identity,
        ) {
            Ok(root) => {
                let parsed = parse::parse_video_model(&root, video_id)?;
                return Ok(self.resolve_codec_fallback(parsed, video_id));
            }
            Err(ApiError::EmptyResponse) => {}
            Err(e) => return Err(e),
        }

        let refreshed = self.refresh_identity().ok();
        if let Some(id) = refreshed.as_ref() {
            match self.send_signed_with_identity(
                reqwest::Method::POST,
                &single_url,
                &[],
                Some(body),
                id,
            ) {
                Ok(root) => {
                    let parsed = parse::parse_video_model(&root, video_id)?;
                    return Ok(self.resolve_codec_fallback(parsed, video_id));
                }
                Err(ApiError::EmptyResponse) => {}
                Err(e) => return Err(e),
            }
        }

        let tab_identity = refreshed.unwrap_or(identity);
        let extra: Vec<(String, String)> = vec![
            ("video_id".into(), video_id.into()),
            ("video_id_type".into(), "0".into()),
            ("device_level".into(), "1".into()),
            ("need_all_video_definition".into(), "1".into()),
            ("need_mp4_align".into(), "0".into()),
            ("use_os_player".into(), "0".into()),
            ("video_platform".into(), "1024".into()),
            ("source".into(), "0".into()),
            ("from_video_id".into(), String::new()),
        ];
        let root = self.send_signed_with_identity(
            reqwest::Method::GET,
            &format!("{API_HOST_B}{VIDEO_TAB_PATH}"),
            &extra,
            None,
            &tab_identity,
        )?;
        let parsed = parse::parse_video_model_tab(&root, video_id)?;
        Ok(self.resolve_codec_fallback(parsed, video_id))
    }

    /// 仅当原始模型全部轨道为 ByteVC2 且携带合法 `fallback_api` 时，请求一次兼容模型并
    /// 解码地址信封；任何失败都保留原始模型（上层按既有规则提示无可用清晰度）。
    fn resolve_codec_fallback(&self, parsed: (VideoModelInfo, Value), video_id: &str) -> VideoModelInfo {
        let (info, raw) = parsed;
        if !codec::unsupported_only(&raw) {
            return info;
        }
        let target = match codec::compatibility_url(&raw) {
            Ok(url) => url,
            Err(reason) => {
                println!("[m1] bytevc2 fallback skipped: reason={reason}");
                return info;
            }
        };
        match self.fetch_compatible_model(&target, &raw, video_id) {
            Ok(model) => {
                println!("[m1] bytevc2 fallback: ok tracks={}", model.tracks.len());
                model
            }
            Err(reason) => {
                println!("[m1] bytevc2 fallback failed: reason={reason}");
                info
            }
        }
    }

    fn fetch_compatible_model(
        &self,
        url: &str,
        original: &Value,
        video_id: &str,
    ) -> Result<VideoModelInfo, &'static str> {
        const LIMIT: usize = 2 * 1024 * 1024;
        let resp = self
            .compat_http
            .get(url)
            .header(reqwest::header::USER_AGENT, VIDEO_UA)
            .header(reqwest::header::REFERER, "https://novel.snssdk.com/")
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .map_err(|_| "request-failed")?;
        if resp.status().as_u16() != 200 {
            return Err("compatibility-rejected");
        }
        if let Some(len) = resp.content_length() {
            if len as usize > LIMIT {
                return Err("compatibility-limit");
            }
        }
        use std::io::Read;
        let mut buf = Vec::new();
        resp.take((LIMIT + 1) as u64)
            .read_to_end(&mut buf)
            .map_err(|_| "request-failed")?;
        if buf.len() > LIMIT {
            return Err("compatibility-limit");
        }
        if buf.is_empty() {
            return Err("compatibility-empty");
        }
        let root: Value = serde_json::from_slice(&buf).map_err(|_| "invalid-json")?;
        let decoded = codec::fallback_model_from_response(&root, original)?;
        parse::build_video_model(&decoded, video_id).map_err(|_| "invalid-compatible-model")
    }
}
