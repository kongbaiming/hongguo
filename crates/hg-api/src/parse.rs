//! 上游 JSON 响应解析（字段容错，与既有桌面协议保持一致的校验口径）。

use crate::models::*;
use crate::ApiError;
use base64::Engine as _;
use serde_json::Value;
use std::collections::HashMap;

fn field_text(v: &Value, key: &str) -> String {
    value_text(v.get(key))
}

pub(crate) fn value_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn field_u64(v: &Value, key: &str) -> u64 {
    value_u64(v.get(key))
}

fn value_u64(v: Option<&Value>) -> u64 {
    match v {
        Some(Value::Number(n)) => n
            .as_u64()
            .or_else(|| n.as_i64().filter(|x| *x >= 0).map(|x| x as u64))
            .or_else(|| n.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

fn field_i64(v: &Value, key: &str) -> i64 {
    match v.get(key) {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_u64().map(|x| x as i64)).unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn field_bool(v: &Value, key: &str) -> bool {
    match v.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64() == Some(1),
        _ => false,
    }
}

fn value_truthy(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().map(|x| x != 0).unwrap_or(true),
        Some(Value::String(s)) => !s.is_empty() && s != "0",
        _ => false,
    }
}

pub fn valid_series_id(s: &str) -> bool {
    (8..=24).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()) && !s.starts_with('0')
}

pub fn valid_video_id(s: &str) -> bool {
    valid_series_id(s)
}

fn ensure_code_zero(root: &Value, context: &'static str) -> Result<(), ApiError> {
    let ok = match root.get("code") {
        Some(Value::Number(n)) => n.as_i64() == Some(0),
        Some(Value::String(s)) => s == "0",
        _ => false,
    };
    if ok {
        return Ok(());
    }
    let code = root
        .get("code")
        .and_then(Value::as_i64)
        .or_else(|| root.get("code").and_then(Value::as_str).and_then(|s| s.parse().ok()))
        .unwrap_or(-1);
    let message = field_text(root, "message");
    Err(ApiError::Upstream { context, code, message })
}

fn protocol(context: &'static str, detail: impl Into<String>) -> ApiError {
    ApiError::Protocol { context, detail: detail.into() }
}

/// 从 `category_schema`（JSON 数组字符串）或 `category_list` 提取分类名称。
fn tags_from_detail(detail: &Value) -> Vec<String> {
    fn push_tag(tags: &mut Vec<String>, name: &str) {
        let name = name.trim();
        if name.is_empty() || name.len() > 60 || tags.len() >= 8 || tags.iter().any(|t| t == name) {
            return;
        }
        tags.push(name.to_string());
    }
    let mut tags: Vec<String> = Vec::new();
    if let Some(list) = detail.get("category_list").and_then(Value::as_array) {
        for item in list {
            match item {
                Value::String(s) => push_tag(&mut tags, s),
                Value::Object(_) => push_tag(&mut tags, &field_text(item, "name")),
                _ => {}
            }
        }
    }
    if tags.is_empty() {
        for name in parse_category_schema(&field_text(detail, "category_schema")) {
            push_tag(&mut tags, &name);
        }
    }
    tags
}

fn parse_category_schema(schema: &str) -> Vec<String> {
    if schema.is_empty() {
        return Vec::new();
    }
    if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(schema) {
        return items.iter().filter_map(|it| it.get("name").and_then(Value::as_str).map(String::from)).collect();
    }
    // 容错：schema 被截断/转义时手工扫描 "name":"..."
    let mut out = Vec::new();
    let mut rest = schema;
    while let Some(i) = rest.find("\"name\":\"") {
        rest = &rest[i + 8..];
        if let Some(end) = rest.find('"') {
            out.push(rest[..end].to_string());
            rest = &rest[end..];
        } else {
            break;
        }
    }
    out
}

// ============================== 搜索 ==============================

pub fn parse_search(root: &Value, offset: u32) -> Result<SearchPage, ApiError> {
    ensure_code_zero(root, "search")?;
    let tabs = root
        .get("search_tabs")
        .and_then(Value::as_array)
        .ok_or_else(|| protocol("search", "缺少 search_tabs"))?;
    let tab = tabs
        .iter()
        .find(|t| t.get("tab_type").and_then(Value::as_i64) == Some(11))
        .ok_or_else(|| protocol("search", "缺少综合 tab（tab_type=11）"))?;
    let rows = tab.get("data").and_then(Value::as_array).cloned().unwrap_or_default();
    let has_more = value_truthy(tab.get("has_more"));
    let next_offset = tab
        .get("next_offset")
        .and_then(Value::as_u64)
        .map(|v| v as u32)
        .unwrap_or(offset);
    if has_more && !(offset < next_offset && next_offset <= 50_000) {
        return Err(protocol("search", format!("next_offset 异常: {next_offset}")));
    }

    let mut found: Vec<SearchItem> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let add = |sid_raw: String, detail: &Value, found: &mut Vec<SearchItem>, index: &mut HashMap<String, usize>| {
        let sid = sid_raw.trim().to_string();
        if !valid_series_id(&sid) {
            return;
        }
        let title = field_text(detail, "series_title");
        let title = title.trim();
        if title.is_empty() || title.chars().count() > 300 {
            return;
        }
        let cover = field_text(detail, "series_cover");
        let cover = if cover.len() <= 8192 { cover } else { String::new() };
        let intro: String = field_text(detail, "series_intro").chars().take(4000).collect();
        let mut actors: Vec<String> = Vec::new();
        if let Some(list) = detail.get("celebrities").and_then(Value::as_array) {
            for c in list {
                let name = {
                    let n = field_text(c, "nickname");
                    if n.trim().is_empty() { field_text(c, "name") } else { n }
                };
                let name = name.trim().to_string();
                if !name.is_empty() && name.len() <= 80 && !actors.contains(&name) && actors.len() < 20 {
                    actors.push(name);
                }
            }
        }
        let tags = tags_from_detail(detail);
        let episode_count = field_u64(detail, "episode_cnt").min(100_000) as u32;
        let mut hot_text = String::new();
        if let Some(heat) = detail.get("hot_score_data").and_then(|h| h.get("text")).and_then(Value::as_str) {
            hot_text = heat.trim().chars().take(100).collect();
        }
        if hot_text.is_empty() {
            hot_text = field_text(detail, "hot_text").trim().chars().take(100).collect();
        }
        if let Some(&i) = index.get(&sid) {
            // 同一部剧重复出现时保留已有的描述字段，不覆盖成空值
            let prev = &mut found[i];
            if prev.cover.is_empty() { prev.cover = cover; }
            if prev.intro.is_empty() { prev.intro = intro; }
            if prev.actors.is_empty() { prev.actors = actors; }
            if prev.tags.is_empty() { prev.tags = tags; }
            if prev.episode_count == 0 { prev.episode_count = episode_count; }
            if prev.hot_text.is_empty() { prev.hot_text = hot_text; }
            return;
        }
        if found.len() >= 100 {
            return;
        }
        index.insert(sid.clone(), found.len());
        found.push(SearchItem {
            series_id: sid,
            title: title.to_string(),
            cover,
            intro,
            actors,
            tags,
            episode_count,
            hot_text,
        });
    };

    for row in &rows {
        let videos: Vec<&Value> = match row.get("video_data") {
            Some(Value::Array(items)) => items.iter().collect(),
            Some(v @ Value::Object(_)) => vec![v],
            _ => continue,
        };
        for video in videos.into_iter().take(100) {
            let Some(detail) = video.get("video_detail").filter(|d| d.is_object()) else {
                continue;
            };
            let sid = {
                let a = value_text(video.get("series_id"));
                if valid_series_id(&a) {
                    a
                } else {
                    let b = field_text(detail, "series_id_str");
                    if valid_series_id(&b) {
                        b
                    } else {
                        let c = value_text(video.get("book_id"));
                        if valid_series_id(&c) { c } else { field_text(detail, "series_id") }
                    }
                }
            };
            add(sid, detail, &mut found, &mut index);
            if let Some(cards) = detail.get("video_detail_list").and_then(Value::as_array) {
                for card in cards.iter().take(100) {
                    if !card.is_object() {
                        continue;
                    }
                    let csid = {
                        let a = field_text(card, "series_id_str");
                        if valid_series_id(&a) { a } else { value_text(card.get("series_id")) }
                    };
                    add(csid, card, &mut found, &mut index);
                }
            }
        }
    }
    if has_more && found.is_empty() {
        return Err(protocol("search", "续页返回空结果"));
    }
    Ok(SearchPage { items: found, has_more, next_offset: if has_more { next_offset } else { offset } })
}

// ============================== 选集 / 详情 ==============================

fn find_video_data<'a>(root: &'a Value, series_id: &str) -> Option<&'a Value> {
    let data = root.get("data")?;
    if let Some(obj) = data.as_object() {
        if let Some(vd) = obj.get(series_id).and_then(|e| e.get("video_data")).filter(|v| v.is_object()) {
            return Some(vd);
        }
        if let Some(vd) = obj.values().find_map(|e| e.get("video_data")).filter(|v| v.is_object()) {
            return Some(vd);
        }
    }
    data.get("video_data").filter(|v| v.is_object())
}

