# 红果短剧 · Rust 原生桌面客户端（HongguoRust）

一个使用 **纯 Rust + Slint** 实现的 Windows 桌面短剧客户端（非官方、学习与研究用途）。应用为单进程原生程序：界面、网络请求、媒体解密与解码全部在进程内完成，不依赖 Python / Java / Node / WebView，也不启动本地 HTTP 服务或 `ffmpeg.exe` 子进程。

> **免责声明**
> - 本项目为非官方第三方客户端，与红果短剧、抖音、字节跳动及其关联公司**无任何隶属、授权或合作关系**。
> - 项目不提供、上传或分发任何影视内容；播放、封面、搜索等数据均来自你本机访问的第三方服务。
> - 请遵守你所在地区的法律法规、平台服务条款与版权规则，勿将本项目用于商业用途、侵权传播或大规模抓取。
> - 上游接口、签名算法与播放策略可能随时变更，相关功能不保证持续可用；因使用本项目产生的任何风险由使用者自行承担。

## 功能概览

- **首页 / 剧场**：最新上架、热播榜、分类切换、多维内联筛选与无限滚动加载。
- **搜索**：关键词搜索、分页加载更多（防重复分页）、本地搜索历史。
- **详情**：剧集信息、选集分页、相关推荐、收藏 / 追更 / 预约（登录后云同步）。
- **播放器**：HEVC/AAC 软解、清晰度切换、倍速、音量、全屏与双击切换、小窗播放、跳过片头（+5 秒）、离线播放。
- **ByteVC2 兼容回退**：当单集仅返回 ByteVC2/BVC2 轨道时，按模型自带 `fallback_api` 请求一次兼容模型并解码媒体地址信封；失败时保持原有提示。
- **离线缓存**：逐集选择或「缓存全部」、队列持久化与重启恢复、`.part` 断点续传、失败重试、已缓存剧集全量展示。
- **账号**：扫码登录、手机号短信登录（设备注册 + TTEncrypt + Passport 签名）、会话 DPAPI 加密保存、云片单 / 收藏 / 历史 / 追更 / 预约。
- **本地数据与设置**：播放记录、搜索历史、媒体缓存清理、深色主题、关于与开源许可。

## 项目结构

```
crates/
  hg-store/      数据目录与原子 JSON 持久化（%LOCALAPPDATA%\HongguoRust\data）
  hg-sign/       THL 请求签名（进程内 rquickjs 加载 resources/thl-sign.js）
  hg-api/        上游接口客户端（推荐/搜索/详情/播放模型/ByteVC2 回退）
  hg-account/    设备注册、TTEncrypt、Passport 签名、会话、云片单/追更/预约
  hg-media/      媒体下载与断点续传、MP4 解密/拷贝、FFmpeg 动态库 FFI
  hg-player/     音视频同步、解码与播放状态
  hongguo-app/   Slint 界面、应用状态机、离线下载线程、账号线程与入口
assets/          图标与 Noto Sans SC 字体
vendor/ffmpeg/   FFmpeg 8.1.2 Windows x64 动态库与第三方声明
scripts/         build-release.ps1 发布/便携包打包脚本
docs/            ARCHITECTURE.md 等公开文档
licenses/        字体与第三方许可文本
```

更详细的分层、数据流与隐私设计见 [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md)。

## 构建要求

- Windows 10/11 x64
- Rust 工具链（edition 2024，建议最新 stable；本项目在 rustc / cargo 1.99.1 上验证）
- Visual Studio Build Tools（MSVC C++ 链接器）
- 无需安装 Python、Node.js、Java；运行时不需要 `ffmpeg.exe`

仓库已随附 `vendor/ffmpeg/` 动态库，`crates/hongguo-app/build.rs` 会在构建时复制到输出目录的 `ffmpeg/` 下，运行期优先加载可执行文件旁 `ffmpeg/`。

## 构建与测试

```powershell
# 调试构建
cargo build -p hongguo-app

# 发布构建
cargo build --release -p hongguo-app

# 运行测试
cargo test --workspace --locked
```

构建产物：

- debug：`target\debug\hongguo.exe`
- release：`target\release\hongguo.exe`

## 打包发布（便携 zip）

```powershell
# 构建 release 并生成 dist\HongguoRust-v<版本>-win-x64.zip 与 .sha256
pwsh -NoProfile -File scripts\build-release.ps1

# 如果本仓库 target 下的 hongguo.exe 正在运行，脚本会提示；可显式允许结束该实例
pwsh -NoProfile -File scripts\build-release.ps1 -StopRunning

# 仅打包现有 release 产物 / 只生成目录不压缩
pwsh -NoProfile -File scripts\build-release.ps1 -SkipBuild -NoZip
```

脚本只使用 cargo 与 PowerShell / .NET 自带能力，不依赖 Inno Setup 等外部工具。便携包内包含 `hongguo.exe`、`ffmpeg\`、`licenses\`、`README.txt` 与校验文件。

## 运行与命令行参数

直接双击 `hongguo.exe` 即可启动。也支持以下常用参数（用于自动化与界面快照验证）：

```
--page home|theatre|search|profile|cloud|settings|detail|player|login|lab
--search-query <关键词>
--detail-series <series_id>
--play-series <series_id> --episode-index <N>
--snap <不带后缀的输出路径> --snap-delay-ms <毫秒> --quit-after-snap
```

## 数据目录与隐私

- 所有本机数据保存在 `%LOCALAPPDATA%\HongguoRust\data`，包括播放记录、搜索历史、离线缓存、封面/媒体缓存与登录会话。
- 账号会话与设备上下文使用 Windows DPAPI（当前用户作用域）加密保存；应用不包含遥测或行为上报。
- 运行日志不输出签名头、凭据、带签名 URL、内容密钥、token/cookie、手机号、完整昵称/UID、剧集标题或文件名。
- 请勿在 Issue、讨论区或提交中附带 `%LOCALAPPDATA%\HongguoRust\data`、日志或任何账号/设备信息。

## 开源许可

本项目整体采用 **GPL-3.0-only** 许可（见 [`LICENSE`](LICENSE)）。这是为了与仓库内嵌的 GPL-3.0-only 组件 `crates/hg-sign/resources/thl-sign.js` 以及随附的 FFmpeg 动态库许可义务保持一致。

- 第三方组件汇总：[`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md)
- 字体许可：[`licenses/OFL-1.1.txt`](licenses/OFL-1.1.txt)
- FFmpeg 声明：[`vendor/ffmpeg/THIRD_PARTY_NOTICES.md`](vendor/ffmpeg/THIRD_PARTY_NOTICES.md)
- thl-sign.js 声明：[`crates/hg-sign/resources/THIRD_PARTY_NOTICES.md`](crates/hg-sign/resources/THIRD_PARTY_NOTICES.md)

如果你重新分发二进制版本，请同时随附对应源码与相关许可文本，并履行 GPL-3.0-only、FFmpeg 及字体的第三方许可要求。

## 参与贡献与安全

- 贡献前请阅读 [`CONTRIBUTING.md`](CONTRIBUTING.md)。
- 安全问题请按 [`SECURITY.md`](SECURITY.md) 报告，不要在公开 Issue 中粘贴凭据或用户数据。
