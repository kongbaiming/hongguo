slint::include_modules!();

mod account;
mod app_state;
mod cache;
mod covers;
mod offline;
mod probe;

use slint::{Image, Rgba8Pixel, SharedPixelBuffer, Timer, TimerMode};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

const FRAME_W: usize = 1920;
const FRAME_H: usize = 1080;
const TICK_MS: u64 = 33;
const MAIN_TITLE: &str = "红果短剧";
const MINI_TITLE: &str = "红果短剧 · 小窗";

// ---------------------------------------------------------------------------
// Win32：无边框窗口拖动 / 最小化 / 最大化 / 关闭 / 置顶校验。
// 用原生 FFI 以避免在 M0 引入额外的 crate 编译成本；后续账号模块统一用 windows crate。
// ---------------------------------------------------------------------------
mod win {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    const WM_NCLBUTTONDOWN: u32 = 0x00A1;
    const HTCAPTION: usize = 2;
    const SW_MINIMIZE: i32 = 6;
    const SW_RESTORE: i32 = 9;
    const GWL_EXSTYLE: i32 = -20;
    const WS_EX_TOPMOST: isize = 0x0000_0008;
    const HWND_TOPMOST: isize = -1;
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOACTIVATE: u32 = 0x0010;

    #[link(name = "user32")]
    unsafe extern "system" {
        #[link_name = "FindWindowW"]
        fn find_window_w(class: *const u16, title: *const u16) -> isize;
        #[link_name = "ShowWindow"]
        fn show_window(hwnd: isize, cmd: i32) -> i32;
        #[link_name = "ReleaseCapture"]
        fn release_capture() -> i32;
        #[link_name = "SendMessageW"]
        fn send_message_w(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> isize;
        #[link_name = "SetForegroundWindow"]
        fn set_foreground_window(hwnd: isize) -> i32;
        #[link_name = "SetWindowPos"]
        fn set_window_pos(hwnd: isize, after: isize, x: i32, y: i32, cx: i32, cy: i32, flags: u32) -> i32;
        #[link_name = "GetWindowLongPtrW"]
        fn get_window_long_ptr_w(hwnd: isize, index: i32) -> isize;
    }

    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        #[link_name = "GetCursorPos"]
        fn get_cursor_pos(pt: *mut Point) -> i32;
    }

    fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    fn cursor_pos() -> (i32, i32) {
        let mut p = Point { x: 0, y: 0 };
        unsafe {
            get_cursor_pos(&mut p);
        }
        (p.x, p.y)
    }

    use std::cell::RefCell;
    use std::time::Instant;

    thread_local! {
        // 最近一次标题栏/小窗按下：(窗口标题, 时间, 光标物理坐标)
        static LAST_PRESS: RefCell<Option<(String, Instant, i32, i32)>> = const { RefCell::new(None) };
    }

    pub enum PressKind {
        Drag,
        DoubleClick,
    }

    /// 处理标题栏/小窗的按下：500ms 内在同一点再次按下视为双击，否则进入 Win32 拖动。
    /// 拖动会进入系统模态移动循环并吞掉抬起事件，所以双击必须在这里按「按下」自行判定。
    pub fn press(title: &str) -> PressKind {
        let (cx, cy) = cursor_pos();
        let dbl = LAST_PRESS.with(|cell| {
            let mut st = cell.borrow_mut();
            let dbl = match st.as_ref() {
                Some((t, at, x, y)) => {
                    t == title
                        && at.elapsed().as_millis() < 500
                        && (cx - x).abs() <= 10
                        && (cy - y).abs() <= 10
                }
                None => false,
            };
            if dbl {
                *st = None;
            } else {
                *st = Some((title.to_string(), Instant::now(), cx, cy));
            }
            dbl
        });
        if dbl {
            PressKind::DoubleClick
        } else {
            drag_window(title);
            PressKind::Drag
        }
    }

    pub fn hwnd(title: &str) -> isize {
        let w = wide(title);
        unsafe { find_window_w(std::ptr::null(), w.as_ptr()) }
    }

    pub fn drag_window(title: &str) -> bool {
        let h = hwnd(title);
        if h == 0 {
            return false;
        }
        unsafe {
            release_capture();
            send_message_w(h, WM_NCLBUTTONDOWN, HTCAPTION, 0);
        }
        true
    }

    pub fn minimize(title: &str) {
        let h = hwnd(title);
        if h != 0 {
            unsafe {
                show_window(h, SW_MINIMIZE);
            }
        }
    }

