//! 播放会话：独立线程内完成解码（FFmpeg FFI）、音视频同步、WinMM 音频输出与暂停/跳转。

pub mod audio;

use audio::AudioOut;
use hg_media::{open_media, AudioTrack, MediaSummary, VideoFrame};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq)]
pub enum PlayState {
    Preparing,
    Playing,
    Paused,
    Ended,
    Error(String),
}

#[derive(Clone)]
pub struct PlayerFrame {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<Vec<u8>>,
}

#[derive(Clone)]
pub struct PlayerStatus {
    pub state: PlayState,
    pub position: f64,
    pub duration: f64,
    pub summary: Option<MediaSummary>,
    pub frames: u64,
    pub audio_secs: f64,
    pub seek_count: u32,
}

struct Control {
    stop: AtomicBool,
    paused: AtomicBool,
    seek: Mutex<Option<f64>>,
    speed: Mutex<f64>,
    volume: Mutex<f32>,
}

impl Control {
    fn speed(&self) -> f64 {
        *self.speed.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_speed(&self, speed: f64) {
        *self.speed.lock().unwrap_or_else(|e| e.into_inner()) = speed.clamp(0.25, 4.0);
    }

    fn volume(&self) -> f32 {
        *self.volume.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_volume(&self, volume: f32) {
        *self.volume.lock().unwrap_or_else(|e| e.into_inner()) = volume.clamp(0.0, 1.0);
    }
}

struct SharedState {
    state: PlayState,
    position: f64,
    duration: f64,
    summary: Option<MediaSummary>,
    frame: Option<PlayerFrame>,
    frame_seq: u64,
    frames: u64,
    audio_secs: f64,
    seek_count: u32,
}

struct Clock {
    base: f64,
    wall_start: Instant,
    paused_at: Option<Instant>,
    paused_total: Duration,
    speed: f64,
    audio: Option<AudioOut>,
}

impl Clock {
    fn new(base: f64, audio: Option<AudioOut>, paused: bool, speed: f64) -> Self {
        let mut c = Clock {
            base,
            wall_start: Instant::now(),
            paused_at: if paused && audio.is_none() { Some(Instant::now()) } else { None },
            paused_total: Duration::ZERO,
            speed: speed.clamp(0.25, 4.0),
            audio,
        };
        if !paused {
            if let Some(a) = c.audio.as_mut() {
                a.resume();
            }
        }
        c
    }

    fn now(&self) -> f64 {
        if let Some(a) = &self.audio {
            self.base + a.position_secs()
        } else {
            let elapsed = match self.paused_at {
                Some(p) => p.duration_since(self.wall_start),
                None => self.wall_start.elapsed(),
            };
            self.base + elapsed.saturating_sub(self.paused_total).as_secs_f64() * self.speed
        }
    }

    fn set_volume(&mut self, volume: f32) {
        if let Some(a) = self.audio.as_mut() {
            a.set_volume(volume);
        }
    }

    fn is_paused(&self) -> bool {
        match &self.audio {
            Some(a) => a.is_paused(),
            None => self.paused_at.is_some(),
        }
    }

    fn set_paused(&mut self, paused: bool) {
        if let Some(a) = self.audio.as_mut() {
            if paused {
                a.pause();
            } else {
                a.resume();
            }
        } else if paused {
            if self.paused_at.is_none() {
                self.paused_at = Some(Instant::now());
            }
        } else if let Some(p) = self.paused_at.take() {
            self.paused_total += p.elapsed();
        }
    }

    fn feed(&mut self) {
        if let Some(a) = self.audio.as_mut() {
            a.feed();
        }
    }

    fn audio_drained(&self) -> bool {
        match &self.audio {
            Some(a) => a.is_drained(),
            None => true,
        }
    }
}

fn update_position(shared: &Arc<Mutex<SharedState>>, now: f64, duration: f64) {
    if let Ok(mut s) = shared.lock() {
        let pos = if duration > 0.0 { now.clamp(0.0, duration) } else { now.max(0.0) };
        if pos >= s.position || s.state != PlayState::Ended {
            s.position = pos;
        }
    }
}

fn sync_pause_state(shared: &Arc<Mutex<SharedState>>, paused: bool) {
    if let Ok(mut s) = shared.lock() {
        if matches!(s.state, PlayState::Playing | PlayState::Paused) {
            s.state = if paused { PlayState::Paused } else { PlayState::Playing };
        }
    }
}

fn publish(shared: &Arc<Mutex<SharedState>>, frame: VideoFrame, position: f64) {
    if let Ok(mut s) = shared.lock() {
        s.frame_seq += 1;
        let seq = s.frame_seq;
        s.frames += 1;
        s.frame = Some(PlayerFrame {
            seq,
            width: frame.width,
            height: frame.height,
            rgba: Arc::new(frame.rgba),
        });
        if s.duration > 0.0 {
            s.position = position.clamp(0.0, s.duration);
        } else if position.is_finite() && position >= 0.0 {
            s.position = position;
        }
    }
}

fn fail(shared: &Arc<Mutex<SharedState>>, message: String) {
    eprintln!("[m2] player error: {message}");
    if let Ok(mut s) = shared.lock() {
        s.state = PlayState::Error(message);
    }
}

fn play_thread(path: PathBuf, start_secs: f64, expected_duration: f64, ctl: Arc<Control>, shared: Arc<Mutex<SharedState>>) {
    let t0 = Instant::now();
    if let Ok(mut s) = shared.lock() {
        s.state = PlayState::Preparing;
        s.duration = expected_duration.max(0.0);
    }
    let mut media = match open_media(&path) {
        Ok(m) => m,
        Err(e) => {
            fail(&shared, format!("打开媒体失败：{e}"));
            return;
        }
    };
    let sum = media.summary();
    let duration = if sum.duration > 0.0 { sum.duration } else { expected_duration.max(0.0) };
    if let Ok(mut s) = shared.lock() {
        s.summary = Some(sum.clone());
        s.duration = duration;
    }

    let audio_track: AudioTrack = match media.decode_all_audio(&path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("[m2] audio decode failed, play silent: {e}");
            AudioTrack { samples: Vec::new(), sample_rate: hg_media::AUDIO_RATE, channels: hg_media::AUDIO_CHANNELS }
        }
    };
    let audio_samples = Arc::new(audio_track.samples);
    let audio_secs = audio_samples.len() as f64 / (hg_media::AUDIO_RATE as f64 * hg_media::AUDIO_CHANNELS as f64);
    let has_audio = !audio_samples.is_empty();
    if let Ok(mut s) = shared.lock() {
        s.audio_secs = audio_secs;
    }
    let make_audio = |base: f64, speed: f64, volume: f32| -> Option<AudioOut> {
        if !has_audio {
            return None;
        }
        let start_frame = (base.max(0.0) * hg_media::AUDIO_RATE as f64) as usize;
        match AudioOut::open_at_speed(audio_samples.clone(), start_frame, speed, volume) {
            Ok(a) => Some(a),
            Err(e) => {
                eprintln!("[m2] audio output unavailable, play silent: {e}");
                None
            }
        }
    };

    let mut base = start_secs.max(0.0).min((duration - 0.05).max(0.0));
    if base > 0.05 {
        if let Err(e) = media.seek(base) {
            eprintln!("[m2] initial seek {base:.2}s failed: {e}");
            base = 0.0;
        }
    }
    println!(
        "[m2] play open: {}x{} fps={:.2} duration={:.2}s video={} audio={} audio_pcm={:.2}s open_ms={}",
        sum.width,
        sum.height,
        sum.fps,
        duration,
        sum.video_codec,
        sum.audio_codec,
        audio_secs,
        t0.elapsed().as_millis()
    );

    let frame_dur = 1.0 / sum.fps.max(1.0);
    let mut skip_before = base - 0.02;
    let mut started = false;
    let mut clock: Option<Clock> = None;
    let mut eof_video = false;
    let mut last_pts = 0.0f64;
    let mut pending_seek: Option<f64> = None;
    let mut seek_count: u32 = 0;
    let mut current_speed = ctl.speed();
    let mut current_volume = ctl.volume();

    'outer: loop {
        if ctl.stop.load(Ordering::Relaxed) {
            break 'outer;
        }
        let speed_now = ctl.speed();
        let volume_now = ctl.volume();
        if (volume_now - current_volume).abs() > 1e-4 {
            current_volume = volume_now;
            if let Some(c) = clock.as_mut() {
                c.set_volume(current_volume);
            }
        }
        let speed_changed = (speed_now - current_speed).abs() > 1e-4;
        let seek_req = pending_seek.take().or_else(|| ctl.seek.lock().ok().and_then(|mut g| g.take()));
        if let Some(raw_target) = seek_req {
            let target = raw_target.clamp(0.0, (duration - 0.1).max(0.0));
            seek_count += 1;
            current_speed = speed_now;
            if let Err(e) = media.seek(target) {
                fail(&shared, format!("跳转失败：{e}"));
                break 'outer;
            }
            base = target;
            skip_before = target - 0.02;
            last_pts = target;
            eof_video = false;
            drop(clock.take());
            let paused = ctl.paused.load(Ordering::Relaxed);
            let a = make_audio(base, current_speed, current_volume);
            let mut c = Clock::new(base, a, paused, current_speed);
            c.feed();
            clock = Some(c);
            started = true;
            if let Ok(mut s) = shared.lock() {
                s.position = base;
                s.seek_count = seek_count;
                if matches!(s.state, PlayState::Playing | PlayState::Paused) {
                    s.state = if paused { PlayState::Paused } else { PlayState::Playing };
                }
            }
            eprintln!("[m2] seek -> {:.2}s (request {:.2}s)", target, raw_target);
            continue 'outer;
        }
        if speed_changed {
            current_speed = speed_now;
            if started {
                // 倍速变化：以当前播放位置重建解码与 AudioOut（重采样倍速固定于输出实例）。
                let target = clock
                    .as_ref()
                    .map(|c| c.now())
                    .unwrap_or(base)
                    .clamp(0.0, (duration - 0.1).max(0.0));
                if let Err(e) = media.seek(target) {
                    fail(&shared, format!("倍速切换失败：{e}"));
                    break 'outer;
                }
                base = target;
                skip_before = target - 0.02;
                last_pts = target;
                eof_video = false;
                drop(clock.take());
                let paused = ctl.paused.load(Ordering::Relaxed);
                let a = make_audio(base, current_speed, current_volume);
                let mut c = Clock::new(base, a, paused, current_speed);
                c.feed();
                clock = Some(c);
                if let Ok(mut s) = shared.lock() {
                    s.position = base;
                    if matches!(s.state, PlayState::Playing | PlayState::Paused) {
                        s.state = if paused { PlayState::Paused } else { PlayState::Playing };
                    }
                }
                println!("[m2] speed -> {:.2}x at {:.2}s", current_speed, base);
                continue 'outer;
            }
        }

        if !eof_video {
            match media.next_video_frame() {
                Ok(Some(frame)) => {
                    if frame.pts + 0.02 < skip_before {
                        if ctl.stop.load(Ordering::Relaxed) {
                            break 'outer;
                        }
                        continue 'outer;
                    }
                    skip_before = f64::NEG_INFINITY;
                    last_pts = frame.pts;
                    if !started {
                        publish(&shared, frame, base);
                        let paused = ctl.paused.load(Ordering::Relaxed);
                        let a = make_audio(base, current_speed, current_volume);
                        let mut c = Clock::new(base, a, paused, current_speed);
                        c.feed();
                        clock = Some(c);
                        started = true;
                        if let Ok(mut s) = shared.lock() {
                            s.state = if paused { PlayState::Paused } else { PlayState::Playing };
                            if duration > 0.0 {
                                s.position = base.clamp(0.0, duration);
                            }
                        }
                        eprintln!(
                            "[m2] first frame in {}ms: start={:.2}s paused={} frames={}",
                            t0.elapsed().as_millis(),
                            base,
                            paused,
                            shared.lock().map(|s| s.frames).unwrap_or(0)
                        );
                        continue 'outer;
                    }
                    let mut frame_slot = Some(frame);
                    loop {
                        if ctl.stop.load(Ordering::Relaxed) {
                            break 'outer;
                        }
                        if let Some(t) = ctl.seek.lock().ok().and_then(|mut g| g.take()) {
                            pending_seek = Some(t);
                            break;
                        }
                        let paused = ctl.paused.load(Ordering::Relaxed);
                        let volume_now = ctl.volume();
                        let c = clock.as_mut().unwrap();
                        if (volume_now - current_volume).abs() > 1e-4 {
                            current_volume = volume_now;
                            c.set_volume(current_volume);
                        }
                        if paused != c.is_paused() {
                            c.set_paused(paused);
                            sync_pause_state(&shared, paused);
                        }
                        if paused {
                            update_position(&shared, c.now(), duration);
                            thread::sleep(Duration::from_millis(10));
                            continue;
                        }
                        c.feed();
                        let now = c.now();
                        let pts = frame_slot.as_ref().map(|f| f.pts).unwrap_or(0.0);
                        if now + 0.010 >= pts {
                            break;
                        }
                        update_position(&shared, now, duration);
                        thread::sleep(Duration::from_millis(4));
                    }
                    if pending_seek.is_some() {
                        continue 'outer;
                    }
                    if let Some(f) = frame_slot.take() {
                        let pos = clock.as_ref().map(|c| c.now()).unwrap_or(base);
                        publish(&shared, f, pos);
                    }
                    continue 'outer;
                }
                Ok(None) => {
                    eof_video = true;
                }
                Err(e) => {
                    fail(&shared, format!("视频解码失败：{e}"));
                    break 'outer;
                }
            }
        }

        if !started {
            fail(&shared, "媒体没有可播放的视频帧".into());
            break 'outer;
        }
        let end_time = (last_pts + frame_dur).max(audio_secs).max(0.0);
        loop {
            if ctl.stop.load(Ordering::Relaxed) {
                break 'outer;
            }
            if let Some(t) = ctl.seek.lock().ok().and_then(|mut g| g.take()) {
                pending_seek = Some(t);
                break;
            }
            let paused = ctl.paused.load(Ordering::Relaxed);
            let volume_now = ctl.volume();
            let Some(c) = clock.as_mut() else {
                break;
            };
            if (volume_now - current_volume).abs() > 1e-4 {
                current_volume = volume_now;
                c.set_volume(current_volume);
            }
            if paused != c.is_paused() {
                c.set_paused(paused);
                sync_pause_state(&shared, paused);
            }
            if paused {
                update_position(&shared, c.now(), duration);
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            c.feed();
            let now = c.now();
            if now >= end_time - 0.03 && c.audio_drained() {
                let (frames, audio_secs_done) = if let Ok(mut s) = shared.lock() {
                    s.state = PlayState::Ended;
                    s.position = if duration > 0.0 { duration } else { now };
                    (s.frames, s.audio_secs)
                } else {
                    (0, 0.0)
                };
                println!(
                    "[m2] playback ended: pos={:.2}s frames={} audio_pcm={:.2}s total={}ms",
                    now,
                    frames,
                    audio_secs_done,
                    t0.elapsed().as_millis()
                );
                break 'outer;
            }
            update_position(&shared, now, duration);
            thread::sleep(Duration::from_millis(10));
        }
        continue 'outer;
    }
    // clock / AudioOut 随作用域自动释放（waveOutReset + Close）
    drop(clock);
}

/// 播放会话句柄：UI 线程通过 `status()` / `take_frame()` 读取状态与最新画面。
pub struct PlayerSession {
    ctl: Arc<Control>,
    shared: Arc<Mutex<SharedState>>,
    join: Option<JoinHandle<()>>,
    last_frame_seq: u64,
}

impl PlayerSession {
    /// 打开明文媒体文件并在后台线程开始播放（`start_secs` 为起始位置）。
    pub fn open(path: &Path, start_secs: f64, expected_duration: f64) -> Self {
        Self::open_with_settings(path, start_secs, expected_duration, 1.0, 1.0)
    }

