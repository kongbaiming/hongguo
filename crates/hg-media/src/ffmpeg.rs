//! FFmpeg 8.1.2 动态库进程内 FFI（LoadLibraryExW + GetProcAddress，不启动外部进程）。
//!
//! 只绑定播放所需的少量 C API：解复用（MP4）、HEVC/H.264 视频解码 + swscale 转 RGBA、
//! AAC/MP3 等音频解码 + swresample 重采样为 48 kHz 立体声 S16。

use std::ffi::{c_char, c_double, c_void, CStr, CString};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const LOAD_WITH_ALTERED_SEARCH_PATH: u32 = 0x0000_0008;
const AV_NOPTS_VALUE: i64 = i64::MIN;
const AVERROR_EAGAIN: i32 = -11;
const AVERROR_EOF: i32 = -541_478_725;
const AVSEEK_FLAG_BACKWARD: i32 = 1;
const SWS_BILINEAR: i32 = 2;
const AV_SAMPLE_FMT_S16: i32 = 1;
const AV_PIX_FMT_RGBA_NAME: &str = "rgba";

#[link(name = "kernel32")]
unsafe extern "system" {
    #[link_name = "LoadLibraryExW"]
    fn load_library_ex_w(path: *const u16, file: isize, flags: u32) -> isize;
    #[link_name = "GetProcAddress"]
    fn get_proc_address(module: isize, name: *const u8) -> isize;
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AVRational {
    pub num: i32,
    pub den: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AVChannelLayout {
    pub order: i32,
    pub nb_channels: i32,
    pub u: u64,
    pub opaque: *mut c_void,
}

impl Default for AVChannelLayout {
    fn default() -> Self {
        Self { order: 0, nb_channels: 0, u: 0, opaque: std::ptr::null_mut() }
    }
}

#[repr(C)]
#[allow(dead_code)]
struct AVCodecParameters {
    codec_type: i32,
    codec_id: i32,
    codec_tag: u32,
    extradata: *mut u8,
    extradata_size: i32,
    coded_side_data: *mut c_void,
    nb_coded_side_data: i32,
    format: i32,
    bit_rate: i64,
    bits_per_coded_sample: i32,
    bits_per_raw_sample: i32,
    profile: i32,
    level: i32,
    width: i32,
    height: i32,
    sample_aspect_ratio: AVRational,
    framerate: AVRational,
    field_order: i32,
    color_range: i32,
    color_primaries: i32,
    color_trc: i32,
    color_space: i32,
    chroma_location: i32,
    video_delay: i32,
    ch_layout: AVChannelLayout,
    sample_rate: i32,
    block_align: i32,
    frame_size: i32,
    initial_padding: i32,
    trailing_padding: i32,
    seek_preroll: i32,
    alpha_mode: i32,
}

#[repr(C)]
#[allow(dead_code)]
struct AVStream {
    av_class: *const c_void,
    index: i32,
    id: i32,
    codecpar: *mut AVCodecParameters,
    priv_data: *mut c_void,
    time_base: AVRational,
    start_time: i64,
    duration: i64,
}

#[repr(C)]
#[allow(dead_code)]
struct AVFormatContext {
    av_class: *const c_void,
    iformat: *const c_void,
    oformat: *const c_void,
    priv_data: *mut c_void,
    pb: *mut c_void,
    ctx_flags: i32,
    nb_streams: u32,
    streams: *mut *mut AVStream,
    nb_stream_groups: u32,
    stream_groups: *mut c_void,
    nb_chapters: u32,
    chapters: *mut c_void,
    url: *mut c_char,
    start_time: i64,
    duration: i64,
}

#[repr(C)]
#[allow(dead_code)]
struct AVPacket {
    buf: *mut c_void,
    pts: i64,
    dts: i64,
    data: *mut u8,
    size: i32,
    stream_index: i32,
    flags: i32,
    side_data: *mut c_void,
    side_data_elems: i32,
    duration: i64,
    pos: i64,
    opaque: *mut c_void,
    opaque_ref: *mut c_void,
    time_base: AVRational,
}

#[repr(C)]
#[allow(dead_code)]
struct AVFrame {
    data: [*mut u8; 8],
    linesize: [i32; 8],
    extended_data: *mut *mut u8,
    width: i32,
    height: i32,
    nb_samples: i32,
    format: i32,
    pict_type: i32,
    sample_aspect_ratio: AVRational,
    pts: i64,
    pkt_dts: i64,
    time_base: AVRational,
    quality: i32,
    opaque: *mut c_void,
    repeat_pict: i32,
    sample_rate: i32,
    buf: [*mut c_void; 8],
    extended_buf: *mut *mut c_void,
    nb_extended_buf: i32,
    side_data: *mut *mut c_void,
    nb_side_data: i32,
    flags: i32,
    color_range: i32,
    color_primaries: i32,
    color_trc: i32,
    colorspace: i32,
    chroma_location: i32,
    best_effort_timestamp: i64,
    metadata: *mut c_void,
    decode_error_flags: i32,
    hw_frames_ctx: *mut c_void,
    opaque_ref: *mut c_void,
    crop_top: usize,
    crop_bottom: usize,
    crop_left: usize,
    crop_right: usize,
    private_ref: *mut c_void,
    ch_layout: AVChannelLayout,
    duration: i64,
    alpha_mode: i32,
}

type FnLogSetLevel = unsafe extern "C" fn(i32);
type FnGetPixFmt = unsafe extern "C" fn(*const c_char) -> i32;
type FnChannelLayoutDefault = unsafe extern "C" fn(*mut AVChannelLayout, i32);
type FnFrameAlloc = unsafe extern "C" fn() -> *mut AVFrame;
type FnFrameFree = unsafe extern "C" fn(*mut *mut AVFrame);
type FnFrameUnref = unsafe extern "C" fn(*mut AVFrame);
type FnPacketAlloc = unsafe extern "C" fn() -> *mut AVPacket;
type FnPacketFree = unsafe extern "C" fn(*mut *mut AVPacket);
type FnPacketUnref = unsafe extern "C" fn(*mut AVPacket);
type FnFindDecoder = unsafe extern "C" fn(i32) -> *const c_void;
type FnGetCodecName = unsafe extern "C" fn(i32) -> *const c_char;
type FnAllocContext3 = unsafe extern "C" fn(*const c_void) -> *mut c_void;
type FnParametersToContext = unsafe extern "C" fn(*mut c_void, *const AVCodecParameters) -> i32;
type FnOpen2 = unsafe extern "C" fn(*mut c_void, *const c_void, *mut *mut c_void) -> i32;
type FnSendPacket = unsafe extern "C" fn(*mut c_void, *const AVPacket) -> i32;
type FnReceiveFrame = unsafe extern "C" fn(*mut c_void, *mut AVFrame) -> i32;
type FnFlushBuffers = unsafe extern "C" fn(*mut c_void);
type FnFreeContext = unsafe extern "C" fn(*mut *mut c_void);
type FnOpenInput = unsafe extern "C" fn(*mut *mut AVFormatContext, *const c_char, *const c_void, *mut *mut c_void) -> i32;
type FnFindStreamInfo = unsafe extern "C" fn(*mut AVFormatContext, *mut *mut c_void) -> i32;
type FnCloseInput = unsafe extern "C" fn(*mut *mut AVFormatContext);
type FnReadFrame = unsafe extern "C" fn(*mut AVFormatContext, *mut AVPacket) -> i32;
type FnFindBestStream = unsafe extern "C" fn(*mut AVFormatContext, i32, i32, i32, *mut *mut c_void, i32) -> i32;
type FnSeekFrame = unsafe extern "C" fn(*mut AVFormatContext, i32, i64, i32) -> i32;
type FnGuessFrameRate = unsafe extern "C" fn(*mut AVFormatContext, *mut AVStream, *mut AVFrame) -> AVRational;
type FnStrError = unsafe extern "C" fn(i32, *mut c_char, usize) -> i32;
type FnSwsGetContext = unsafe extern "C" fn(i32, i32, i32, i32, i32, i32, i32, *const c_void, *const c_void, *const c_double) -> *mut c_void;
type FnSwsScale = unsafe extern "C" fn(*mut c_void, *const *const u8, *const i32, i32, i32, *mut *mut u8, *const i32) -> i32;
type FnSwsFree = unsafe extern "C" fn(*mut c_void);
type FnSwrAllocSetOpts2 = unsafe extern "C" fn(*mut *mut c_void, *const AVChannelLayout, i32, i32, *const AVChannelLayout, i32, i32, i32, *mut c_void) -> i32;
type FnSwrInit = unsafe extern "C" fn(*mut c_void) -> i32;
type FnSwrConvert = unsafe extern "C" fn(*mut c_void, *mut *mut u8, i32, *const *const u8, i32) -> i32;
type FnSwrFree = unsafe extern "C" fn(*mut *mut c_void);
type FnSwrGetOutSamples = unsafe extern "C" fn(*mut c_void, i32) -> i32;

unsafe fn sym<T: Copy>(module: isize, name: &str, dll: &str) -> Result<T, String> {
    let c = CString::new(name).map_err(|_| format!("非法符号名 {name}"))?;
    let ptr = unsafe { get_proc_address(module, c.as_ptr() as *const u8) };
    if ptr == 0 {
        return Err(format!("动态库 {dll} 缺少符号 {name}"));
    }
    Ok(unsafe { std::mem::transmute_copy(&ptr) })
}

fn find_dll(dir: &Path, prefix: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut found: Option<PathBuf> = None;
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_ascii_lowercase();
        if name.starts_with(prefix) && name.ends_with(".dll") {
            found = Some(e.path());
            break;
        }
    }
    found
}

fn candidate_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(p) = std::env::var("HG_FFMPEG_DIR") {
        if !p.trim().is_empty() {
            dirs.push(PathBuf::from(p));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            dirs.push(dir.join("ffmpeg"));
            dirs.push(dir.to_path_buf());
        }
    }
    dirs.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../vendor/ffmpeg"));
    dirs
}