fn video_data_series_id(vd: &Value) -> String {
    let s = field_text(vd, "series_id_str");
    if !s.is_empty() { s } else { value_text(vd.get("series_id")) }
}

fn parse_meta(vd: &Value, series_id: &str) -> SeriesMeta {
    let title = {
        let t = field_text(vd, "series_title");
        if t.trim().is_empty() { series_id.to_string() } else { t.trim().to_string() }
    };
    let intro = field_text(vd, "series_intro");
    let episode_count = field_u64(vd, "episode_cnt");
    let status = if field_i64(vd, "series_status") == 1 { "完结" } else { "连载中" };
    let cover = {
        let c = field_text(vd, "series_cover");
        if c.is_empty() {
            vd.get("video_list")
                .and_then(Value::as_array)
                .and_then(|l| {
                    l.iter()
                        .find_map(|e| {
                            let v = field_text(e, "episode_cover");
                            if v.is_empty() { Some(field_text(e, "cover")).filter(|s| !s.is_empty()) } else { Some(v) }
                        })
                })
                .unwrap_or_default()
        } else {
            c
        }
    };
    let mut actors: Vec<Actor> = Vec::new();
    if let Some(list) = vd.get("celebrities").and_then(Value::as_array) {
        for c in list.iter().take(100) {
            let name = field_text(c, "nickname");
            let name = name.trim();
            if name.is_empty() || name.chars().count() > 80 {
                continue;
            }
            let role = field_text(c, "role_name");
            let actor_id = field_text(c, "celebrity_id");
            let actor_id = if valid_series_id(&actor_id) { actor_id } else { String::new() };
            let role = if role.chars().count() > 100 { String::new() } else { role.trim().to_string() };
            actors.push(Actor { name: name.to_string(), role, actor_id });
            if actors.len() == 20 {
                break;
            }
        }
    }
    SeriesMeta {
        series_id: series_id.to_string(),
        title,
        intro,
        episode_count: episode_count as u32,
        status: status.to_string(),
        play_count: field_u64(vd, "series_play_cnt"),
        followed_count: field_u64(vd, "followed_cnt"),
        create_time: field_i64(vd, "create_time"),
        cover,
        tags: tags_from_detail(vd),
        actors,
    }
}