    /// 以初始倍速与音量打开播放会话。
    pub fn open_with_settings(
        path: &Path,
        start_secs: f64,
        expected_duration: f64,
        speed: f64,
        volume: f32,
    ) -> Self {
        let ctl = Arc::new(Control {
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            seek: Mutex::new(None),
            speed: Mutex::new(speed.clamp(0.25, 4.0)),
            volume: Mutex::new(volume.clamp(0.0, 1.0)),
        });
        let shared = Arc::new(Mutex::new(SharedState {
            state: PlayState::Preparing,
            position: start_secs.max(0.0),
            duration: expected_duration.max(0.0),
            summary: None,
            frame: None,
            frame_seq: 0,
            frames: 0,
            audio_secs: 0.0,
            seek_count: 0,
        }));
        let ctl2 = ctl.clone();
        let shared2 = shared.clone();
        let path_buf = path.to_path_buf();
        let join = thread::Builder::new()
            .name("hg-play".into())
            .spawn(move || play_thread(path_buf, start_secs, expected_duration, ctl2, shared2))
            .ok();
        if join.is_none() {
            eprintln!("[m2] 启动播放线程失败");
        }
        Self { ctl, shared, join, last_frame_seq: 0 }
    }

    pub fn status(&self) -> PlayerStatus {
        let s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        PlayerStatus {
            state: s.state.clone(),
            position: s.position,
            duration: s.duration,
            summary: s.summary.clone(),
            frames: s.frames,
            audio_secs: s.audio_secs,
            seek_count: s.seek_count,
        }
    }

