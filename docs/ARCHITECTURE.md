# 架构说明

## 总体结构

项目为单进程 Windows 桌面应用，按职责拆分为 7 个 crate：

| crate | 职责 |
| --- | --- |
| `hg-store` | 数据目录定位（`%LOCALAPPDATA%\HongguoRust\data`）与原子 JSON 读写 |
| `hg-sign` | 通过 `rquickjs` 在进程内加载 `resources/thl-sign.js`，生成 THL 六头签名 |
| `hg-api` | 匿名设备注册与内容接口：榜单 / 搜索 / 详情 / 选集 / 播放模型 / ByteVC2 兼容回退 |
| `hg-account` | 账号设备注册（TTEncrypt）、Passport 签名、扫码/短信登录状态机、DPAPI 会话、云片单 / 追更 / 预约 |
| `hg-media` | 媒体下载（支持 Range 断点续传）、MP4 解密/拷贝、FFmpeg 动态库 FFI 解码 |
| `hg-player` | 音视频同步、解码帧与 PCM 输出、播放时钟 |
| `hongguo-app` | Slint UI、应用状态机、后台线程（账号 / 离线下载 / 网络事件）与程序入口 |

## 线程与事件模型

- **UI 线程**：运行 Slint 事件循环；通过 `AppState` 持有页面状态，只发送命令、消费事件，不直接阻塞网络。
- **网络/业务线程**：通过 `mpsc` 通道接收 `Cmd` 并回发 `Ev`；首页、搜索、详情、播放模型、云片单等结果统一回到 UI 线程渲染。
- **账号线程（`hg-acct`）**：驱动扫码/短信登录状态机、DPAPI 会话恢复与云写操作；云写操作不自动重试，采用「写前记账 → 单次发送 → 读回核对」防止重复提交。
- **离线下载线程（`hg-dl`）**：单线程顺序执行下载队列；队列持久化到 `offline-queue.json`，下载临时文件 `.part` 支持续传；解密后写入 `media/` 并更新 `offline.json`。

## 存储布局

数据根目录 `%LOCALAPPDATA%\HongguoRust\data` 下主要文件：

- `playback-thl-device.json`：匿名播放设备身份
- `play-history.json` / `search-history.json`：本地播放记录与搜索历史
- `offline.json` / `offline-queue.json`：离线缓存库与下载队列
- `media/`、`media-tmp/`：离线明文媒体与下载临时文件
- `account-device.dpapi`、`account-session.dpapi`：账号设备上下文与会话（DPAPI 加密）
- `account-*-attempts.dpapi`：云写操作记账文件（DPAPI 加密）
- 封面与播放缓存目录：按上限 LRU 清理，离线清单文件不会被清理

## 网络与媒体链路

1. **内容接口**：`hg-api` 使用匿名设备身份与 THL 签名请求上游；单集播放模型在仅返回 ByteVC2 轨道时，会校验模型自带 `fallback_api` 并请求一次兼容模型，解密地址信封后返回可播轨道。
2. **播放**：在线播放按清晰度选轨 → 下载/读取缓存媒体 → 按需解密 → `hg-player` 通过 `hg-media` 的 FFmpeg FFI 解码并输出画面与音频。
3. **云功能**：登录后 `hg-account` 使用 Passport 签名的账号传输层访问云片单、收藏、历史、追更、预约接口；读回核对用于确认未决写操作。

## 隐私与安全约束

- 所有网络请求禁用代理与自动重定向（兼容模型与媒体下载按各自规则处理），响应大小上限受限。
- 日志只输出动作、状态、数量、错误码、脱敏 UID 或字节数，不输出签名头、token、cookie、手机号、验证码、内容密钥、完整带签名 URL、剧集标题或文件名。
- 会话与设备文件使用 Windows DPAPI 加密落盘，仅在当前用户作用域可解密。
- 界面页面通过 `AppWindow` 的属性与回调与 Rust 侧交互，避免在 Slint 中处理业务逻辑。

## 已知限制

- 日历直接预约、评论/弹幕、浅色主题等尚未实现。
- 离线下载为单并发；离线播放默认使用缓存的最高清晰度。
- 上游协议可能随时变更，ByteVC2 回退与部分云功能依赖服务端当前行为。