pub fn parse_episodes(root: &Value, series_id: &str) -> Result<EpisodeDetail, ApiError> {
    ensure_code_zero(root, "episodes")?;
    let vd = find_video_data(root, series_id).ok_or_else(|| protocol("episodes", "响应缺少 video_data"))?;
    let found_sid = video_data_series_id(vd);
    if found_sid != series_id {
        return Err(protocol("episodes", format!("series_id 不匹配: 请求 {series_id}，返回 {found_sid}")));
    }
    let mut episodes: Vec<EpisodeItem> = Vec::new();
    let mut seen_index = std::collections::HashSet::new();
    if let Some(list) = vd.get("video_list").and_then(Value::as_array) {
        for row in list {
            if !row.is_object() {
                continue;
            }
            let index = field_u64(row, "vid_index");
            let vid = field_text(row, "vid");
            if !(1..=100_000).contains(&index) || !valid_video_id(&vid) {
                continue;
            }
            if !seen_index.insert(index) {
                return Err(protocol("episodes", format!("重复的集号: {index}")));
            }
            let cover = {
                let c = field_text(row, "episode_cover");
                if c.is_empty() { field_text(row, "cover") } else { c }
            };
            let title: String = field_text(row, "title").chars().take(30).collect();
            episodes.push(EpisodeItem {
                index: index as u32,
                vid,
                title,
                duration: field_u64(row, "duration") as u32,
                cover,
                comment_count: field_u64(row, "comment_count"),
                digged_count: field_u64(row, "digged_count"),
            });
        }
    }
    if episodes.is_empty() {
        return Err(protocol("episodes", "选集列表为空"));
    }
    episodes.sort_by_key(|e| e.index);
    let meta = parse_meta(vd, series_id);
    Ok(EpisodeDetail { meta, episodes })
}

