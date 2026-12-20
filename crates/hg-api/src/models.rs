//! 上游接口返回的业务模型（经过本地校验与裁剪，不保留无关的大字段）。

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchMode {
    /// 短剧（content_type_short_play）
    Short,
    /// 漫剧（content_type_dynamic_comic）
    Manju,
}

impl SearchMode {
    pub fn selected_items(self) -> &'static str {
        match self {
            SearchMode::Short => "content_type_short_play",
            SearchMode::Manju => "content_type_dynamic_comic",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchPage {
    pub items: Vec<SearchItem>,
    pub has_more: bool,
    pub next_offset: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchItem {
    pub series_id: String,
    pub title: String,
    pub cover: String,
    pub intro: String,
    pub actors: Vec<String>,
    pub tags: Vec<String>,
    pub episode_count: u32,
    pub hot_text: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LatestPage {
    pub items: Vec<SeriesItem>,
    pub has_more: bool,
    pub next_offset: u32,
    pub session_id: String,
}

/// 分类筛选面板的单个选项。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FilterOption {
    pub value: String,
    pub label: String,
}

/// 分类筛选面板的一行（一个筛选维度）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FilterRow {
    pub key: String,
    pub label: String,
    pub options: Vec<FilterOption>,
}

/// 分类筛选面板。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FilterPanel {
    pub rows: Vec<FilterRow>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SeriesItem {
    pub series_id: String,
    pub title: String,
    pub cover: String,
    pub intro: String,
    pub episode_count: u32,
    pub tags: Vec<String>,
    pub hot_text: String,
    pub copyright: String,
    pub score: String,
    pub play_count: u64,
    pub today: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RankPage {
    pub items: Vec<RankItem>,
    pub has_more: bool,
    pub next_offset: u32,
    pub session_id: String,
}

/// 榜单无限 feed 的单页结果：`session` 为本次请求使用的会话标识，翻下一页时原样传回。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RankFeedPage {
    pub items: Vec<RankItem>,
    pub has_more: bool,
    pub next_offset: u32,
    pub session: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RankItem {
    pub rank: u32,
    pub series_id: String,
    pub title: String,
    pub cover: String,
    pub intro: String,
    pub episode_count: u32,
    pub score: String,
    pub play_count: u64,
    pub hot_text: String,
    pub copyright: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EpisodeDetail {
    pub meta: SeriesMeta,
    pub episodes: Vec<EpisodeItem>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SeriesMeta {
    pub series_id: String,
    pub title: String,
    pub intro: String,
    pub episode_count: u32,
    pub status: String,
    pub play_count: u64,
    pub followed_count: u64,
    pub create_time: i64,
    pub cover: String,
    pub tags: Vec<String>,
    pub actors: Vec<Actor>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Actor {
    pub name: String,
    pub role: String,
    pub actor_id: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EpisodeItem {
    pub index: u32,
    pub vid: String,
    pub title: String,
    pub duration: u32,
    pub cover: String,
    pub comment_count: u64,
    pub digged_count: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoModelInfo {
    pub video_id: String,
    pub duration: f64,
    pub tracks: Vec<VideoTrack>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoTrack {
    pub main_url: String,
    pub backup_url: String,
    pub definition: String,
    pub quality: String,
    pub vtype: String,
    pub width: u32,
    pub height: u32,
    pub size: u64,
    pub bitrate: u64,
    pub codec_type: String,
    pub file_hash: String,
    pub encrypt: bool,
    pub kid: String,
    pub spade_a: String,
}