    pub fn show_and_focus(title: &str) {
        let h = hwnd(title);
        if h != 0 {
            unsafe {
                show_window(h, SW_RESTORE);
                set_foreground_window(h);
            }
        }
    }

    pub fn make_topmost(title: &str) -> bool {
        let h = hwnd(title);
        if h == 0 {
            return false;
        }
        unsafe {
            set_window_pos(h, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE) != 0
        }
    }

    pub fn is_topmost(title: &str) -> bool {
        let h = hwnd(title);
        if h == 0 {
            return false;
        }
        unsafe { (get_window_long_ptr_w(h, GWL_EXSTYLE) & WS_EX_TOPMOST) != 0 }
    }

    pub fn window_rect(title: &str) -> Option<(i32, i32, i32, i32)> {
        #[repr(C)]
        struct Rect {
            left: i32,
            top: i32,
            right: i32,
            bottom: i32,
        }
        #[link(name = "user32")]
        unsafe extern "system" {
            #[link_name = "GetWindowRect"]
            fn get_window_rect(hwnd: isize, rect: *mut Rect) -> i32;
        }
        let h = hwnd(title);
        if h == 0 {
            return None;
        }
        let mut r = Rect { left: 0, top: 0, right: 0, bottom: 0 };
        let ok = unsafe { get_window_rect(h, &mut r) };
        if ok == 0 {
            None
        } else {
            Some((r.left, r.top, r.right - r.left, r.bottom - r.top))
        }
    }
}