pub fn parse_video_detail(root: &Value, series_id: &str) -> Result<SeriesMeta, ApiError> {
    ensure_code_zero(root, "video_detail")?;
    let vd = find_video_data(root, series_id).ok_or_else(|| protocol("video_detail", "响应缺少 video_data"))?;
    let found_sid = video_data_series_id(vd);
    if found_sid != series_id {
        return Err(protocol("video_detail", format!("series_id 不匹配: 请求 {series_id}，返回 {found_sid}")));
    }
    let meta = parse_meta(vd, series_id);
    if meta.title.is_empty() || meta.title.chars().count() > 300 || meta.episode_count == 0 {
        return Err(protocol("video_detail", "剧集元数据不完整"));
    }
    Ok(meta)
}

// ============================== 最新上架 ==============================

/// 分类筛选面板可识别的维度（`genre` 由剧场 Tab 控制，不进入面板）。
const FILTER_KEYS: [&str; 8] = [
    "category_dim_epoch",
    "online_time",
    "gender",
    "category_dim_role",
    "genre",
    "creation_status",
    "sort",
    "category_dim_theme",
];

pub fn parse_selector_panel(root: &Value) -> Result<FilterPanel, ApiError> {
    ensure_code_zero(root, "latest_panel")?;
    let data = root.get("data").ok_or_else(|| protocol("latest_panel", "缺少 data"))?;
    let rows = data
        .get("selector_rows")
        .and_then(Value::as_array)
        .ok_or_else(|| protocol("latest_panel", "缺少 selector_rows"))?;
    if rows.is_empty() || rows.len() > 30 {
        return Err(protocol("latest_panel", "筛选面板行数异常"));
    }
    let mut out: Vec<FilterRow> = Vec::new();
    let mut seen_keys = std::collections::HashSet::new();
    for row in rows {
        let key = row.get("type").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if !FILTER_KEYS.contains(&key) || key == "genre" {
            continue;
        }
        if !seen_keys.insert(key.to_string()) {
            return Err(protocol("latest_panel", "筛选维度重复"));
        }
        let label = row.get("row_name").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if label.is_empty() || label.chars().count() > 60 {
            return Err(protocol("latest_panel", "筛选维度名称异常"));
        }
        let options = row
            .get("items")
            .and_then(Value::as_array)
            .ok_or_else(|| protocol("latest_panel", "缺少筛选项"))?;
        if options.len() > 200 {
            return Err(protocol("latest_panel", "筛选项数量异常"));
        }
        let mut values: Vec<FilterOption> = Vec::new();
        let mut seen_values = std::collections::HashSet::new();
        for option in options {
            let value = match option.get("selector_item_id") {
                Some(Value::Number(n)) => n.to_string(),
                Some(Value::String(s)) => s.clone(),
                _ => continue,
            };
            if value.is_empty() || value.chars().count() > 100 || value.chars().any(|c| (c as u32) < 32) {
                continue;
            }
            let opt_label = option.get("show_name").and_then(Value::as_str).map(str::trim).unwrap_or("");
            if opt_label.is_empty() || opt_label.chars().count() > 60 {
                continue;
            }
            if !seen_values.insert(value.clone()) {
                continue;
            }
            values.push(FilterOption { value, label: opt_label.to_string() });
        }
        if !values.is_empty() {
            out.push(FilterRow { key: key.to_string(), label: label.to_string(), options: values });
        }
    }
    if out.is_empty() {
        return Err(protocol("latest_panel", "筛选面板为空"));
    }
    Ok(FilterPanel { rows: out })
}

