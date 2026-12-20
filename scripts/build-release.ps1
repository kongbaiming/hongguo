#Requires -Version 7.0
<#
.SYNOPSIS
  构建并打包红果短剧（纯 Rust + Slint）Windows x64 便携发布包。

.DESCRIPTION
  仅使用 cargo 与 PowerShell/.NET 自带能力，不依赖 Inno Setup、Node 或 Python：
  1. 校验没有占用目标目录的 hongguo.exe（或按 -StopRunning 仅结束本仓库 target 下的实例）；
  2. 执行 cargo build --release -p hongguo-app；
  3. 组装 dist\HongguoRust-v<版本>-win-x64\（hongguo.exe、ffmpeg\ 动态库、licenses\ 与 README.txt）；
  4. 生成同名 .zip 与 .sha256 校验文件。

.PARAMETER Version
  发布版本号，默认读取根 Cargo.toml 的 workspace.package.version。

.PARAMETER OutDir
  输出目录，默认是仓库根目录下的 dist。

.PARAMETER SkipBuild
  跳过 cargo build，直接打包现有 target\release\hongguo.exe。

.PARAMETER StopRunning
  打包前仅结束可执行文件位于本仓库目录下的 hongguo.exe 实例（不会结束其他位置的实例）。

.PARAMETER NoZip
  只生成展开目录，不生成 zip 压缩包。
#>
[CmdletBinding()]
param(
    [string]$Version = '',
    [string]$OutDir = '',
    [switch]$SkipBuild,
    [switch]$StopRunning,
    [switch]$NoZip
)

$ErrorActionPreference = 'Stop'

$root = Split-Path -Parent $PSScriptRoot
$manifest = Join-Path $root 'Cargo.toml'
if (-not (Test-Path -LiteralPath $manifest)) {
    throw "未找到 Cargo.toml：$manifest"
}
if (-not $Version) {
    $versionLine = Select-String -LiteralPath $manifest -Pattern '^\s*version\s*=\s*"([^"]+)"' | Select-Object -First 1
    $Version = if ($versionLine -and $versionLine.Matches.Count -gt 0) {
        $versionLine.Matches[0].Groups[1].Value
    } else {
        '0.0.0'
    }
}
if (-not $OutDir) {
    $OutDir = Join-Path $root 'dist'
}
$OutDir = [System.IO.Path]::GetFullPath($OutDir)
$exe = Join-Path $root 'target\release\hongguo.exe'
$packageName = "HongguoRust-v$Version-win-x64"
$stage = Join-Path $OutDir $packageName
$zipPath = Join-Path $OutDir "$packageName.zip"
$hashPath = Join-Path $OutDir "$packageName.sha256"

function Stop-RepoHongguoInstances {
    $running = @(Get-CimInstance Win32_Process -Filter "Name='hongguo.exe'" | Where-Object {
        $_.ExecutablePath -and $_.ExecutablePath.StartsWith($root, [System.StringComparison]::OrdinalIgnoreCase)
    })
    if ($running.Count -eq 0) {
        return
    }
    if (-not $StopRunning) {
        $ids = ($running | ForEach-Object { $_.ProcessId }) -join ', '
        throw "检测到本仓库 target 下有 hongguo.exe 正在运行（PID: $ids）。请先关闭应用，或加 -StopRunning 参数后重试。"
    }
    foreach ($proc in $running) {
        Stop-Process -Id $proc.ProcessId -Force -ErrorAction SilentlyContinue
    }
    Start-Sleep -Milliseconds 600
}

if (-not $SkipBuild) {
    Stop-RepoHongguoInstances
    Write-Host "[release] cargo build --release -p hongguo-app"
    & cargo build --manifest-path $manifest --release -p hongguo-app
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build 失败（退出码 $LASTEXITCODE）"
    }
}

if (-not (Test-Path -LiteralPath $exe)) {
    throw "未找到 release 可执行文件：$exe"
}
$ffmpegSrc = Join-Path $root 'target\release\ffmpeg'
if (-not (Test-Path -LiteralPath $ffmpegSrc)) {
    $ffmpegSrc = Join-Path $root 'vendor\ffmpeg'
}
$dlls = @(Get-ChildItem -LiteralPath $ffmpegSrc -Filter 'avcodec-*.dll' -File -ErrorAction SilentlyContinue)
if ($dlls.Count -eq 0) {
    $ffmpegSrc = Join-Path $root 'vendor\ffmpeg'
    $dlls = @(Get-ChildItem -LiteralPath $ffmpegSrc -Filter 'avcodec-*.dll' -File -ErrorAction SilentlyContinue)
}
if ($dlls.Count -eq 0) {
    throw "未找到 FFmpeg 动态库（需要 avcodec-*.dll）：$ffmpegSrc"
}

if (-not (Test-Path -LiteralPath $OutDir)) {
    [System.IO.Directory]::CreateDirectory($OutDir) | Out-Null
}
if (Test-Path -LiteralPath $stage) {
    [System.IO.Directory]::Delete($stage, $true)
}
[System.IO.Directory]::CreateDirectory($stage) | Out-Null
[System.IO.Directory]::CreateDirectory((Join-Path $stage 'ffmpeg')) | Out-Null
[System.IO.Directory]::CreateDirectory((Join-Path $stage 'licenses')) | Out-Null

Write-Host "[release] staging $packageName"
Copy-Item -LiteralPath $exe -Destination (Join-Path $stage 'hongguo.exe') -Force
$ffmpegDst = Join-Path $stage 'ffmpeg'
foreach ($dll in @(Get-ChildItem -LiteralPath $ffmpegSrc -Filter '*.dll' -File)) {
    Copy-Item -LiteralPath $dll.FullName -Destination (Join-Path $ffmpegDst $dll.Name) -Force
}

