param(
    [Parameter(Mandatory = $true)][string]$Title,
    [Parameter(Mandatory = $true)][string]$Out,
    [switch]$NoFocus,
    [switch]$PrintOnly
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class M0Win {
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindowW(string cls, string title);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("dwmapi.dll")] public static extern int DwmGetWindowAttribute(IntPtr h, int attr, out RECT r, int size);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int cmd);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll", EntryPoint = "GetWindowLongPtrW")] public static extern IntPtr GetWindowLongPtrW(IntPtr h, int idx);
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr ctx);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern void SwitchToThisWindow(IntPtr h, bool altTab);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
    [DllImport("user32.dll")] public static extern bool AttachThreadInput(uint a, uint b, bool attach);
    [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr h);
}
"@
[M0Win]::SetProcessDpiAwarenessContext([IntPtr](-4)) | Out-Null

$h = [M0Win]::FindWindowW([NullString]::Value, $Title)
if ($h -eq [IntPtr]::Zero) { Write-Output "NOT_FOUND title=$Title"; exit 2 }
$ex = [M0Win]::GetWindowLongPtrW($h, -20).ToInt64()
$topmost = (($ex -band 0x8) -ne 0)

function Force-Foreground([IntPtr]$hwnd) {
    $fg = [M0Win]::GetForegroundWindow()
    $pidFg = [uint32]0
    $fgThread = [M0Win]::GetWindowThreadProcessId($fg, [ref]$pidFg)
    $cur = [M0Win]::GetCurrentThreadId()
    [M0Win]::AttachThreadInput($cur, $fgThread, $true) | Out-Null
    [M0Win]::ShowWindow($hwnd, 5) | Out-Null
    [M0Win]::BringWindowToTop($hwnd) | Out-Null
    [M0Win]::SetForegroundWindow($hwnd) | Out-Null
    [M0Win]::AttachThreadInput($cur, $fgThread, $false) | Out-Null
    if ([M0Win]::GetForegroundWindow() -ne $hwnd) {
        [M0Win]::SwitchToThisWindow($hwnd, $true)
    }
}

if (-not $NoFocus) {
    for ($i = 0; $i -lt 4; $i++) {
        Force-Foreground $h
        Start-Sleep -Milliseconds 250
        if ([M0Win]::GetForegroundWindow() -eq $h) { break }
    }
    Start-Sleep -Milliseconds 350
}
$r = New-Object M0Win+RECT
$hr = [M0Win]::DwmGetWindowAttribute($h, 9, [ref]$r, 16)
if ($hr -ne 0) { [M0Win]::GetWindowRect($h, [ref]$r) | Out-Null }
$w = $r.Right - $r.Left; $hgt = $r.Bottom - $r.Top
$fg = ([M0Win]::GetForegroundWindow() -eq $h)
Write-Output ("FOUND hwnd=0x{0:X} visible={1} topmost={2} foreground={3} rect=({4},{5},{6}x{7})" -f $h.ToInt64(), [M0Win]::IsWindowVisible($h), $topmost, $fg, $r.Left, $r.Top, $w, $hgt)
if ($PrintOnly) { exit 0 }
if ($w -le 0 -or $hgt -le 0) { Write-Output "BAD_RECT"; exit 3 }
$bmp = [System.Drawing.Bitmap]::new($w, $hgt, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
$g = [System.Drawing.Graphics]::FromImage($bmp)
$g.CopyFromScreen($r.Left, $r.Top, 0, 0, [System.Drawing.Size]::new($w, $hgt), [System.Drawing.CopyPixelOperation]::SourceCopy)
$g.Dispose()
$dir = Split-Path -Parent $Out
if ($dir -and -not (Test-Path $dir)) { New-Item -ItemType Directory -Force -Path $dir | Out-Null }
$bmp.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png)
$bmp.Dispose()
Write-Output "SAVED $Out ($w x $hgt)"