pub fn parse_latest(root: &Value, offset: u32) -> Result<LatestPage, ApiError> {
    parse_latest_impl(root, offset, false)
}

/// 筛选结果允许为空列表（返回空态而非报错）。
pub fn parse_latest_lax(root: &Value, offset: u32) -> Result<LatestPage, ApiError> {
    parse_latest_impl(root, offset, true)
}

fn parse_latest_impl(root: &Value, offset: u32, allow_empty: bool) -> Result<LatestPage, ApiError> {
    ensure_code_zero(root, "latest")?;
    let data = root.get("data").ok_or_else(|| protocol("latest", "缺少 data"))?;
    let rows = data
        .get("video_data")
        .and_then(Value::as_array)
        .ok_or_else(|| protocol("latest", "缺少 video_data"))?;
    let has_more = value_truthy(data.get("has_more"));
    let next_offset = data.get("next_offset").and_then(Value::as_u64).map(|v| v as u32).unwrap_or(offset);
    let session_id = field_text(data, "session_id");
    let mut items: Vec<SeriesItem> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for row in rows.iter().take(100) {
        if field_bool(row, "disable_play") {
            continue;
        }
        let sid = value_text(row.get("series_id"));
        if !valid_series_id(&sid) || !seen.insert(sid.clone()) {
            continue;
        }
        let title = field_text(row, "title");
        let title = title.trim();
        if title.is_empty() || title.chars().count() > 300 {
            continue;
        }
        let episode_count = field_u64(row, "episode_cnt") as u32;
        if !(1..=100_000).contains(&episode_count) {
            continue;
        }
        let intro: String = field_text(row, "video_desc").chars().take(2000).collect();
        let mut tags = tags_from_detail(row);
        let mut today = false;
        if let Some(subs) = row.get("sub_title_list").and_then(Value::as_array) {
            for sub in subs {
                let text = field_text(sub, "content");
                let text = text.trim();
                if text == "今日上新" {
                    today = true;
                    continue;
                }
                if text.is_empty()
                    || text.ends_with('万')
                    || text.contains("播放")
                    || text
                        .strip_suffix('集')
                        .is_some_and(|head| !head.is_empty() && head.bytes().all(|b| b.is_ascii_digit()))
                {
                    continue;
                }
                if !tags.contains(&text.to_string()) && tags.len() < 8 && text.chars().count() <= 60 {
                    tags.push(text.to_string());
                }
            }
        }
        let hot_text = {
            let tag = row.get("tag_info").and_then(|t| t.get("text")).and_then(Value::as_str).unwrap_or("");
            if !tag.trim().is_empty() {
                tag.trim().chars().take(100).collect()
            } else if today {
                "今日上新".to_string()
            } else {
                String::new()
            }
        };
        items.push(SeriesItem {
            series_id: sid,
            title: title.to_string(),
            cover: field_text(row, "cover"),
            intro,
            episode_count,
            tags,
            hot_text,
            copyright: field_text(row, "copyright"),
            score: field_text(row, "score"),
            play_count: field_u64(row, "play_cnt"),
            today,
        });
        if items.len() >= 20 {
            break;
        }
    }
    if items.is_empty() && !allow_empty {
        return Err(protocol("latest", "最新上架返回空列表"));
    }
    Ok(LatestPage { items, has_more, next_offset: if has_more { next_offset } else { offset }, session_id })
}