$licenseFiles = @(
    @{ Src = (Join-Path $root 'LICENSE'); Dst = 'LICENSE' },
    @{ Src = (Join-Path $root 'THIRD_PARTY_NOTICES.md'); Dst = 'THIRD_PARTY_NOTICES.md' },
    @{ Src = (Join-Path $root 'vendor\ffmpeg\THIRD_PARTY_NOTICES.md'); Dst = 'THIRD_PARTY_NOTICES.ffmpeg.md' },
    @{ Src = (Join-Path $root 'crates\hg-sign\resources\THIRD_PARTY_NOTICES.md'); Dst = 'THIRD_PARTY_NOTICES.thl-sign.md' },
    @{ Src = (Join-Path $root 'licenses\OFL-1.1.txt'); Dst = 'OFL-1.1.txt' },
    @{ Src = (Join-Path $root 'licenses\NOTO_FONTS_NOTICE.txt'); Dst = 'NOTO_FONTS_NOTICE.txt' },
    @{ Src = (Join-Path $root 'vendor\LICENSE.ssovit'); Dst = 'LICENSE.ssovit' }
)
foreach ($item in $licenseFiles) {
    if (Test-Path -LiteralPath $item.Src) {
        Copy-Item -LiteralPath $item.Src -Destination (Join-Path (Join-Path $stage 'licenses') $item.Dst) -Force
    }
}
if (Test-Path -LiteralPath (Join-Path $root 'LICENSE')) {
    Copy-Item -LiteralPath (Join-Path $root 'LICENSE') -Destination (Join-Path $stage 'LICENSE') -Force
}
if (Test-Path -LiteralPath (Join-Path $root 'THIRD_PARTY_NOTICES.md')) {
    Copy-Item -LiteralPath (Join-Path $root 'THIRD_PARTY_NOTICES.md') -Destination (Join-Path $stage 'THIRD_PARTY_NOTICES.md') -Force
}
Copy-Item -LiteralPath (Join-Path $root 'vendor\ffmpeg\THIRD_PARTY_NOTICES.md') -Destination (Join-Path $ffmpegDst 'THIRD_PARTY_NOTICES.md') -Force -ErrorAction SilentlyContinue

$builtAt = Get-Date -Format 'yyyy-MM-dd HH:mm:ss'
$readme = @"
红果短剧（纯 Rust 客户端）v$Version · Windows x64 便携包
构建时间：$builtAt

启动：
  双击 hongguo.exe；可用命令行参数 --page home|theatre|search|profile|settings 等指定起始页。

数据目录：
  %LOCALAPPDATA%\HongguoRust\data
  播放记录、搜索历史、离线缓存、登录会话（DPAPI 加密）仅保存在本机数据目录。

FFmpeg 动态库：
  ffmpeg\ 目录内为 FFmpeg 8.1.2 动态库，程序通过进程内 FFI 直接调用（不启动 ffmpeg.exe）。
  这些 DLL 可替换为兼容版本；许可见 licenses\THIRD_PARTY_NOTICES.ffmpeg.md。

开源许可与声明：
  - 本项目整体：GPL-3.0-only（完整文本见 LICENSE）。
  - Slint 1.19.1 界面库：Slint Royalty-free 2.0 许可（按许可要求展示 AboutSlint 组件）。
  - thl-sign.js 签名器：GPL-3.0-only（见 licenses\THIRD_PARTY_NOTICES.thl-sign.md）。
  - FFmpeg 8.1.2 动态库：LGPL-3.0-or-later（x264/x265 组件按 GPL）；DLL 可替换。
  - Noto Sans SC 字体：SIL OFL 1.1（见 licenses\OFL-1.1.txt 与 licenses\NOTO_FONTS_NOTICE.txt）。
  - 其他第三方声明见 licenses\ 目录与 THIRD_PARTY_NOTICES.md。
"@
Set-Content -LiteralPath (Join-Path $stage 'README.txt') -Value $readme -Encoding utf8

$exeHash = (Get-FileHash -LiteralPath (Join-Path $stage 'hongguo.exe') -Algorithm SHA256).Hash.ToLowerInvariant()
$exeSize = (Get-Item -LiteralPath (Join-Path $stage 'hongguo.exe')).Length

if (-not $NoZip) {
    if (Test-Path -LiteralPath $zipPath) {
        [System.IO.File]::Delete($zipPath)
    }
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    Write-Host "[release] zip -> $zipPath"
    [System.IO.Compression.ZipFile]::CreateFromDirectory(
        $stage,
        $zipPath,
        [System.IO.Compression.CompressionLevel]::Optimal,
        $true
    )
    $zipHash = (Get-FileHash -LiteralPath $zipPath -Algorithm SHA256).Hash.ToLowerInvariant()
    $zipSize = (Get-Item -LiteralPath $zipPath).Length
    $lines = @(
        "$zipHash  $packageName.zip",
        "$exeHash  hongguo.exe"
    )
    Set-Content -LiteralPath $hashPath -Value $lines -Encoding utf8
} else {
    $lines = @("$exeHash  hongguo.exe")
    Set-Content -LiteralPath $hashPath -Value $lines -Encoding utf8
}

Write-Host "[release] ok: $packageName"
Write-Host "[release] exe: $([Math]::Round($exeSize / 1MB, 2)) MB sha256=$exeHash"
if (-not $NoZip) {
    Write-Host "[release] zip: $([Math]::Round($zipSize / 1MB, 2)) MB sha256=$zipHash"
}
Write-Host "[release] output: $OutDir"
