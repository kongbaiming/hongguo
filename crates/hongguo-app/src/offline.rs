//! 离线缓存库：独立下载线程（`hg-dl`）负责逐集获取播放模型、下载密文、解密/拷贝到明文缓存，
//! 维护 `offline.json` 与实时队列快照；UI 线程只通过通道命令与快照事件交互。
//!
//! 复用 M2 的媒体链路：密文写入 `media-tmp\<key>.enc` → `hg_media::decrypt_file` / `copy_plain`
//! 输出 `media\<key>.mp4`；离线播放直接打开该明文文件，无需网络。

use crate::app_state::{quality_label, Ev};
use hg_api::{Upstream, VideoTrack};
use hg_store::Store;
use serde::{Deserialize, Serialize};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const OFFLINE_FILE: &str = "offline.json";
pub const QUEUE_FILE: &str = "offline-queue.json";
pub const MEDIA_SUBDIR: &str = "media";
pub const MEDIA_TMP_SUBDIR: &str = "media-tmp";

/// 一条已完成的离线缓存记录（持久化到 `offline.json`）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct OfflineItem {
    pub series_id: String,
    pub series_title: String,
    #[serde(default)]
    pub cover: String,
    pub episode_index: u32,
    #[serde(default)]
    pub episode_count: u32,
    #[serde(default)]
    pub episode_title: String,
    pub video_id: String,
    #[serde(default)]
    pub quality: String,
    pub height: u32,
    pub file: String,
    pub size_bytes: u64,
    #[serde(default)]
    pub duration_secs: f64,
    #[serde(default)]
    pub created_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub enum DlState {
    Queued,
    Running,
    Failed(String),
}

/// 下载队列持久化记录（`offline-queue.json`；`failed` 为空表示待下载/中断待续传）。
#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedTask {
    pub series_id: String,
    #[serde(default)]
    pub series_title: String,
    #[serde(default)]
    pub cover: String,
    pub episode_index: u32,
    #[serde(default)]
    pub episode_count: u32,
    #[serde(default)]
    pub episode_title: String,
    pub video_id: String,
    #[serde(default)]
    pub failed: Option<String>,
}

/// 下载队列中的任务快照（队列持久化到 `offline-queue.json`，重启后恢复未完成任务）。
#[derive(Clone, Debug)]
pub struct DlTask {
    pub series_id: String,
    pub series_title: String,
    pub cover: String,
    pub episode_index: u32,
    pub episode_count: u32,
    pub episode_title: String,
    pub video_id: String,
    pub state: DlState,
    pub downloaded: u64,
    pub total_bytes: u64,
}