// ============================== 榜单 ==============================

pub fn parse_rank_page(root: &Value, offset: u32, rank_base: u32) -> Result<RankPage, ApiError> {
    ensure_code_zero(root, "rank")?;
    let cv = root
        .get("data")
        .and_then(|d| d.get("cell_view"))
        .filter(|v| v.is_object())
        .ok_or_else(|| protocol("rank", "缺少 cell_view"))?;
    let rows = cv.get("cell_data").and_then(Value::as_array).cloned().unwrap_or_default();
    let has_more = value_truthy(cv.get("has_more"));
    let next_offset = cv.get("next_offset").and_then(Value::as_u64).map(|v| v as u32).unwrap_or(offset);
    let session_id = field_text(cv, "session_id");
    let mut items: Vec<RankItem> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for row in &rows {
        let videos: Vec<&Value> = match row.get("video_data") {
            Some(Value::Array(list)) => list.iter().collect(),
            Some(v @ Value::Object(_)) => vec![v],
            _ => continue,
        };
        for v in videos {
            let sid = {
                let a = value_text(v.get("series_id"));
                if valid_series_id(&a) { a } else { value_text(v.get("book_id")) }
            };
            if !valid_series_id(&sid) || !seen.insert(sid.clone()) {
                continue;
            }
            let title = field_text(v, "title");
            let title = title.trim();
            if title.is_empty() {
                continue;
            }
            items.push(RankItem {
                rank: rank_base + items.len() as u32 + 1,
                series_id: sid,
                title: title.to_string(),
                cover: field_text(v, "cover"),
                intro: field_text(v, "video_desc").chars().take(50).collect(),
                episode_count: field_u64(v, "episode_cnt") as u32,
                score: field_text(v, "score"),
                play_count: field_u64(v, "play_cnt"),
                hot_text: field_text(v, "rec_text"),
                copyright: field_text(v, "copyright"),
            });
        }
    }
    Ok(RankPage { items, has_more, next_offset, session_id })
}

// ============================== 播放模型 ==============================

fn normalize_media_url(value: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        return String::new();
    }
    let decoded;
    let url = if value.starts_with("https://") || value.starts_with("http://") {
        value
    } else {
        match base64::engine::general_purpose::STANDARD.decode(value) {
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(s) => {
                    decoded = s;
                    decoded.as_str()
                }
                Err(_) => return String::new(),
            },
            Err(_) => return String::new(),
        }
    };
    if (url.starts_with("https://") && url.len() > 8) || (url.starts_with("http://") && url.len() > 7) {
        url.to_string()
    } else {
        String::new()
    }
}

fn nested<'a>(track: &'a Value, container: &str, key: &str) -> Option<&'a Value> {
    track.get(container).and_then(|c| c.get(key)).filter(|v| !v.is_null())
}

fn track_str(track: &Value, container: &str, key: &str) -> String {
    nested(track, container, key)
        .map(|v| value_text(Some(v)))
        .or_else(|| track.get(key).map(|v| value_text(Some(v))))
        .unwrap_or_default()
}

fn track_u64(track: &Value, container: &str, key: &str) -> u64 {
    nested(track, container, key)
        .map(|v| value_u64(Some(v)))
        .or_else(|| track.get(key).map(|v| value_u64(Some(v))))
        .unwrap_or(0)
}