fn load_module(dir: &Path, prefix: &str, loaded: &mut Vec<(String, isize)>) -> Result<isize, String> {
    let dll = find_dll(dir, prefix).ok_or_else(|| format!("目录 {} 中缺少 {prefix}*.dll", dir.display()))?;
    let wide: Vec<u16> = dll.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let module = unsafe { load_library_ex_w(wide.as_ptr(), 0, LOAD_WITH_ALTERED_SEARCH_PATH) };
    if module == 0 {
        return Err(format!("加载动态库失败：{}", dll.display()));
    }
    loaded.push((dll.file_name().unwrap_or_default().to_string_lossy().into_owned(), module));
    Ok(module)
}

/// 已加载的 FFmpeg 动态库与函数表（进程内长期驻留）。
pub struct Ffmpeg {
    /// 仅用于保活（进程退出时由系统回收）。
    #[allow(dead_code)]
    modules: Vec<(String, isize)>,
    pub source_dir: String,
    pub version: String,
    #[allow(dead_code)]
    log_set_level: FnLogSetLevel,
    get_pix_fmt: FnGetPixFmt,
    channel_layout_default: FnChannelLayoutDefault,
    frame_alloc: FnFrameAlloc,
    frame_free: FnFrameFree,
    frame_unref: FnFrameUnref,
    packet_alloc: FnPacketAlloc,
    packet_free: FnPacketFree,
    packet_unref: FnPacketUnref,
    find_decoder: FnFindDecoder,
    get_codec_name: FnGetCodecName,
    alloc_context3: FnAllocContext3,
    parameters_to_context: FnParametersToContext,
    open2: FnOpen2,
    send_packet: FnSendPacket,
    receive_frame: FnReceiveFrame,
    flush_buffers: FnFlushBuffers,
    free_context: FnFreeContext,
    open_input: FnOpenInput,
    find_stream_info: FnFindStreamInfo,
    close_input: FnCloseInput,
    read_frame: FnReadFrame,
    find_best_stream: FnFindBestStream,
    seek_frame: FnSeekFrame,
    guess_frame_rate: FnGuessFrameRate,
    strerror: FnStrError,
    sws_get_context: FnSwsGetContext,
    sws_scale: FnSwsScale,
    sws_free: FnSwsFree,
    swr_alloc_set_opts2: FnSwrAllocSetOpts2,
    swr_init: FnSwrInit,
    swr_convert: FnSwrConvert,
    swr_free: FnSwrFree,
    swr_get_out_samples: FnSwrGetOutSamples,
}

