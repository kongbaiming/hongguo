# 参与贡献

感谢你愿意改进红果短剧 Rust 原生客户端！

## 基本原则

- 本项目为非官方学习/研究客户端，请保持不提供内容源、不绕过付费/授权、不进行大规模抓取的边界。
- 提交代码即表示你同意你的贡献按项目整体许可 **GPL-3.0-only** 发布。
- 不要提交任何真实用户数据：`*.dpapi`、会话/设备文件、`offline*.json`、播放/搜索历史、日志、带签名 URL、手机号、验证码、完整 UID 或 token/cookie。
- 不要新增会启动外部进程（如 `ffmpeg.exe`）、本地 HTTP 服务或 WebView 的实现；新增第三方依赖前请先讨论许可与必要性（需与 GPL-3.0-only 兼容）。

## 开发流程

1. 安装 Windows 10/11 x64、Rust stable（edition 2024）与 MSVC Build Tools。
2. 构建并测试：

   ```powershell
   cargo test --workspace --locked
   cargo build --release -p hongguo-app
   ```

3. 界面改动可用自渲染快照验证（不依赖窗口焦点），例如：

   ```powershell
   cargo run -p hongguo-app -- --page settings --snap target\settings --snap-delay-ms 3000 --quit-after-snap
   ```

4. 提交前请确认 `git status` 中不包含 `target/`、`dist/`、日志、快照、`.tmp/`、浏览器配置或用户数据。

## 第三方组件

- `crates/hg-sign/resources/thl-sign.js` 为 GPL-3.0-only 原样文件，不要随意修改算法或移除头部许可声明；如确需更新，请同步更新 `crates/hg-sign/resources/THIRD_PARTY_NOTICES.md` 与哈希。
- 修改 `vendor/ffmpeg/` 或字体时，请同步更新 `THIRD_PARTY_NOTICES.md` 与 `licenses/` 下对应许可文本。