pub(crate) fn build_video_model(model: &Value, fallback_vid: &str) -> Result<VideoModelInfo, ApiError> {
    let raw_tracks: Vec<&Value> = match model.get("video_list") {
        Some(Value::Array(list)) => list.iter().collect(),
        Some(Value::Object(map)) => map.values().collect(),
        _ => Vec::new(),
    };
    let mut tracks: Vec<VideoTrack> = Vec::new();
    for t in raw_tracks {
        if !t.is_object() {
            return Err(protocol("video_model", "video_list 含非对象轨道"));
        }
        let main_url = normalize_media_url(&field_text(t, "main_url"));
        let backup_url = normalize_media_url(&field_text(t, "backup_url"));
        let encrypt = match nested(t, "encrypt_info", "encrypt").or_else(|| t.get("encrypt")) {
            Some(Value::Bool(b)) => *b,
            Some(Value::Number(n)) => n.as_i64() == Some(1),
            _ => false,
        };
        let track = VideoTrack {
            main_url,
            backup_url,
            definition: track_str(t, "video_meta", "definition"),
            quality: track_str(t, "video_meta", "quality"),
            vtype: track_str(t, "video_meta", "vtype"),
            width: track_u64(t, "video_meta", "vwidth") as u32,
            height: track_u64(t, "video_meta", "vheight") as u32,
            size: track_u64(t, "video_meta", "size"),
            bitrate: track_u64(t, "video_meta", "bitrate"),
            codec_type: track_str(t, "video_meta", "codec_type"),
            file_hash: {
                let h = track_str(t, "video_meta", "file_hash");
                if h.is_empty() { track_str(t, "encrypt_info", "file_hash") } else { h }
            },
            encrypt,
            kid: track_str(t, "encrypt_info", "kid"),
            spade_a: track_str(t, "encrypt_info", "spade_a"),
        };
        tracks.push(track);
    }
    let video_id = {
        let v = field_text(model, "video_id");
        if v.is_empty() { fallback_vid.to_string() } else { v }
    };
    let duration = model.get("video_duration").and_then(Value::as_f64).unwrap_or(0.0);
    Ok(VideoModelInfo { video_id, duration, tracks })
}

pub fn parse_video_model(root: &Value, video_id: &str) -> Result<(VideoModelInfo, Value), ApiError> {
    ensure_code_zero(root, "video_model")?;
    let data = root.get("data").ok_or_else(|| protocol("video_model", "缺少 data"))?;
    let model: Value = match data.get("video_model") {
        Some(Value::String(s)) => serde_json::from_str(s).map_err(|e| protocol("video_model", format!("video_model JSON 无效: {e}")))?,
        Some(v @ Value::Object(_)) => v.clone(),
        _ => return Err(protocol("video_model", "缺少 video_model")),
    };
    let info = build_video_model(&model, video_id)?;
    if info.tracks.is_empty() {
        return Err(protocol("video_model", "video_list 为空"));
    }
    Ok((info, model))
}

pub fn parse_video_model_tab(root: &Value, video_id: &str) -> Result<(VideoModelInfo, Value), ApiError> {
    ensure_code_zero(root, "video_tab")?;
    let data = root.get("data").ok_or_else(|| protocol("video_tab", "缺少 data"))?;
    let entry = data
        .get("video_model_data")
        .and_then(|m| m.get(video_id))
        .or_else(|| data.get(video_id));
    let model_val = entry
        .and_then(|e| e.get("video_model"))
        .or_else(|| data.get("video_model"));
    let model: Value = match model_val {
        Some(Value::String(s)) => serde_json::from_str(s).map_err(|e| protocol("video_tab", format!("video_model JSON 无效: {e}")))?,
        Some(v @ Value::Object(_)) => v.clone(),
        _ => return Err(protocol("video_tab", "缺少 video_model")),
    };
    let info = build_video_model(&model, video_id)?;
    if info.tracks.is_empty() {
        return Err(protocol("video_tab", "video_list 为空"));
    }
    Ok((info, model))
}