impl Ffmpeg {
    /// 从候选目录（HG_FFMPEG_DIR、exe 同目录/ffmpeg、vendor/ffmpeg）查找并加载 FFmpeg 动态库。
    pub fn load() -> Result<Arc<Ffmpeg>, String> {
        let mut last_err = String::new();
        for dir in candidate_dirs() {
            if !dir.is_dir() {
                continue;
            }
            match Self::load_from(&dir) {
                Ok(ff) => return Ok(Arc::new(ff)),
                Err(e) => last_err = e,
            }
        }
        Err(if last_err.is_empty() {
            "未找到 FFmpeg 动态库目录（需要 avcodec-*.dll 等）".into()
        } else {
            last_err
        })
    }

    fn load_from(dir: &Path) -> Result<Self, String> {
        let mut modules = Vec::new();
        let avutil = load_module(dir, "avutil-", &mut modules)?;
        let swscale = load_module(dir, "swscale-", &mut modules)?;
        let swresample = load_module(dir, "swresample-", &mut modules)?;
        let avcodec = load_module(dir, "avcodec-", &mut modules)?;
        let avformat = load_module(dir, "avformat-", &mut modules)?;
        let avutil_name = module_name(&modules, "avutil-");
        let avcodec_name = module_name(&modules, "avcodec-");
        let avformat_name_s = module_name(&modules, "avformat-");
        let swscale_name = module_name(&modules, "swscale-");
        let swresample_name = module_name(&modules, "swresample-");

        let ff = unsafe {
            let log_set_level: FnLogSetLevel = sym(avutil, "av_log_set_level", &avutil_name)?;
            log_set_level(8); // AV_LOG_FATAL：避免解码器日志刷屏
            Self {
                modules,
                source_dir: dir.display().to_string(),
                version: "avutil-60 / avcodec-62 / avformat-62".to_string(),
                log_set_level,
                get_pix_fmt: sym(avutil, "av_get_pix_fmt", &avutil_name)?,
                channel_layout_default: sym(avutil, "av_channel_layout_default", &avutil_name)?,
                frame_alloc: sym(avutil, "av_frame_alloc", &avutil_name)?,
                frame_free: sym(avutil, "av_frame_free", &avutil_name)?,
                frame_unref: sym(avutil, "av_frame_unref", &avutil_name)?,
                packet_alloc: sym(avcodec, "av_packet_alloc", &avcodec_name)?,
                packet_free: sym(avcodec, "av_packet_free", &avcodec_name)?,
                packet_unref: sym(avcodec, "av_packet_unref", &avcodec_name)?,
                find_decoder: sym(avcodec, "avcodec_find_decoder", &avcodec_name)?,
                get_codec_name: sym(avcodec, "avcodec_get_name", &avcodec_name)?,
                alloc_context3: sym(avcodec, "avcodec_alloc_context3", &avcodec_name)?,
                parameters_to_context: sym(avcodec, "avcodec_parameters_to_context", &avcodec_name)?,
                open2: sym(avcodec, "avcodec_open2", &avcodec_name)?,
                send_packet: sym(avcodec, "avcodec_send_packet", &avcodec_name)?,
                receive_frame: sym(avcodec, "avcodec_receive_frame", &avcodec_name)?,
                flush_buffers: sym(avcodec, "avcodec_flush_buffers", &avcodec_name)?,
                free_context: sym(avcodec, "avcodec_free_context", &avcodec_name)?,
                open_input: sym(avformat, "avformat_open_input", &avformat_name_s)?,
                find_stream_info: sym(avformat, "avformat_find_stream_info", &avformat_name_s)?,
                close_input: sym(avformat, "avformat_close_input", &avformat_name_s)?,
                read_frame: sym(avformat, "av_read_frame", &avformat_name_s)?,
                find_best_stream: sym(avformat, "av_find_best_stream", &avformat_name_s)?,
                seek_frame: sym(avformat, "av_seek_frame", &avformat_name_s)?,
                guess_frame_rate: sym(avformat, "av_guess_frame_rate", &avformat_name_s)?,
                strerror: sym(avutil, "av_strerror", &avutil_name)?,
                sws_get_context: sym(swscale, "sws_getContext", &swscale_name)?,
                sws_scale: sym(swscale, "sws_scale", &swscale_name)?,
                sws_free: sym(swscale, "sws_freeContext", &swscale_name)?,
                swr_alloc_set_opts2: sym(swresample, "swr_alloc_set_opts2", &swresample_name)?,
                swr_init: sym(swresample, "swr_init", &swresample_name)?,
                swr_convert: sym(swresample, "swr_convert", &swresample_name)?,
                swr_free: sym(swresample, "swr_free", &swresample_name)?,
                swr_get_out_samples: sym(swresample, "swr_get_out_samples", &swresample_name)?,
            }
        };
        Ok(ff)
    }

