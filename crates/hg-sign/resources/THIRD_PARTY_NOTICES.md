# hg-sign 第三方声明

## resources/thl-sign.js

- 许可：**GPL-3.0-only**（文件头 SPDX 标注见源文件开头注释）
- 来源：`never88gone/THLRedGuo` releases/tag/official-source 的 `hongguo.js`
  （2026-11-19 更新）；上游签名与 spade 算法来自 `jackotom/hongguo-drama`、
  `N3urda/hongguoTV`、`woshishiq1/drpys`。
- 本仓库仅原样复制，算法、常量、S 盒与字符串表未作修改；哈希（SHA-256）：
  `6B71FC626A28DEC2F88F9601659E4BF163C21219166317EAC481FACD498D512A`。
- 使用方式：由 `rquickjs`（QuickJS，进程内）加载并调用其 `sign(url, body, epoch, device)`，
  计算 `x-gorgon / x-khronos / x-ladon / x-argus / x-helios / x-medusa` 六个签名头。

## rquickjs

- MIT；进程内 JavaScript 引擎绑定。

## RustCrypto 依赖（md-5 / sm3 / sha2 / aes / flate2 等）

- 各自采用 MIT / Apache-2.0 许可。
