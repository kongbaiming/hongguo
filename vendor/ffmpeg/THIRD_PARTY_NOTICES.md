# FFmpeg 动态库（vendor/ffmpeg）

- 文件：FFmpeg 8.1.2 Windows x86_64 动态库（`avutil-60`、`avcodec-62`、`avformat-62`、`swscale-9`、`swresample-6` 及其编解码依赖 DLL，共 25 个）。
- 来源：PyAV-Org/pyav-ffmpeg 8.1.2-1（提交 a71bf9279f7a4659154b68ba6783e89be460bcd5）构建产物；
  上游源码 <https://ffmpeg.org/releases/ffmpeg-8.1.2.tar.xz>。
- 许可：FFmpeg 库主体为 **LGPL-3.0-or-later**；随附的 libx264 / libx265 按其源码中的 GPL 声明处理。
  动态库保持独立文件，允许按其许可证替换、修改及为调试修改而逆向；本应用不增加相反限制。
- 使用方式：`hg-media` 在进程内通过 `LoadLibraryExW` + `GetProcAddress` 直接调用 FFmpeg C API 完成解复用、
  HEVC/AAC 解码、像素格式转换与重采样；不调用外部 ffmpeg.exe，不启动子进程或本地服务。
- 声明不构成对第三方权利范围的重新许可；完整许可文本与对应源码请参照 FFmpeg 项目与 PyAV-Org/pyav-ffmpeg。