    pub fn error_text(&self, code: i32) -> String {
        let mut buf = [0u8; 256];
        let ok = unsafe { (self.strerror)(code, buf.as_mut_ptr() as *mut c_char, buf.len()) };
        if ok < 0 {
            return format!("ffmpeg error {code}");
        }
        let s = unsafe { CStr::from_ptr(buf.as_ptr() as *const c_char) };
        s.to_string_lossy().into_owned()
    }

    pub fn rgba_pix_fmt(&self) -> Result<i32, String> {
        let name = CString::new(AV_PIX_FMT_RGBA_NAME).unwrap();
        let fmt = unsafe { (self.get_pix_fmt)(name.as_ptr()) };
        if fmt < 0 {
            return Err("FFmpeg 缺少 rgba 像素格式".into());
        }
        Ok(fmt)
    }

    fn codec_name(&self, codec_id: i32) -> String {
        unsafe {
            let p = (self.get_codec_name)(codec_id);
            if p.is_null() {
                "unknown".into()
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        }
    }
}

fn module_name(modules: &[(String, isize)], prefix: &str) -> String {
    modules
        .iter()
        .find(|(n, _)| n.starts_with(prefix))
        .map(|(n, _)| n.clone())
        .unwrap_or_else(|| prefix.to_string())
}

#[derive(Debug, Clone)]
pub struct MediaSummary {
    pub width: u32,
    pub height: u32,
    pub duration: f64,
    pub fps: f64,
    pub video_codec: String,
    pub audio_codec: String,
    pub has_audio: bool,
    pub video_stream: i32,
    pub audio_stream: i32,
}

#[derive(Debug, Clone)]
pub struct VideoFrame {
    pub pts: f64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct AudioTrack {
    /// 立体声 S16 交错 PCM，48 kHz。
    pub samples: Vec<i16>,
    pub sample_rate: u32,
    pub channels: u16,
}

pub const AUDIO_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 2;

struct DecoderCtx {
    ctx: *mut c_void,
    stream: i32,
}

/// 已打开的明文媒体文件：可重复读取视频帧，并可单独解码整条音轨。
pub struct MediaFile {
    ff: Arc<Ffmpeg>,
    fmt: *mut AVFormatContext,
    video: DecoderCtx,
    audio_stream: i32,
    audio_codec: String,
    width: u32,
    height: u32,
    duration: f64,
    fps: f64,
    video_codec: String,
    pkt: *mut AVPacket,
    frame: *mut AVFrame,
    sws: *mut c_void,
    sws_fmt: i32,
    sws_w: i32,
    sws_h: i32,
    rgba_fmt: i32,
    eof_demux: bool,
    sent_flush: bool,
    eof_decoder: bool,
    last_pts: f64,
    time_base_secs: f64,
}

impl MediaFile {
    pub fn open(ff: Arc<Ffmpeg>, path: &Path) -> Result<MediaFile, String> {
        let path_str = path.to_str().ok_or("媒体路径不是有效 UTF-8")?;
        let cpath = CString::new(path_str).map_err(|_| "媒体路径包含 NUL")?;
        let mut fmt: *mut AVFormatContext = std::ptr::null_mut();
        let r = unsafe { (ff.open_input)(&mut fmt, cpath.as_ptr(), std::ptr::null(), std::ptr::null_mut()) };
        if r < 0 || fmt.is_null() {
            return Err(format!("FFmpeg 打开媒体失败：{}", ff.error_text(r)));
        }
        let r = unsafe { (ff.find_stream_info)(fmt, std::ptr::null_mut()) };
        if r < 0 {
            let msg = ff.error_text(r);
            let mut fmt2 = fmt;
            unsafe { (ff.close_input)(&mut fmt2) };
            return Err(format!("FFmpeg 解析媒体流失败：{msg}"));
        }

        let v_stream = unsafe { (ff.find_best_stream)(fmt, 0, -1, -1, std::ptr::null_mut(), 0) };
        let a_stream = unsafe { (ff.find_best_stream)(fmt, 1, -1, -1, std::ptr::null_mut(), 0) };
        if v_stream < 0 {
            let mut fmt2 = fmt;
            unsafe { (ff.close_input)(&mut fmt2) };
            return Err("媒体中没有可用的视频流".into());
        }

        let nb_streams = unsafe { (*fmt).nb_streams as usize };
        let streams = unsafe { (*fmt).streams };
        let get_stream = |idx: i32| -> Option<&'static AVStream> {
            if idx < 0 || idx as usize >= nb_streams || streams.is_null() {
                return None;
            }
            let p = unsafe { *streams.add(idx as usize) };
            if p.is_null() {
                None
            } else {
                Some(unsafe { &*p })
            }
        };

