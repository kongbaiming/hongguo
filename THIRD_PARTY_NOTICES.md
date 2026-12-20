# 第三方组件与许可声明

本项目整体以 **GPL-3.0-only** 许可发布，完整许可文本见根目录 [`LICENSE`](LICENSE)。以下列出随项目分发或内嵌的主要第三方组件；更详细的来源与声明见各目录中的原始声明文件。

## thl-sign.js（请求签名器）

- 位置：`crates/hg-sign/resources/thl-sign.js`
- 许可：**GPL-3.0-only**（文件头带 SPDX 标注）
- 来源：`never88gone/THLRedGuo` releases/tag/official-source 的 `hongguo.js`（2026-11-19 更新），原样复制，算法、常量、S 盒与字符串表未修改。
- SHA-256：`6B71FC626A28DEC2F88F9601659E4BF163C21219166317EAC481FACD498D512A`
- 使用方式：由 `rquickjs` 在进程内加载，计算请求签名头。
- 原始声明：`crates/hg-sign/resources/THIRD_PARTY_NOTICES.md`

## FFmpeg 动态库

- 位置：`vendor/ffmpeg/`（25 个 Windows x64 DLL，FFmpeg 8.1.2，来自 PyAV-Org/pyav-ffmpeg）
- 许可：FFmpeg 库主体 **LGPL-3.0-or-later**；随附的 libx264 / libx265 按 GPL 声明处理。
- 使用方式：`hg-media` 通过 `LoadLibraryExW` / `GetProcAddress` 在进程内直接调用 FFmpeg C API，不启动 `ffmpeg.exe`；DLL 保持独立文件，可按许可证替换。
- 上游源码：<https://ffmpeg.org/releases/ffmpeg-8.1.2.tar.xz>
- 详细声明：`vendor/ffmpeg/THIRD_PARTY_NOTICES.md`

## Slint UI 框架

- 版本：1.19.1（`slint` / `slint-build`）
- 许可：Slint Royalty-free 2.0 许可；按许可要求在设置页展示 `AboutSlint` 组件。
- 官网：<https://slint.dev/>

## Noto Sans SC 字体

- 位置：`assets/fonts/NotoSansSC-VF.ttf`
- 许可：**SIL Open Font License 1.1**（完整文本见 `licenses/OFL-1.1.txt`）
- 说明：版权归 Noto CJK / Noto Sans SC 上游作者所有；来源 <https://github.com/notofonts/noto-cjk>
- 声明：`licenses/NOTO_FONTS_NOTICE.txt`

## 其他随附许可

- `vendor/LICENSE.ssovit`：MIT License（Copyright (c) 2023 Everbody），保留原文件。
- Rust 依赖：见 `Cargo.lock`，各 crate 分别采用 MIT / Apache-2.0 / BSD 等宽松许可；`rquickjs` 为 MIT；`reqwest` / `tokio` / `serde` 等为 MIT 或 Apache-2.0；RustCrypto 系列（`aes`、`sha2`、`md-5`、`sm3`、`flate2` 等）为 MIT / Apache-2.0；`qrcode` 为 MIT / Apache-2.0；`image` 为 MIT / Apache-2.0；`zune-heic` 为 MIT / Apache-2.0。
- 上述第三方组件的版权归各自作者所有；如与原声明文件存在差异，以原声明文件及对应许可证文本为准。