    /// 取回自上次调用以来的最新一帧（Arc 共享，无像素拷贝）。
    pub fn take_frame(&mut self) -> Option<PlayerFrame> {
        let s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let f = s.frame.as_ref()?;
        if f.seq > self.last_frame_seq {
            self.last_frame_seq = f.seq;
            Some(f.clone())
        } else {
            None
        }
    }

    pub fn is_paused(&self) -> bool {
        self.ctl.paused.load(Ordering::SeqCst)
    }

    pub fn set_paused(&self, paused: bool) {
        let prev = self.ctl.paused.swap(paused, Ordering::SeqCst);
        if prev == paused {
            return;
        }
        let mut s = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(s.state, PlayState::Playing | PlayState::Paused) {
            s.state = if paused { PlayState::Paused } else { PlayState::Playing };
        }
    }

    pub fn toggle_pause(&self) -> bool {
        let now_paused = !self.ctl.paused.load(Ordering::SeqCst);
        self.set_paused(now_paused);
        now_paused
    }

    pub fn seek(&self, secs: f64) {
        if let Ok(mut g) = self.ctl.seek.lock() {
            *g = Some(secs.max(0.0));
        }
    }

    /// 设置播放倍速（0.25x..=4.0x），由播放线程在当前位置无缝切换。
    pub fn set_speed(&self, speed: f64) {
        self.ctl.set_speed(speed);
    }

    pub fn speed(&self) -> f64 {
        self.ctl.speed()
    }

    /// 设置输出音量（0.0..=1.0），实时生效。
    pub fn set_volume(&self, volume: f32) {
        self.ctl.set_volume(volume);
    }

    pub fn volume(&self) -> f32 {
        self.ctl.volume()
    }

    fn stop_and_join(&mut self) {
        self.ctl.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.join.take() {
            let _ = h.join();
        }
    }
}

impl Drop for PlayerSession {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

/// crate 名称，供启动自检展示。
pub const CRATE_NAME: &str = "hg-player";