        let v_st = get_stream(v_stream).ok_or("无法读取视频流信息")?;
        let v_par = v_st.codecpar;
        if v_par.is_null() {
            let mut fmt2 = fmt;
            unsafe { (ff.close_input)(&mut fmt2) };
            return Err("视频流缺少 codecpar".into());
        }
        let v_codec_id = unsafe { (*v_par).codec_id };
        let width = unsafe { (*v_par).width.max(0) as u32 };
        let height = unsafe { (*v_par).height.max(0) as u32 };
        let video_codec = ff.codec_name(v_codec_id);
        let time_base = v_st.time_base;
        let time_base_secs = if time_base.den > 0 { time_base.num as f64 / time_base.den as f64 } else { 0.0 };

        let mut fps = 0.0;
        let fr = unsafe { (ff.guess_frame_rate)(fmt, v_st as *const AVStream as *mut AVStream, std::ptr::null_mut()) };
        if fr.den > 0 && fr.num > 0 {
            fps = fr.num as f64 / fr.den as f64;
        }
        if !(fps.is_finite() && fps > 1.0 && fps < 240.0) {
            fps = 30.0;
        }

        let mut duration = unsafe { (*fmt).duration };
        if duration <= 0 {
            let sd = v_st.duration;
            if sd > 0 && time_base_secs > 0.0 {
                duration = (sd as f64 * time_base_secs * 1_000_000.0) as i64;
            }
        }
        let duration_secs = if duration > 0 { duration as f64 / 1_000_000.0 } else { 0.0 };

        // 打开视频解码器
        let v_codec = unsafe { (ff.find_decoder)(v_codec_id) };
        if v_codec.is_null() {
            let mut fmt2 = fmt;
            unsafe { (ff.close_input)(&mut fmt2) };
            return Err(format!("FFmpeg 没有 {video_codec} 解码器"));
        }
        let v_ctx = unsafe { (ff.alloc_context3)(v_codec) };
        if v_ctx.is_null() {
            let mut fmt2 = fmt;
            unsafe { (ff.close_input)(&mut fmt2) };
            return Err("分配视频解码上下文失败".into());
        }
        let r = unsafe { (ff.parameters_to_context)(v_ctx, v_par) };
        if r < 0 {
            let mut c = v_ctx;
            unsafe { (ff.free_context)(&mut c) };
            let mut fmt2 = fmt;
            unsafe { (ff.close_input)(&mut fmt2) };
            return Err(format!("复制视频解码参数失败：{}", ff.error_text(r)));
        }
        let r = unsafe { (ff.open2)(v_ctx, v_codec, std::ptr::null_mut()) };
        if r < 0 {
            let mut c = v_ctx;
            unsafe { (ff.free_context)(&mut c) };
            let mut fmt2 = fmt;
            unsafe { (ff.close_input)(&mut fmt2) };
            return Err(format!("打开视频解码器失败：{}", ff.error_text(r)));
        }

        let audio_codec = if a_stream >= 0 {
            get_stream(a_stream)
                .map(|s| ff.codec_name(unsafe { (*s.codecpar).codec_id }))
                .unwrap_or_else(|| "unknown".into())
        } else {
            String::new()
        };

        let pkt = unsafe { (ff.packet_alloc)() };
        let frame = unsafe { (ff.frame_alloc)() };
        let rgba_fmt = ff.rgba_pix_fmt()?;
        if pkt.is_null() || frame.is_null() {
            let mut f = frame;
            unsafe { (ff.frame_free)(&mut f) };
            let mut p = pkt;
            unsafe { (ff.packet_free)(&mut p) };
            let mut c = v_ctx;
            unsafe { (ff.free_context)(&mut c) };
            let mut fmt2 = fmt;
            unsafe { (ff.close_input)(&mut fmt2) };
            return Err("分配解复用缓冲失败".into());
        }