impl DlTask {
    /// 当前任务自身的下载进度 0..=1。
    pub fn percent(&self) -> f32 {
        if self.state == DlState::Running && self.total_bytes > 0 {
            (self.downloaded as f32 / self.total_bytes as f32).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct OfflineSnapshot {
    pub rev: u64,
    pub items: Vec<OfflineItem>,
    pub tasks: Vec<DlTask>,
}

#[derive(Clone, Debug)]
pub struct OfflineEpisode {
    pub index: u32,
    pub title: String,
    pub vid: String,
}

#[derive(Clone, Debug)]
pub enum DlCmd {
    Enqueue {
        series_id: String,
        series_title: String,
        cover: String,
        episode_count: u32,
        episodes: Vec<OfflineEpisode>,
    },
    RemoveEpisode {
        series_id: String,
        episode_index: u32,
    },
    RemoveSeries {
        series_id: String,
    },
    RetryFailed {
        series_id: String,
    },
    ClearAll,
}

/// 启动离线下载线程，返回命令发送端。
pub fn spawn(store: Store, tx_ev: Sender<Ev>) -> Sender<DlCmd> {
    let (tx_cmd, rx_cmd) = mpsc::channel::<DlCmd>();
    if let Err(e) = std::thread::Builder::new()
        .name("hg-dl".into())
        .spawn(move || dl_loop(store, rx_cmd, tx_ev))
    {
        eprintln!("[m3] 启动离线下载线程失败: {e}");
    }
    tx_cmd
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

struct DlWorker {
    store: Store,
    tx: Sender<Ev>,
    upstream: Option<Upstream>,
    upstream_err: Option<String>,
    items: Vec<OfflineItem>,
    tasks: Vec<DlTask>,
    rev: u64,
    last_emit: Instant,
    shutdown: bool,
}

impl DlWorker {
    fn new(store: Store, tx: Sender<Ev>) -> Self {
        Self {
            store,
            tx,
            upstream: None,
            upstream_err: None,
            items: Vec::new(),
            tasks: Vec::new(),
            rev: 0,
            last_emit: Instant::now(),
            shutdown: false,
        }
    }

    fn media_path(&self, file: &str) -> Option<std::path::PathBuf> {
        if file.is_empty() || file.contains('/') || file.contains('\\') || file.contains("..") {
            return None;
        }
        Some(self.store.root().join(MEDIA_SUBDIR).join(file))
    }

    fn load_items(&mut self) {
        let raw: Vec<OfflineItem> = self
            .store
            .read_json::<Vec<OfflineItem>>(OFFLINE_FILE)
            .ok()
            .flatten()
            .unwrap_or_default();
        let before = raw.len();
        let mut valid: Vec<OfflineItem> = Vec::new();
        for it in raw {
            if it.series_id.trim().is_empty() || it.episode_index == 0 || it.video_id.trim().is_empty() {
                continue;
            }
            if valid
                .iter()
                .any(|v| v.series_id == it.series_id && v.episode_index == it.episode_index)
            {
                continue;
            }
            let Some(path) = self.media_path(&it.file) else { continue };
            let ok = std::fs::metadata(&path).map(|m| m.len() > 1024).unwrap_or(false);
            if !ok {
                continue;
            }
            valid.push(it);
        }
        let changed = valid.len() != before;
        self.items = valid;
        if changed {
            self.save_items();
        }
        println!("[m3] offline library loaded: items={}", self.items.len());
    }

    fn save_items(&self) {
        if let Err(e) = self.store.write_json(OFFLINE_FILE, &self.items) {
            eprintln!("[m3] 保存 offline.json 失败: {e}");
        }
    }

    /// 恢复上次退出时的下载队列：已缓存的集跳过，运行中/排队中的任务回到排队，
    /// 失败任务保留失败信息供界面重试。
    fn load_queue(&mut self) {
        let raw: Vec<PersistedTask> = self
            .store
            .read_json::<Vec<PersistedTask>>(QUEUE_FILE)
            .ok()
            .flatten()
            .unwrap_or_default();
        let mut restored = 0usize;
        for p in raw {
            if p.series_id.trim().is_empty() || p.episode_index == 0 || p.video_id.trim().is_empty() {
                continue;
            }
            if self
                .items
                .iter()
                .any(|it| it.series_id == p.series_id && it.episode_index == p.episode_index)
            {
                continue;
            }
            if self
                .tasks
                .iter()
                .any(|t| t.series_id == p.series_id && t.episode_index == p.episode_index)
            {
                continue;
            }
            let state = match p.failed {
                Some(msg) if !msg.trim().is_empty() => DlState::Failed(msg),
                _ => DlState::Queued,
            };
            self.tasks.push(DlTask {
                series_id: p.series_id,
                series_title: p.series_title,
                cover: p.cover,
                episode_index: p.episode_index,
                episode_count: p.episode_count,
                episode_title: p.episode_title,
                video_id: p.video_id,
                state,
                downloaded: 0,
                total_bytes: 0,
            });
            restored += 1;
        }
        if restored > 0 {
            println!("[m3] offline queue restored: tasks={restored}");
            self.save_queue();
        }
    }

    fn save_queue(&self) {
        let rows: Vec<PersistedTask> = self
            .tasks
            .iter()
            .map(|t| PersistedTask {
                series_id: t.series_id.clone(),
                series_title: t.series_title.clone(),
                cover: t.cover.clone(),
                episode_index: t.episode_index,
                episode_count: t.episode_count,
                episode_title: t.episode_title.clone(),
                video_id: t.video_id.clone(),
                failed: match &t.state {
                    DlState::Failed(msg) => Some(msg.clone()),
                    DlState::Queued | DlState::Running => None,
                },
            })
            .collect();
        if let Err(e) = self.store.write_json(QUEUE_FILE, &rows) {
            eprintln!("[m3] 保存 offline-queue.json 失败: {e}");
        }
    }

    fn emit(&mut self, force: bool) {
        if !force && self.last_emit.elapsed() < Duration::from_millis(110) {
            return;
        }
        self.rev += 1;
        self.last_emit = Instant::now();
        let snap = OfflineSnapshot {
            rev: self.rev,
            items: self.items.clone(),
            tasks: self.tasks.clone(),
        };
        if self.tx.send(Ev::Offline(snap)).is_err() {
            self.shutdown = true;
        }
    }

    fn ensure_upstream(&mut self) -> Result<&Upstream, String> {
        if self.upstream.is_none() && self.upstream_err.is_none() {
            match Upstream::open(self.store.clone()) {
                Ok(up) => self.upstream = Some(up),
                Err(e) => self.upstream_err = Some(format!("初始化上游失败：{e}")),
            }
        }
        if let Some(up) = self.upstream.as_ref() {
            Ok(up)
        } else {
            Err(self.upstream_err.clone().unwrap_or_else(|| "上游不可用".into()))
        }
    }

    fn delete_file(&self, file: &str) {
        if let Some(path) = self.media_path(file) {
            let _ = std::fs::remove_file(path);
        }
    }

    fn remove_task(&mut self, series_id: &str, episode_index: u32) -> bool {
        let before = self.tasks.len();
        self.tasks
            .retain(|t| !(t.series_id == series_id && t.episode_index == episode_index));
        self.tasks.len() != before
    }

    fn handle_cmd(&mut self, cmd: DlCmd) {
        if self.shutdown {
            return;
        }
        match cmd {
            DlCmd::Enqueue { series_id, series_title, cover, episode_count, episodes } => {
                let mut added = 0usize;
                for ep in episodes {
                    if ep.vid.trim().is_empty() || ep.index == 0 {
                        continue;
                    }
                    let cached = self
                        .items
                        .iter()
                        .any(|it| it.series_id == series_id && it.episode_index == ep.index);
                    if cached {
                        continue;
                    }
                    if let Some(pos) = self
                        .tasks
                        .iter()
                        .position(|t| t.series_id == series_id && t.episode_index == ep.index)
                    {
                        if !matches!(self.tasks[pos].state, DlState::Failed(_)) {
                            continue;
                        }
                        // 失败任务重新入队前移除旧记录
                        self.tasks.remove(pos);
                    }
                    self.tasks.push(DlTask {
                        series_id: series_id.clone(),
                        series_title: series_title.clone(),
                        cover: cover.clone(),
                        episode_index: ep.index,
                        episode_count,
                        episode_title: ep.title,
                        video_id: ep.vid,
                        state: DlState::Queued,
                        downloaded: 0,
                        total_bytes: 0,
                    });
                    added += 1;
                }
                if added > 0 {
                    self.save_queue();
                    println!(
                        "[m3] offline enqueue: series={series_id} added={added} queued_total={}",
                        self.tasks.len()
                    );
                    self.emit(true);
                }
            }
            DlCmd::RemoveEpisode { series_id, episode_index } => {
                self.remove_episode_impl(&series_id, episode_index);
            }
            DlCmd::RemoveSeries { series_id } => {
                let task_before = self.tasks.len();
                self.tasks.retain(|t| t.series_id != series_id);
                let mut files: Vec<String> = Vec::new();
                let item_before = self.items.len();
                self.items.retain(|it| {
                    if it.series_id == series_id {
                        files.push(it.file.clone());
                        false
                    } else {
                        true
                    }
                });
                let changed = self.tasks.len() != task_before || self.items.len() != item_before;
                if changed {
                    for f in &files {
                        let still_used = self.items.iter().any(|it| it.file == *f);
                        if !still_used {
                            self.delete_file(f);
                        }
                    }
                    self.save_items();
                    self.save_queue();
                    println!(
                        "[m3] offline remove-series: series={series_id} items={} tasks={}",
                        item_before - self.items.len(),
                        task_before - self.tasks.len()
                    );
                    self.emit(true);
                }
            }
            DlCmd::RetryFailed { series_id } => {
                let mut retried = 0usize;
                for t in self.tasks.iter_mut() {
                    if t.series_id == series_id && matches!(t.state, DlState::Failed(_)) {
                        t.state = DlState::Queued;
                        t.downloaded = 0;
                        t.total_bytes = 0;
                        retried += 1;
                    }
                }
                if retried > 0 {
                    self.save_queue();
                    println!("[m3] offline retry failed: series={series_id} tasks={retried}");
                    self.emit(true);
                }
            }
            DlCmd::ClearAll => {
                let item_count = self.items.len();
                let task_count = self.tasks.len();
                let files: Vec<String> = self.items.iter().map(|it| it.file.clone()).collect();
                self.items.clear();
                self.tasks.clear();
                for f in &files {
                    self.delete_file(f);
                }
                if item_count > 0 || task_count > 0 {
                    self.save_items();
                    self.save_queue();
                    println!("[m3] offline cleared: items={item_count} tasks={task_count}");
                    self.emit(true);
                }
            }
        }
    }

    /// 处理一条需要删除条目的命令：先收集文件、再移除记录、删除文件并保存。
    fn remove_episode_impl(&mut self, series_id: &str, episode_index: u32) {
        let mut files: Vec<String> = Vec::new();
        self.items.retain(|it| {
            if it.series_id == series_id && it.episode_index == episode_index {
                files.push(it.file.clone());
                false
            } else {
                true
            }
        });
        let task_removed = self.remove_task(series_id, episode_index);
        let changed = !files.is_empty() || task_removed;
        if changed {
            for f in &files {
                let still_used = self.items.iter().any(|it| it.file == *f);
                if !still_used {
                    self.delete_file(f);
                }
            }
            self.save_items();
            self.save_queue();
            println!(
                "[m3] offline remove-episode: series={series_id} ep={episode_index} items={} task={task_removed}",
                files.len()
            );
            self.emit(true);
        }
    }
}

fn pick_track(tracks: &[VideoTrack]) -> Option<&VideoTrack> {
    tracks
        .iter()
        .filter(|t| !t.main_url.trim().is_empty())
        .filter(|t| !t.encrypt || !t.spade_a.trim().is_empty())
        .filter(|t| {
            let c = t.codec_type.trim().to_ascii_lowercase();
            c != "bytevc2" && c != "bvc2"
        })
        .max_by_key(|t| t.height)
}

fn dl_loop(store: Store, rx: Receiver<DlCmd>, tx: Sender<Ev>) {
    let mut w = DlWorker::new(store, tx);
    w.load_items();
    w.load_queue();
    w.emit(true);
    loop {
        loop {
            match rx.try_recv() {
                Ok(cmd) => w.handle_cmd(cmd),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    w.shutdown = true;
                    break;
                }
            }
        }
        if w.shutdown {
            break;
        }
        if let Some(idx) = w.tasks.iter().position(|t| t.state == DlState::Queued) {
            w.tasks[idx].state = DlState::Running;
            let (sid, ep) = (w.tasks[idx].series_id.clone(), w.tasks[idx].episode_index);
            w.emit(true);
            println!("[m3] offline start: series={sid} ep={ep}");
            run_job(&mut w, &rx, idx);
            continue;
        }
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(cmd) => w.handle_cmd(cmd),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn set_task_failed(w: &mut DlWorker, series_id: &str, episode_index: u32, msg: String) {
    if let Some(t) = w
        .tasks
        .iter_mut()
        .find(|t| t.series_id == series_id && t.episode_index == episode_index)
    {
        t.state = DlState::Failed(msg);
        t.downloaded = 0;
        t.total_bytes = 0;
    }
    w.save_queue();
}

fn run_job(w: &mut DlWorker, rx: &Receiver<DlCmd>, idx: usize) {
    let (series_id, episode_index, video_id) = {
        let Some(t) = w.tasks.get(idx) else { return };
        (t.series_id.clone(), t.episode_index.clone(), t.video_id.clone())
    };
    let episode_index = episode_index;
    let label = format!("series={series_id} ep={episode_index}");

    // 1) 取播放模型并选择最高清晰度轨道
    let model = match w.ensure_upstream() {
        Ok(up) => up.video_model(&video_id),
        Err(e) => Err(hg_api::ApiError::Registration(e)),
    };
    let model = match model {
        Ok(m) => m,
        Err(e) => {
            let msg = format!("获取播放地址失败：{e}");
            eprintln!("[m3] offline failed: {label} err={msg}");
            set_task_failed(w, &series_id, episode_index, msg);
            w.emit(true);
            return;
        }
    };
    let Some(track) = pick_track(&model.tracks).cloned() else {
        let msg = "没有可下载的清晰度轨道".to_string();
        eprintln!("[m3] offline failed: {label} err={msg}");
        set_task_failed(w, &series_id, episode_index, msg);
        w.emit(true);
        return;
    };
    let key = format!("{video_id}_{}", track.height);
    let quality = quality_label(&track);
    let media_path = w.store.root().join(MEDIA_SUBDIR).join(format!("{key}.mp4"));
    let enc_path = w.store.root().join(MEDIA_TMP_SUBDIR).join(format!("{key}.enc"));

    // 同步总字节估算（用于进度分母）
    if let Some(t) = w.tasks.get_mut(idx) {
        if t.total_bytes == 0 {
            t.total_bytes = track.size;
        }
    }

    let t0 = Instant::now();
    let mut from_cache = false;
    if let Ok(meta) = std::fs::metadata(&media_path) {
        if meta.len() > 1024 {
            from_cache = true;
        }
    }

    if !from_cache {
        // 2) 下载密文（回调内更新进度、轮询取消/新增命令）
        let main_url = track.main_url.clone();
        let enc_dest = enc_path.clone();
        let sid_cb = series_id.clone();
        let ep_cb = episode_index;
        let mut cancelled = false;
        let dl_res = hg_media::download_to_file_with_progress(&main_url, &enc_dest, |done, total_len| {
            if let Some(t) = w
                .tasks
                .iter_mut()
                .find(|t| t.series_id == sid_cb && t.episode_index == ep_cb && t.state == DlState::Running)
            {
                t.downloaded = done;
                if let Some(tl) = total_len {
                    if tl > 0 {
                        t.total_bytes = tl;
                    }
                }
            }
            // 处理下载期间到达的命令
            loop {
                match rx.try_recv() {
                    Ok(cmd) => {
                        w.process_cmd_live(cmd);
                        let still_there = w
                            .tasks
                            .iter()
                            .any(|t| t.series_id == sid_cb && t.episode_index == ep_cb);
                        if !still_there {
                            cancelled = true;
                        }
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        cancelled = true;
                        w.shutdown = true;
                        break;
                    }
                }
            }
            if cancelled || w.shutdown {
                return false;
            }
            w.emit(false);
            true
        });
        if cancelled {
            let _ = std::fs::remove_file(&enc_path);
            let _ = std::fs::remove_file(enc_path.with_extension("part"));
            println!("[m3] offline cancelled: {label}");
            w.emit(true);
            return;
        }
        match dl_res {
            Ok(bytes) => {
                let head = std::fs::read(&enc_path)
                    .map(|b| b[..b.len().min(16)].to_vec())
                    .unwrap_or_default();
                if !hg_media::looks_like_mp4(&head) {
                    let _ = std::fs::remove_file(&enc_path);
                    let msg = "下载内容不是 MP4 媒体".to_string();
                    eprintln!("[m3] offline failed: {label} err={msg}");
                    set_task_failed(w, &series_id, episode_index, msg);
                    w.emit(true);
                    return;
                }
                let dl_ms = t0.elapsed().as_millis();
                let t1 = Instant::now();
                let res = if track.encrypt {
                    hg_media::decrypt_file(&enc_path, &media_path, &track.spade_a)
                } else {
                    hg_media::copy_plain(&enc_path, &media_path)
                };
                let _ = std::fs::remove_file(&enc_path);
                if let Err(e) = res {
                    let _ = std::fs::remove_file(&media_path);
                    let msg = format!("解密失败：{e}");
                    eprintln!("[m3] offline failed: {label} err={msg}");
                    set_task_failed(w, &series_id, episode_index, msg);
                    w.emit(true);
                    return;
                }
                println!(
                    "[m3] offline decrypt: {label} key={key} bytes={bytes} dl={dl_ms}ms dec={}ms encrypt={}",
                    t1.elapsed().as_millis(),
                    track.encrypt
                );
            }
            Err(e) => {
                let msg = format!("下载失败：{e}");
                eprintln!("[m3] offline failed: {label} err={msg}");
                set_task_failed(w, &series_id, episode_index, msg);
                w.emit(true);
                return;
            }
        }
    }

    // 3) 校验明文媒体并读取真实时长
    let duration = match hg_media::open_media(&media_path) {
        Ok(m) => m.summary().duration,
        Err(e) => {
            let msg = format!("校验缓存媒体失败：{e}");
            eprintln!("[m3] offline failed: {label} err={msg}");
            if !from_cache {
                let _ = std::fs::remove_file(&media_path);
            }
            set_task_failed(w, &series_id, episode_index, msg);
            w.emit(true);
            return;
        }
    };
    let file_name = format!("{key}.mp4");
    let size_bytes = std::fs::metadata(&media_path).map(|m| m.len()).unwrap_or(track.size);

    // 4) 写入离线记录
    let (series_title, cover, episode_count, episode_title) = w
        .tasks
        .iter()
        .find(|t| t.series_id == series_id && t.episode_index == episode_index)
        .map(|t| (t.series_title.clone(), t.cover.clone(), t.episode_count, t.episode_title.clone()))
        .unwrap_or_default();
    let item = OfflineItem {
        series_id: series_id.clone(),
        series_title,
        cover,
        episode_index,
        episode_count,
        episode_title,
        video_id: video_id.clone(),
        quality: quality.clone(),
        height: track.height,
        file: file_name.clone(),
        size_bytes,
        duration_secs: duration,
        created_at_ms: now_ms(),
    };
    w.items
        .retain(|it| !(it.series_id == series_id && it.episode_index == episode_index));
    w.items.push(item);
    w.remove_task(&series_id, episode_index);
    w.save_items();
    w.save_queue();
    println!(
        "[m3] offline done: {label} key={key} quality={quality} bytes={size_bytes} dur={duration:.2}s cached={from_cache} total={}ms",
        t0.elapsed().as_millis()
    );
    w.emit(true);
}

impl DlWorker {
    /// 下载回调期间收到的命令：直接处理（取消类命令会移除当前任务，回调随即将下载中止）。
    fn process_cmd_live(&mut self, cmd: DlCmd) {
        self.handle_cmd(cmd);
    }
}

// ---------------------------------------------------------------------------
// 展示格式化辅助（供 UI 映射与单元测试复用）
// ---------------------------------------------------------------------------

/// 字节数格式化为 B / KB / MB / GB（一位小数）。
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// 集数摘要：单集 `第 N 集`，连续区间 `第 A–B 集`，不连续 `共 N 集`。
pub fn episode_summary(indices: &[u32]) -> String {
    if indices.is_empty() {
        return "".to_string();
    }
    let mut sorted: Vec<u32> = indices.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    if sorted.len() == 1 {
        return format!("第 {} 集", sorted[0]);
    }
    let contiguous = sorted.windows(2).all(|w| w[1] == w[0] + 1);
    if contiguous {
        format!("第 {}–{} 集", sorted[0], sorted[sorted.len() - 1])
    } else {
        format!("共 {} 集", sorted.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_helpers() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "2 KB");
        assert_eq!(format_bytes(8_740_807), "8.3 MB");
        assert_eq!(format_bytes(2 * 1024 * 1024 * 1024), "2.00 GB");
    }

    #[test]
    fn episode_summary_ranges() {
        assert_eq!(episode_summary(&[]), "");
        assert_eq!(episode_summary(&[5]), "第 5 集");
        assert_eq!(episode_summary(&[7, 5, 6]), "第 5–7 集");
        assert_eq!(episode_summary(&[1, 3, 5]), "共 3 集");
        assert_eq!(episode_summary(&[2, 2]), "第 2 集");
    }

    #[test]
    fn task_percent_clamps() {
        let mut t = DlTask {
            series_id: "s".into(),
            series_title: "t".into(),
            cover: String::new(),
            episode_index: 1,
            episode_count: 1,
            episode_title: String::new(),
            video_id: "v".into(),
            state: DlState::Running,
            downloaded: 150,
            total_bytes: 100,
        };
        assert_eq!(t.percent(), 1.0);
        t.state = DlState::Queued;
        assert_eq!(t.percent(), 0.0);
    }

    #[test]
    fn queue_persists_restores_and_retries() {
        let dir = std::env::temp_dir().join(format!(
            "hg-offline-queue-test-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let store = Store::open_at(&dir).expect("open temp store");
        let (tx, _rx) = mpsc::channel();
        let mut w = DlWorker::new(store.clone(), tx);
        w.tasks.push(DlTask {
            series_id: "7000000000000000001".into(),
            series_title: "A".into(),
            cover: String::new(),
            episode_index: 1,
            episode_count: 2,
            episode_title: "E1".into(),
            video_id: "7100000000000000001".into(),
            state: DlState::Running,
            downloaded: 10,
            total_bytes: 20,
        });
        w.tasks.push(DlTask {
            series_id: "7000000000000000001".into(),
            series_title: "A".into(),
            cover: String::new(),
            episode_index: 2,
            episode_count: 2,
            episode_title: "E2".into(),
            video_id: "7100000000000000002".into(),
            state: DlState::Failed("网络中断".into()),
            downloaded: 0,
            total_bytes: 0,
        });
        w.save_queue();

        let (tx2, _rx2) = mpsc::channel();
        let mut w2 = DlWorker::new(store, tx2);
        w2.load_queue();
        assert_eq!(w2.tasks.len(), 2);
        // 运行中任务重启后回到排队，失败任务保留失败信息
        assert!(matches!(w2.tasks[0].state, DlState::Queued));
        assert!(matches!(&w2.tasks[1].state, DlState::Failed(m) if m == "网络中断"));

        // 重试失败任务：状态变为排队并写回队列文件
        w2.handle_cmd(DlCmd::RetryFailed { series_id: "7000000000000000001".into() });
        assert!(matches!(w2.tasks[1].state, DlState::Queued));
        let (tx3, _rx3) = mpsc::channel::<Ev>();
        let mut w3 = DlWorker::new(w2.store.clone(), tx3);
        w3.load_queue();
        assert_eq!(w3.tasks.len(), 2);
        assert!(w3.tasks.iter().all(|t| matches!(t.state, DlState::Queued)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pick_track_skips_bytevc2() {
        let mk = |codec: &str, height: u32| VideoTrack {
            main_url: "https://v3-web.douyinvod.com/v.mp4".into(),
            backup_url: String::new(),
            definition: String::new(),
            quality: String::new(),
            vtype: String::new(),
            width: 0,
            height,
            size: 0,
            bitrate: 0,
            codec_type: codec.into(),
            file_hash: String::new(),
            encrypt: false,
            kid: String::new(),
            spade_a: String::new(),
        };
        let tracks = vec![mk("bytevc2", 1080), mk("h264", 720)];
        let picked = pick_track(&tracks).expect("track");
        assert_eq!(picked.height, 720);
        assert!(pick_track(&[mk("bvc2", 1080)]).is_none());
    }
}
