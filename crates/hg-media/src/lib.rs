//! 媒体能力：spade 解包、ISO-BMFF/CENC-AES-CTR 解密、下载与 FFmpeg 动态库进程内 FFI 解码。
//!
//! 全部为纯 Rust 进程内实现；FFmpeg 动态库通过 `LoadLibraryExW` / `GetProcAddress`
//! 直接调用（不启动 ffmpeg.exe 或本地服务），许可与来源见 `vendor/ffmpeg/THIRD_PARTY_NOTICES.md`。

pub mod ffmpeg;
pub mod fetch;
pub mod mp4;
pub mod spade;

pub use ffmpeg::{open_media, AudioTrack, Ffmpeg, MediaFile, MediaSummary, VideoFrame, AUDIO_CHANNELS, AUDIO_RATE};
pub use fetch::{download_to_file, download_to_file_with_progress, url_summary};
pub use mp4::{copy_plain, decrypt_file, looks_like_mp4, DecryptStats};
pub use spade::{content_key, spade_to_key};

/// crate 名称，供启动自检展示。
pub const CRATE_NAME: &str = "hg-media";