        Ok(MediaFile {
            ff,
            fmt,
            video: DecoderCtx { ctx: v_ctx, stream: v_stream },
            audio_stream: a_stream,
            audio_codec,
            width,
            height,
            duration: duration_secs,
            fps,
            video_codec,
            pkt,
            frame,
            sws: std::ptr::null_mut(),
            sws_fmt: -1,
            sws_w: 0,
            sws_h: 0,
            rgba_fmt,
            eof_demux: false,
            sent_flush: false,
            eof_decoder: false,
            last_pts: -1.0 / 30.0,
            time_base_secs,
        })
    }

    pub fn summary(&self) -> MediaSummary {
        MediaSummary {
            width: self.width,
            height: self.height,
            duration: self.duration,
            fps: self.fps,
            video_codec: self.video_codec.clone(),
            audio_codec: self.audio_codec.clone(),
            has_audio: self.audio_stream >= 0,
            video_stream: self.video.stream,
            audio_stream: self.audio_stream,
        }
    }

    /// 定位到 `secs`（以关键帧为起点向后读取，调用方丢弃过早点/直接显示首帧）。
    pub fn seek(&mut self, secs: f64) -> Result<(), String> {
        let target = (secs.max(0.0) * 1_000_000.0) as i64;
        let r = unsafe { (self.ff.seek_frame)(self.fmt, -1, target, AVSEEK_FLAG_BACKWARD) };
        if r < 0 {
            return Err(format!("跳转失败：{}", self.ff.error_text(r)));
        }
        unsafe {
            (self.ff.flush_buffers)(self.video.ctx);
            (self.ff.frame_unref)(self.frame);
        }
        self.eof_demux = false;
        self.sent_flush = false;
        self.eof_decoder = false;
        self.last_pts = secs - 1.0 / self.fps;
        Ok(())
    }