// ---------------------------------------------------------------------------
// 自渲染快照：直接用 Slint 的 take_snapshot 导出窗口内容为 BMP（避免被其他窗口遮挡）。
// ---------------------------------------------------------------------------
fn write_bmp(path: &std::path::Path, rgba: &[u8], w: u32, h: u32) -> std::io::Result<()> {
    let wu = w as usize;
    let hu = h as usize;
    let row_stride = wu * 4;
    let img_size = row_stride * hu;
    let file_size = 54 + img_size;
    let mut out = Vec::with_capacity(file_size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(img_size as u32).to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for y in (0..hu).rev() {
        let row = &rgba[y * row_stride..(y + 1) * row_stride];
        for px in row.chunks_exact(4) {
            out.push(px[2]);
            out.push(px[1]);
            out.push(px[0]);
            out.push(255);
        }
    }
    std::fs::write(path, out)
}

fn snap_to(window: &slint::Window, base: &str, suffix: &str) -> bool {
    match window.take_snapshot() {
        Ok(buf) => {
            let p = format!("{base}{suffix}.bmp");
            match write_bmp(std::path::Path::new(&p), buf.as_bytes(), buf.width(), buf.height()) {
                Ok(()) => {
                    println!("[m0] snapshot saved: {p} ({}x{})", buf.width(), buf.height());
                    true
                }
                Err(e) => {
                    eprintln!("[m0] snapshot write failed {p}: {e}");
                    false
                }
            }
        }
        Err(e) => {
            eprintln!("[m0] snapshot failed ({suffix}): {e}");
            false
        }
    }
}

// ---------------------------------------------------------------------------
// 1080p 视频帧测试：预生成底图 + 每帧复用缓冲拷贝旋转，测量 UI 线程生成/提交耗时。
// ---------------------------------------------------------------------------
struct VideoState {
    base: Vec<u8>,
    running: bool,
    frame_idx: u64,
    session_start: Option<Instant>,
    ticks_ms: Vec<f64>,
    limit_secs: Option<f64>,
    stats_path: Option<String>,
    quit_when_done: bool,
    last_ui_update: Instant,
    finished: bool,
}

impl VideoState {
    fn new() -> Self {
        Self {
            base: build_base_frame(),
            running: false,
            frame_idx: 0,
            session_start: None,
            ticks_ms: Vec::new(),
            limit_secs: None,
            stats_path: None,
            quit_when_done: false,
            last_ui_update: Instant::now(),
            finished: false,
        }
    }

    fn reset(&mut self) {
        self.frame_idx = 0;
        self.ticks_ms.clear();
        self.session_start = None;
        self.finished = false;
    }
}

fn build_base_frame() -> Vec<u8> {
    let mut buf = vec![0u8; FRAME_W * FRAME_H * 4];
    let wf = FRAME_W as f32;
    let hf = FRAME_H as f32;
    for y in 0..FRAME_H {
        let fy = y as f32 / hf;
        for x in 0..FRAME_W {
            let fx = x as f32 / wf;
            let g1 = (fx * 0.8 + fy * 0.5).clamp(0.0, 1.0);
            let mut r = 10.0 + 26.0 * (1.0 - g1) + 38.0 * (1.0 - fy).powf(2.0);
            let mut g = 22.0 + 58.0 * (1.0 - g1) + 46.0 * (1.0 - fy).powf(2.0);
            let mut b = 30.0 + 78.0 * (1.0 - g1) + 64.0 * (1.0 - fy).powf(2.0);

            let dx = fx - 0.18;
            let dy = fy - 0.85;
            let glow = (-(dx * dx + dy * dy) * 6.0).exp();
            r += 150.0 * glow;
            g += 52.0 * glow;
            b += 22.0 * glow;

            let bar = ((fx * 12.0).fract() - 0.5).abs();
            if bar < 0.035 {
                let k = 1.0 - bar / 0.035;
                r += 120.0 * k;
                g += 45.0 * k;
                b += 20.0 * k;
            }

            let scan = if y % 4 == 0 { 0.92 } else { 1.0 };
            let i = (y * FRAME_W + x) * 4;
            buf[i] = (r * scan).clamp(0.0, 255.0) as u8;
            buf[i + 1] = (g * scan).clamp(0.0, 255.0) as u8;
            buf[i + 2] = (b * scan).clamp(0.0, 255.0) as u8;
            buf[i + 3] = 255;
        }
    }
    buf
}

/// 把 base 每行横向循环右移 shift 个像素写入新缓冲，返回可直接交给 Slint 的 Image。
fn make_shifted_frame(base: &[u8], shift: usize) -> Image {
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(FRAME_W as u32, FRAME_H as u32);
    let dst = buffer.make_mut_bytes();
    let row_bytes = FRAME_W * 4;
    let split = (shift % FRAME_W) * 4;
    for y in 0..FRAME_H {
        let src_row = &base[y * row_bytes..(y + 1) * row_bytes];
        let dst_row = &mut dst[y * row_bytes..(y + 1) * row_bytes];
        let tail = row_bytes - split;
        dst_row[..tail].copy_from_slice(&src_row[split..]);
        dst_row[tail..].copy_from_slice(&src_row[..split]);
    }
    Image::from_rgba8(buffer)
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn build_report(frames: u64, elapsed: f64, ticks: &[f64]) -> String {
    let mut sorted = ticks.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let avg = if ticks.is_empty() { 0.0 } else { ticks.iter().sum::<f64>() / ticks.len() as f64 };
    let p95 = percentile(&sorted, 0.95);
    let max = sorted.last().copied().unwrap_or(0.0);
    let fps = if elapsed > 0.0 { frames as f64 / elapsed } else { 0.0 };
    format!(
        "resolution={}x{}\nrgba_bytes_per_frame={}\ntarget_fps={}\nframes={}\nelapsed_s={:.2}\navg_tick_ms={:.2}\np95_tick_ms={:.2}\nmax_tick_ms={:.2}\nfps_actual={:.2}\n",
        FRAME_W,
        FRAME_H,
        FRAME_W * FRAME_H * 4,
        1000 / TICK_MS,
        frames,
        elapsed,
        avg,
        p95,
        max,
        fps
    )
}

fn save_stats(path: Option<&str>, report: &str) {
    if let Some(p) = path.filter(|p| !p.is_empty()) {
        if let Err(e) = std::fs::write(p, report) {
            eprintln!("[m0] 写入统计文件失败 {p}: {e}");
        }
    }
}

fn start_video(
    state: &Rc<RefCell<VideoState>>,
    ui: &AppWindow,
    limit_secs: Option<f64>,
    stats_path: Option<String>,
    quit_when_done: bool,
) {
    let mut st = state.borrow_mut();
    st.reset();
    st.running = true;
    st.session_start = Some(Instant::now());
    st.limit_secs = limit_secs;
    st.stats_path = stats_path;
    st.quit_when_done = quit_when_done;
    st.last_ui_update = Instant::now();
    ui.set_video_running(true);
    ui.set_video_status("运行中".into());
    ui.set_video_log(
        "测试已启动：1920×1080 RGBA，目标 30fps。\n底图已预生成，每帧创建 8.3MB 缓冲并旋转像素后提交给 Slint Image。"
            .into(),
    );
}

fn finish_video(state: &Rc<RefCell<VideoState>>, ui: &AppWindow, reason: &str) {
    let mut st = state.borrow_mut();
    if !st.running {
        return;
    }
    st.running = false;
    st.finished = true;
    let frames = st.frame_idx;
    let elapsed = st
        .session_start
        .map(|s| s.elapsed().as_secs_f64())
        .unwrap_or(0.0);
    let ticks = std::mem::take(&mut st.ticks_ms);
    let avg = if ticks.is_empty() { 0.0 } else { ticks.iter().sum::<f64>() / ticks.len() as f64 };
    let mut sorted = ticks.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p95 = percentile(&sorted, 0.95);
    let fps = if elapsed > 0.0 { frames as f64 / elapsed } else { 0.0 };
    let report = build_report(frames, elapsed, &ticks);
    save_stats(st.stats_path.as_deref(), &report);
    println!("[m0] video test finished ({reason}):\n{report}");
    ui.set_video_running(false);
    ui.set_video_status(format!("已停止 · {:.1} fps", fps).into());
    ui.set_video_log(
        format!(
            "{reason} · 共 {frames} 帧 / {elapsed:.2}s\n平均 UI 线程耗时 {avg:.2} ms/帧（生成缓冲 + 拷贝旋转 + 提交 Slint Image），P95 {p95:.2} ms，实测 {fps:.1} fps。\n目标帧 1920×1080 RGBA（8.29 MB）。"
        )
        .into(),
    );
    let quit = st.quit_when_done;
    drop(st);
    if quit {
        let _ = slint::quit_event_loop();
    }
}

fn main() -> Result<(), slint::PlatformError> {
    let args: Vec<String> = std::env::args().collect();
    let arg_value = |flag: &str| -> Option<String> {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let page = match arg_value("--page").as_deref() {
        Some("home") | None => 0,
        Some("theatre") => 1,
        Some("search") => 2,
        Some("profile") => 3,
        Some("player") => 4,
        Some("lab") => 5,
        Some("detail") => 6,
        Some("login") => 7,
        Some("cloud") => 8,
        Some("settings") => 9,
        Some(other) => {
            eprintln!("[m0] 未知 page: {other}，回退到首页");
            0
        }
    };
    let stats_path = arg_value("--stats-file");
    let autoplay_secs: Option<f64> = if args.iter().any(|a| a == "--autoplay-video") {
        Some(
            arg_value("--autoplay-video")
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(8.0),
        )
    } else {
        None
    };
    let open_mini_initially = args.iter().any(|a| a == "--open-mini");
    let snap_base = arg_value("--snap");
    let snap_delay_ms: u64 = arg_value("--snap-delay-ms")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(1500);
    let quit_after_snap = args.iter().any(|a| a == "--quit-after-snap");
    let quit_when_done = args.iter().any(|a| a == "--quit-when-done");
    // M1 自动化 / 快照辅助参数：直接触发与界面按钮相同的真实上游流程
    let init_search_query = arg_value("--search-query").filter(|q| !q.trim().is_empty());
    let init_detail_series = arg_value("--detail-series").filter(|s| !s.trim().is_empty());
    let init_play_series = arg_value("--play-series").filter(|s| !s.trim().is_empty());
    let init_episode_index = arg_value("--episode-index")
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(1)
        .max(1);

    // M1：真实上游自检（不创建窗口）
    if let Some(i) = args.iter().position(|a| a == "--api-probe") {
        let query = args.get(i + 1).filter(|v| !v.starts_with("--")).cloned();
        std::process::exit(probe::run(query));
    }
    // M2：媒体解密 + FFmpeg 解码自检（不创建窗口）
    if let Some(i) = args.iter().position(|a| a == "--media-probe") {
        let sid = args.get(i + 1).filter(|v| !v.starts_with("--")).cloned();
        std::process::exit(probe::media_probe(sid));
    }

    // M1：数据目录切换到 %LOCALAPPDATA%\HongguoRust\data
    let store = match hg_store::Store::open() {
        Ok(store) => {
            let dir = store.root().to_path_buf();
            let has_identity = store.load_device_identity().is_some();
            eprintln!("[m1] data-dir={} device-identity={}", dir.display(), has_identity);
            Some(store)
        }
        Err(e) => {
            eprintln!("[m1] store open failed: {e}");
            None
        }
    };
    let (data_dir_text, identity_text) = match store.as_ref() {
        Some(store) => {
            let dir = store.root().display().to_string();
            let has_identity = store.load_device_identity().is_some();
            (dir, if has_identity { "已保存" } else { "未注册" })
        }
        None => ("（数据目录不可用）".to_string(), "不可用"),
    };

    let ui = AppWindow::new()?;
    eprintln!("[m0] args={args:?} -> page={page}");
    ui.set_page(page);
    ui.set_env_info(
        format!(
            "crates：{} / {} / {} / {} / {} / {}（7 个工作区 crate）\nSlint 1.19.1 · backend-winit · renderer-femtovg（OpenGL）\n字体：Noto Sans SC 可变字体（OFL，随包 assets/fonts）\n构建：{} · 窗口默认 1440×900（无边框，最小尺寸约束 M1 补）\n数据目录：{data_dir_text}（匿名设备身份：{identity_text}）",
            hg_store::CRATE_NAME,
            hg_sign::CRATE_NAME,
            hg_api::CRATE_NAME,
            hg_account::CRATE_NAME,
            hg_media::CRATE_NAME,
            hg_player::CRATE_NAME,
            if cfg!(debug_assertions) { "debug" } else { "release" },
        )
        .into(),
    );

    // ---------------- M1：真实上游数据（后台线程 + UI 轮询） ----------------
    let app = Rc::new(RefCell::new(app_state::AppState::new(store)));
    app.borrow_mut().init_ui(&ui);
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_search_requested(move |q| {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().search(&ui, q.as_str());
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_search_load_more(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().search_load_more(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_open_detail(move |sid| {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().open_detail(&ui, sid.as_str());
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_detail_back(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow().detail_back(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_player_back(move || {
            if let Some(ui) = weak.upgrade() {
                if ui.get_player_fullscreen() {
                    ui.set_player_fullscreen(false);
                    ui.window().set_fullscreen(false);
                    println!("[m0] player fullscreen -> false (back)");
                }
                st.borrow_mut().leave_player(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_player_toggle_play(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().toggle_play(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_player_prev(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().player_adjacent(&ui, -1);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_player_next(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().player_adjacent(&ui, 1);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_player_seek(move |f| {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().player_seek(&ui, f);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_player_cycle_speed(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().player_cycle_speed(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_player_volume_changed(move |r| {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().player_set_volume(&ui, r);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_player_activity(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().player_activity(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_player_skip_intro(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().player_skip_intro(&ui);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_player_toggle_fullscreen(move || {
            if let Some(ui) = weak.upgrade() {
                let next = !ui.get_player_fullscreen();
                ui.set_player_fullscreen(next);
                ui.window().set_fullscreen(next);
                println!("[m0] player fullscreen -> {next}");
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_hero_play(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().play_hero(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_play_episode(move |n| {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().play_episode(&ui, n.max(1) as u32);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_detail_toggle_cache(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().toggle_cache_mode(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_detail_toggle_favorite(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().detail_cloud_favorite(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_detail_toggle_follow(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().detail_cloud_follow(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_detail_toggle_reserve(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().detail_cloud_reserve(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_cloud_tab_clicked(move |tab| {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().cloud_tab_clicked(&ui, tab);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_cloud_refresh(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().cloud_refresh(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_cloud_pending(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().cloud_pending(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_cloud_open_login(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().cloud_open_login(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_cloud_open_detail(move |sid| {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().open_detail(&ui, sid.as_str());
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_cloud_row_action(move |sid| {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().cloud_row_action(&ui, sid.as_str());
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_cloud_load_more(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().cloud_load_more(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_cloud_page_prev(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().cloud_page_prev(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_cloud_page_next(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().cloud_page_next(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_cloud_sync_preview(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().cloud_sync_preview(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_cloud_sync_commit(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().cloud_sync_commit(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_detail_cache_episode(move |n| {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().toggle_offline_episode(&ui, n.max(1) as u32);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_detail_cache_all(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().cache_all_episodes(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_offline_play(move |sid, ep| {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut()
                    .play_offline_series(&ui, sid.as_str(), ep.max(1) as u32);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_offline_remove(move |sid| {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().remove_offline_series(&ui, sid.as_str());
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_offline_retry(move |sid| {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().retry_offline_series(&ui, sid.as_str());
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_offline_clear(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().clear_offline(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_episode_prev(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().episode_step(&ui, -1);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_episode_next(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().episode_step(&ui, 1);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_player_toggle_quality(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().toggle_quality_menu(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_player_close_quality(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().close_quality_menu(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_player_pick_quality(move |idx| {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().pick_quality(&ui, idx);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_retry_home(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().retry_home(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_retry_search(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().retry_search(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_retry_detail(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().retry_detail(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_retry_player(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().retry_player(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_theatre_tab_clicked(move |tab| {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().theatre_tab(&ui, tab);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_theatre_load_more(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().theatre_load_more(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_theatre_refresh(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().theatre_refresh(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_retry_theatre(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().retry_theatre(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_theatre_filter_open_dim(move |key| {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().theatre_filter_open(&ui, key.to_string());
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_theatre_filter_pick(move |value| {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().theatre_filter_pick(&ui, value.to_string());
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_theatre_filter_close(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().theatre_filter_close(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_theatre_filter_reset(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().theatre_filter_reset(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_profile_resume(move |sid, ep| {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().resume_play(&ui, sid.as_str(), ep.max(1) as u32);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_clear_media_cache(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().clear_media_cache(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_clear_play_history(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().clear_play_history(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_settings_clear_search_history(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().clear_search_history(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_retry_profile(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().retry_home(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_profile_open_login(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().open_login(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_profile_logout(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().logout(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_login_close(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().close_login(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_login_tab_changed(move |tab| {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().login_tab(&ui, tab);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_login_qr_refresh(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().refresh_qr(&ui);
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_login_sms_send(move |phone| {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().sms_send(&ui, phone.to_string());
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_login_sms_login(move |phone, code| {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().sms_login(&ui, phone.to_string(), code.to_string());
            }
        });
    }
    {
        let st = app.clone();
        let weak = ui.as_weak();
        ui.on_login_sms_continue(move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().sms_continue(&ui);
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_ime_edited(move || {
            if let Some(ui) = weak.upgrade() {
                println!("[m0] ime-text={:?}", ui.get_ime_text().as_str());
            }
        });
    }

    // ---------------- 小窗 ----------------
    let mini_slot: Rc<RefCell<Option<MiniWindow>>> = Rc::new(RefCell::new(None));
    // 打开/关闭代次：延迟置顶回调只在仍是同一次打开时生效
    let mini_gen: Rc<std::cell::Cell<u32>> = Rc::new(std::cell::Cell::new(0));
    let ui_weak = ui.as_weak();
    let app_mini = app.clone();
    let open_mini_fn: Rc<dyn Fn()> = {
        let slot = mini_slot.clone();
        let ui_weak = ui_weak.clone();
        let mgen = mini_gen.clone();
        let app_mini = app_mini.clone();
        Rc::new(move || {
            if slot.borrow().is_none() {
                match MiniWindow::new() {
                    Ok(mini) => {
                        let slot_close = slot.clone();
                        let weak_close = ui_weak.clone();
                        let gen_close = mgen.clone();
                        {
                            let app_toggle = app_mini.clone();
                            let weak_toggle = ui_weak.clone();
                            mini.on_toggle_play(move || {
                                if let Some(ui) = weak_toggle.upgrade() {
                                    app_toggle.borrow_mut().toggle_play(&ui);
                                }
                            });
                        }
                        mini.on_close_mini(move || {
                            println!("[m0] mini close-mini");
                            gen_close.set(gen_close.get().wrapping_add(1));
                            if let Some(m) = slot_close.borrow().as_ref() {
                                let _ = m.hide();
                            }
                            if let Some(ui) = weak_close.upgrade() {
                                ui.set_mini_status("小窗未打开".into());
                            }
                        });
                        let slot_restore = slot.clone();
                        let weak_restore = ui_weak.clone();
                        let gen_restore = mgen.clone();
                        let restore_fn: Rc<dyn Fn()> = Rc::new(move || {
                            println!("[m0] mini restore-main");
                            gen_restore.set(gen_restore.get().wrapping_add(1));
                            if let Some(m) = slot_restore.borrow().as_ref() {
                                let _ = m.hide();
                            }
                            if let Some(ui) = weak_restore.upgrade() {
                                let _ = ui.show();
                                win::show_and_focus(MAIN_TITLE);
                                ui.set_mini_status("小窗未打开".into());
                            }
                        });
                        {
                            let f = restore_fn.clone();
                            mini.on_restore_main(move || f());
                        }
                        mini.on_drag_mini(move || match win::press(MINI_TITLE) {
                            win::PressKind::Drag => println!("[m0] mini drag"),
                            win::PressKind::DoubleClick => {
                                println!("[m0] mini double-click");
                                restore_fn();
                            }
                        });
                        *slot.borrow_mut() = Some(mini);
                    }
                    Err(e) => {
                        eprintln!("[m0] 创建小窗失败: {e}");
                        return;
                    }
                }
            }
            if let Some(m) = slot.borrow().as_ref() {
                if let Some(ui) = ui_weak.upgrade() {
                    m.set_frame(ui.get_player_frame());
                    m.set_has_frame(ui.get_player_has_frame());
                    m.set_paused(ui.get_player_paused());
                    m.set_title_text(ui.get_player_title());
                    m.set_episode_line(ui.get_player_episode_line());
                    m.set_progress(ui.get_player_progress());
                    m.set_time_label(ui.get_player_time_label());
                }
                let _ = m.show();
            }
            mgen.set(mgen.get().wrapping_add(1));
            let my_gen = mgen.get();
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_mini_status("小窗打开中…".into());
            }
            // 小窗由 winit 在事件循环中创建/映射，show() 当帧 HWND 可能尚未就绪：
            // 延迟 220ms 再用 SetWindowPos(HWND_TOPMOST) 强制置顶并回读 WS_EX_TOPMOST 校验。
            let weak = ui_weak.clone();
            let gen_late = mgen.clone();
            slint::Timer::single_shot(Duration::from_millis(220), move || {
                if gen_late.get() != my_gen || win::hwnd(MINI_TITLE) == 0 {
                    return;
                }
                let topmost_set = win::make_topmost(MINI_TITLE);
                let topmost = win::is_topmost(MINI_TITLE);
                let rect = win::window_rect(MINI_TITLE);
                println!(
                    "[m0] mini window topmost_set={topmost_set} topmost_check={topmost} rect={rect:?}"
                );
                if let Some(ui) = weak.upgrade() {
                    ui.set_mini_status(
                        if topmost { "小窗已打开 · 置顶生效" } else { "小窗已打开 · 置顶未确认" }.into(),
                    );
                }
            });
        })
    };

    let hide_mini_fn: Rc<dyn Fn()> = {
        let slot = mini_slot.clone();
        let ui_weak = ui_weak.clone();
        let mgen = mini_gen.clone();
        Rc::new(move || {
            mgen.set(mgen.get().wrapping_add(1));
            if let Some(m) = slot.borrow().as_ref() {
                let _ = m.hide();
            }
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_mini_status("小窗未打开".into());
            }
        })
    };

    {
        let f = open_mini_fn.clone();
        ui.on_open_mini(move || f());
    }
    {
        let f = hide_mini_fn.clone();
        ui.on_close_mini(move || f());
    }
    {
        // 使用 Slint 窗口 API 切换最大化/还原，让 winit 同步窗口状态并触发布局重排
        let weak = ui.as_weak();
        ui.on_drag_main(move || {
            if let win::PressKind::DoubleClick = win::press(MAIN_TITLE) {
                if let Some(ui) = weak.upgrade() {
                    let window = ui.window();
                    let next = !window.is_maximized();
                    window.set_maximized(next);
                    println!("[m0] win-maximize double-click maximized={next}");
                }
            }
        });
    }
    ui.on_win_minimize(|| {
        println!("[m0] win-minimize");
        win::minimize(MAIN_TITLE);
    });
    {
        let weak = ui.as_weak();
        ui.on_win_maximize(move || {
            if let Some(ui) = weak.upgrade() {
                let window = ui.window();
                let next = !window.is_maximized();
                window.set_maximized(next);
                println!("[m0] win-maximize maximized={next}");
            }
        });
    }
    {
        let slot = mini_slot.clone();
        ui.on_win_close(move || {
            println!("[m0] win-close");
            if let Some(m) = slot.borrow().as_ref() {
                let _ = m.hide();
            }
            let _ = slint::quit_event_loop();
        });
    }

    // ---------------- 1080p 视频帧计时器 ----------------
    let state = Rc::new(RefCell::new(VideoState::new()));

    {
        let st = state.clone();
        let weak = ui.as_weak();
        ui.on_toggle_video(move || {
            let Some(ui) = weak.upgrade() else { return };
            let running = st.borrow().running;
            if running {
                finish_video(&st, &ui, "手动停止");
            } else {
                start_video(&st, &ui, None, None, false);
            }
        });
    }

    let timer = Timer::default();
    {
        let st = state.clone();
        let weak = ui_weak.clone();
        timer.start(TimerMode::Repeated, Duration::from_millis(TICK_MS), move || {
            let Some(ui) = weak.upgrade() else { return };
            let (running, shift, limit_hit) = {
                let s = st.borrow();
                if !s.running {
                    return;
                }
                let limit_hit = s
                    .session_start
                    .zip(s.limit_secs)
                    .map(|(start, limit)| start.elapsed().as_secs_f64() >= limit)
                    .unwrap_or(false);
                (s.running, ((s.frame_idx as usize) * 12) % FRAME_W, limit_hit)
            };
            let _ = running;

            let t0 = Instant::now();
            let image = {
                let s = st.borrow();
                make_shifted_frame(&s.base, shift)
            };
            ui.set_video_frame(image);
            ui.set_has_frame(true);
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

            let mut s = st.borrow_mut();
            if !s.running {
                return;
            }
            s.frame_idx += 1;
            s.ticks_ms.push(elapsed_ms);

            if limit_hit {
                drop(s);
                finish_video(&st, &ui, "达到设定时长");
                return;
            }

            let now = Instant::now();
            if now.duration_since(s.last_ui_update) >= Duration::from_secs(1) {
                s.last_ui_update = now;
                let frames = s.frame_idx;
                let elapsed = s
                    .session_start
                    .map(|t| t.elapsed().as_secs_f64())
                    .unwrap_or(0.0);
                let ticks = &s.ticks_ms;
                let avg = ticks.iter().sum::<f64>() / ticks.len().max(1) as f64;
                let fps = if elapsed > 0.0 { frames as f64 / elapsed } else { 0.0 };
                ui.set_video_status(format!("运行中 · {:.1} fps", fps).into());
                ui.set_video_log(
                    format!(
                        "运行中… 已渲染 {frames} 帧 / {elapsed:.1}s\n平均 UI 线程耗时 {avg:.2} ms/帧，实测 {fps:.1} fps（目标 30 fps）\n画面：1920×1080 RGBA，8.29 MB/帧；底图预生成，每帧新建缓冲 + 水平循环位移 + 上传 Slint Image。"
                    )
                    .into(),
                );
            }
        });
    }

    // 启动参数：自动开始视频测试 / 自动打开小窗
    if let Some(secs) = autoplay_secs {
        start_video(&state, &ui, Some(secs), stats_path, quit_when_done);
    }
    let mini_open_timer = Timer::default();
    if open_mini_initially {
        let f = open_mini_fn.clone();
        mini_open_timer.start(TimerMode::SingleShot, Duration::from_millis(500), move || {
            f();
        });
    }

    // 自渲染快照（可选）：主窗口 + 小窗
    let snap_timer = Timer::default();
    if let Some(base) = snap_base {
        let weak = ui.as_weak();
        let slot = mini_slot.clone();
        snap_timer.start(TimerMode::SingleShot, Duration::from_millis(snap_delay_ms), move || {
            let Some(ui) = weak.upgrade() else { return };
            snap_to(ui.window(), &base, "");
            if let Some(m) = slot.borrow().as_ref() {
                snap_to(m.window(), &base, "-mini");
                println!(
                    "[m0] mini topmost_check={} mini_rect={:?} main_rect={:?}",
                    win::is_topmost(MINI_TITLE),
                    win::window_rect(MINI_TITLE),
                    win::window_rect(MAIN_TITLE)
                );
            } else if let Some(r) = win::window_rect(MAIN_TITLE) {
                println!("[m0] main_rect={r:?}");
            }
            if quit_after_snap {
                let _ = slint::quit_event_loop();
            }
        });
    }

    // ---------------- M1：启动真实上游加载与事件轮询 ----------------
    app.borrow_mut().request_home(&ui);
    if let Some(q) = init_search_query {
        ui.set_page(2);
        app.borrow_mut().search(&ui, &q);
    }
    if let Some(sid) = init_detail_series {
        app.borrow_mut().open_detail(&ui, &sid);
    }
    if let Some(sid) = init_play_series {
        app.borrow_mut().play_series_direct(&ui, &sid, init_episode_index);
    }

    let poll_timer = Timer::default();
    {
        let st = app.clone();
        let weak = ui.as_weak();
        let slot = mini_slot.clone();
        poll_timer.start(TimerMode::Repeated, Duration::from_millis(16), move || {
            if let Some(ui) = weak.upgrade() {
                st.borrow_mut().poll(&ui);
                if let Some(m) = slot.borrow().as_ref() {
                    m.set_frame(ui.get_player_frame());
                    m.set_has_frame(ui.get_player_has_frame());
                    m.set_paused(ui.get_player_paused());
                    m.set_title_text(ui.get_player_title());
                    m.set_episode_line(ui.get_player_episode_line());
                    m.set_progress(ui.get_player_progress());
                    m.set_time_label(ui.get_player_time_label());
                }
            }
        });
    }

    let result = ui.run();
    drop(poll_timer);
    drop(mini_open_timer);
    drop(snap_timer);
    drop(app);
    result
}