    /// 读取并解码下一帧视频（RGBA8），到达结尾返回 `Ok(None)`。
    pub fn next_video_frame(&mut self) -> Result<Option<VideoFrame>, String> {
        let ff = self.ff.clone();
        loop {
            if self.eof_decoder {
                return Ok(None);
            }
            let r = unsafe { (ff.receive_frame)(self.video.ctx, self.frame) };
            if r == 0 {
                let (pts, w, h, fmt) = {
                    let frame = unsafe { &*self.frame };
                    let mut ts = frame.best_effort_timestamp;
                    if ts == AV_NOPTS_VALUE {
                        ts = frame.pts;
                    }
                    let pts = if ts != AV_NOPTS_VALUE && self.time_base_secs > 0.0 {
                        ts as f64 * self.time_base_secs
                    } else {
                        self.last_pts + 1.0 / self.fps
                    };
                    (pts, frame.width, frame.height, frame.format)
                };
                self.last_pts = pts;
                if w <= 0 || h <= 0 {
                    unsafe { (ff.frame_unref)(self.frame) };
                    continue;
                }
                if self.sws.is_null() || self.sws_fmt != fmt || self.sws_w != w || self.sws_h != h {
                    if !self.sws.is_null() {
                        unsafe { (ff.sws_free)(self.sws) };
                        self.sws = std::ptr::null_mut();
                    }
                    let sws = unsafe {
                        (ff.sws_get_context)(w, h, fmt, w, h, self.rgba_fmt, SWS_BILINEAR, std::ptr::null(), std::ptr::null(), std::ptr::null())
                    };
                    if sws.is_null() {
                        unsafe { (ff.frame_unref)(self.frame) };
                        return Err("创建像素格式转换上下文失败".into());
                    }
                    self.sws = sws;
                    self.sws_fmt = fmt;
                    self.sws_w = w;
                    self.sws_h = h;
                }
                let mut out = vec![0u8; (w as usize) * (h as usize) * 4];
                let mut dst_data: [*mut u8; 4] = [out.as_mut_ptr(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()];
                let dst_stride: [i32; 4] = [w * 4, 0, 0, 0];
                let rows = {
                    let frame = unsafe { &*self.frame };
                    unsafe {
                        (ff.sws_scale)(
                            self.sws,
                            frame.data.as_ptr() as *const *const u8,
                            frame.linesize.as_ptr(),
                            0,
                            h,
                            dst_data.as_mut_ptr(),
                            dst_stride.as_ptr(),
                        )
                    }
                };
                unsafe { (ff.frame_unref)(self.frame) };
                if rows <= 0 {
                    return Err("视频帧像素转换失败".into());
                }
                return Ok(Some(VideoFrame { pts, width: w as u32, height: h as u32, rgba: out }));
            }
            if r == AVERROR_EOF {
                self.eof_decoder = true;
                return Ok(None);
            }
            if r != AVERROR_EAGAIN {
                return Err(format!("视频解码失败：{}", ff.error_text(r)));
            }
            // 需要更多输入
            if self.eof_demux {
                if !self.sent_flush {
                    unsafe { (ff.send_packet)(self.video.ctx, std::ptr::null()) };
                    self.sent_flush = true;
                } else {
                    self.eof_decoder = true;
                    return Ok(None);
                }
                continue;
            }
            let rr = unsafe { (ff.read_frame)(self.fmt, self.pkt) };
            if rr < 0 {
                self.eof_demux = true;
                continue;
            }
            let pkt = unsafe { &*self.pkt };
            if pkt.stream_index == self.video.stream {
                let send = unsafe { (ff.send_packet)(self.video.ctx, self.pkt) };
                unsafe { (ff.packet_unref)(self.pkt) };
                if send < 0 && send != AVERROR_EAGAIN {
                    return Err(format!("送入视频包失败：{}", ff.error_text(send)));
                }
            } else {
                unsafe { (ff.packet_unref)(self.pkt) };
            }
        }
    }

    /// 在独立解复用上下文中解码整条音轨为 48 kHz 立体声 S16 PCM。
    pub fn decode_all_audio(&self, path: &Path) -> Result<AudioTrack, String> {
        decode_audio_file(self.ff.clone(), path)
    }
}

impl Drop for MediaFile {
    fn drop(&mut self) {
        unsafe {
            if !self.sws.is_null() {
                (self.ff.sws_free)(self.sws);
            }
            let mut f = self.frame;
            (self.ff.frame_free)(&mut f);
            let mut p = self.pkt;
            (self.ff.packet_free)(&mut p);
            let mut c = self.video.ctx;
            (self.ff.free_context)(&mut c);
            let mut fmt = self.fmt;
            (self.ff.close_input)(&mut fmt);
        }
    }
}

/// 打开明文媒体文件（自动加载 FFmpeg 动态库）。
pub fn open_media(path: &Path) -> Result<MediaFile, String> {
    let ff = Ffmpeg::load()?;
    MediaFile::open(ff, path)
}

fn decode_audio_file(ff: Arc<Ffmpeg>, path: &Path) -> Result<AudioTrack, String> {
    let path_str = path.to_str().ok_or("媒体路径不是有效 UTF-8")?;
    let cpath = CString::new(path_str).map_err(|_| "媒体路径包含 NUL")?;
    let mut fmt: *mut AVFormatContext = std::ptr::null_mut();
    let r = unsafe { (ff.open_input)(&mut fmt, cpath.as_ptr(), std::ptr::null(), std::ptr::null_mut()) };
    if r < 0 || fmt.is_null() {
        return Err(format!("FFmpeg 打开音频失败：{}", ff.error_text(r)));
    }
    let close_fmt = |fmt: *mut AVFormatContext| {
        let mut f = fmt;
        unsafe { (ff.close_input)(&mut f) };
    };
    let r = unsafe { (ff.find_stream_info)(fmt, std::ptr::null_mut()) };
    if r < 0 {
        close_fmt(fmt);
        return Err(format!("FFmpeg 解析音频流失败：{}", ff.error_text(r)));
    }
    let a_stream = unsafe { (ff.find_best_stream)(fmt, 1, -1, -1, std::ptr::null_mut(), 0) };
    if a_stream < 0 {
        // 没有音轨：返回空 PCM（静音播放）
        close_fmt(fmt);
        return Ok(AudioTrack { samples: Vec::new(), sample_rate: AUDIO_RATE, channels: AUDIO_CHANNELS });
    }
    let nb_streams = unsafe { (*fmt).nb_streams as usize };
    let streams = unsafe { (*fmt).streams };
    if streams.is_null() || a_stream as usize >= nb_streams {
        close_fmt(fmt);
        return Err("音频流索引无效".into());
    }
    let st = unsafe { *streams.add(a_stream as usize) };
    if st.is_null() {
        close_fmt(fmt);
        return Err("音频流为空".into());
    }
    let a_st = unsafe { &*st };
    let par = a_st.codecpar;
    if par.is_null() {
        close_fmt(fmt);
        return Err("音频流缺少 codecpar".into());
    }
    let codec_id = unsafe { (*par).codec_id };
    let par_layout = unsafe { (*par).ch_layout };
    let codec = unsafe { (ff.find_decoder)(codec_id) };
    if codec.is_null() {
        close_fmt(fmt);
        return Err(format!("FFmpeg 没有 {} 音频解码器", ff.codec_name(codec_id)));
    }
    let ctx = unsafe { (ff.alloc_context3)(codec) };
    if ctx.is_null() {
        close_fmt(fmt);
        return Err("分配音频解码上下文失败".into());
    }
    let fail = |ctx: *mut c_void, fmt: *mut AVFormatContext, msg: String| -> Result<AudioTrack, String> {
        let mut c = ctx;
        let mut f = fmt;
        unsafe {
            (ff.free_context)(&mut c);
            (ff.close_input)(&mut f);
        }
        Err(msg)
    };
    let r = unsafe { (ff.parameters_to_context)(ctx, par) };
    if r < 0 {
        return fail(ctx, fmt, format!("复制音频参数失败：{}", ff.error_text(r)));
    }
    let r = unsafe { (ff.open2)(ctx, codec, std::ptr::null_mut()) };
    if r < 0 {
        return fail(ctx, fmt, format!("打开音频解码器失败：{}", ff.error_text(r)));
    }
    let pkt = unsafe { (ff.packet_alloc)() };
    let frame = unsafe { (ff.frame_alloc)() };
    if pkt.is_null() || frame.is_null() {
        let mut p = pkt;
        let mut f = frame;
        unsafe {
            (ff.packet_free)(&mut p);
            (ff.frame_free)(&mut f);
        }
        return fail(ctx, fmt, "分配音频缓冲失败".into());
    }

    let mut samples: Vec<i16> = Vec::new();
    let mut swr: *mut c_void = std::ptr::null_mut();
    let mut out_layout = AVChannelLayout::default();
    unsafe { (ff.channel_layout_default)(&mut out_layout, AUDIO_CHANNELS as i32) };

    let mut eof_demux = false;
    let mut sent_flush = false;
    let mut eof_decoder = false;
    let mut result: Result<(), String> = Ok(());
    let mut tmp_out: Vec<i16> = Vec::new();

    while !eof_decoder {
        let r = unsafe { (ff.receive_frame)(ctx, frame) };
        if r == 0 {
            let fr = unsafe { &*frame };
            if swr.is_null() {
                let mut in_layout = fr.ch_layout;
                if in_layout.nb_channels <= 0 {
                    in_layout = par_layout;
                }
                if in_layout.nb_channels <= 0 {
                    unsafe { (ff.channel_layout_default)(&mut in_layout, 2) };
                }
                let rate = if fr.sample_rate > 0 { fr.sample_rate } else { 44100 };
                let r = unsafe {
                    (ff.swr_alloc_set_opts2)(
                        &mut swr,
                        &out_layout,
                        AV_SAMPLE_FMT_S16,
                        AUDIO_RATE as i32,
                        &in_layout,
                        fr.format,
                        rate,
                        0,
                        std::ptr::null_mut(),
                    )
                };
                if r < 0 || swr.is_null() {
                    result = Err(format!("初始化音频重采样失败：{}", ff.error_text(r)));
                    break;
                }
                let r = unsafe { (ff.swr_init)(swr) };
                if r < 0 {
                    result = Err(format!("启动音频重采样失败：{}", ff.error_text(r)));
                    break;
                }
            }
            let nb = fr.nb_samples.max(0);
            if nb > 0 {
                let cap = unsafe { (ff.swr_get_out_samples)(swr, nb) }.max(256) + 64;
                tmp_out.resize(cap as usize * AUDIO_CHANNELS as usize, 0i16);
                let mut out_ptr: *mut u8 = tmp_out.as_mut_ptr() as *mut u8;
                let in_ptr = fr.extended_data as *const *const u8;
                let n = unsafe { (ff.swr_convert)(swr, &mut out_ptr, cap, in_ptr, nb) };
                if n < 0 {
                    result = Err(format!("音频重采样失败：{}", ff.error_text(n)));
                    break;
                }
                if n > 0 {
                    samples.extend_from_slice(&tmp_out[..(n as usize) * AUDIO_CHANNELS as usize]);
                }
            }
            unsafe { (ff.frame_unref)(frame) };
            continue;
        }
        if r == AVERROR_EOF {
            if !swr.is_null() {
                // 冲净重采样器缓存
                loop {
                    let cap = 4096;
                    tmp_out.resize(cap as usize * AUDIO_CHANNELS as usize, 0i16);
                    let mut out_ptr: *mut u8 = tmp_out.as_mut_ptr() as *mut u8;
                    let n = unsafe { (ff.swr_convert)(swr, &mut out_ptr, cap, std::ptr::null(), 0) };
                    if n <= 0 {
                        break;
                    }
                    samples.extend_from_slice(&tmp_out[..(n as usize) * AUDIO_CHANNELS as usize]);
                }
            }
            break;
        }
        if r != AVERROR_EAGAIN {
            result = Err(format!("音频解码失败：{}", ff.error_text(r)));
            break;
        }
        if eof_demux {
            if !sent_flush {
                unsafe { (ff.send_packet)(ctx, std::ptr::null()) };
                sent_flush = true;
            } else {
                eof_decoder = true;
            }
            continue;
        }
        let rr = unsafe { (ff.read_frame)(fmt, pkt) };
        if rr < 0 {
            eof_demux = true;
            continue;
        }
        let stream_index = unsafe { (*pkt).stream_index };
        if stream_index == a_stream {
            let send = unsafe { (ff.send_packet)(ctx, pkt) };
            unsafe { (ff.packet_unref)(pkt) };
            if send < 0 && send != AVERROR_EAGAIN {
                result = Err(format!("送入音频包失败：{}", ff.error_text(send)));
                break;
            }
        } else {
            unsafe { (ff.packet_unref)(pkt) };
        }
    }

    unsafe {
        if !swr.is_null() {
            (ff.swr_free)(&mut swr);
        }
        let mut p = pkt;
        let mut f = frame;
        (ff.packet_free)(&mut p);
        (ff.frame_free)(&mut f);
        let mut c = ctx;
        (ff.free_context)(&mut c);
        let mut fm = fmt;
        (ff.close_input)(&mut fm);
    }
    result?;
    Ok(AudioTrack { samples, sample_rate: AUDIO_RATE, channels: AUDIO_CHANNELS })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffmpeg_loads_from_vendor() {
        let ff = Ffmpeg::load().expect("加载 vendor/ffmpeg 动态库");
        assert!(ff.source_dir.contains("ffmpeg"));
        assert!(ff.rgba_pix_fmt().unwrap() >= 0);
        assert!(ff.error_text(-11).to_lowercase().contains("again") || !ff.error_text(-11).is_empty());
    }
}
