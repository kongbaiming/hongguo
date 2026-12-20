param(
    [string]$Title = '红果短剧',
    [string]$Pinyin = 'hongguo',
    [string]$OutPrefix = 'D:\work\ai-work\hongguo\target\m0-shots\ime-real'
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class ImeSim {
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindowW(string cls, string title);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int cmd);
    [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extra);
    [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
    [DllImport("user32.dll")] public static extern uint MapVirtualKeyW(uint code, uint mapType);
    [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr ctx);

    public static void TapKey(byte vk) {
        byte scan = (byte)MapVirtualKeyW(vk, 0);
        keybd_event(vk, scan, 0, UIntPtr.Zero);
        System.Threading.Thread.Sleep(30);
        keybd_event(vk, scan, 2, UIntPtr.Zero);
        System.Threading.Thread.Sleep(95);
    }
}
"@
[ImeSim]::SetProcessDpiAwarenessContext([IntPtr](-4)) | Out-Null
$h = [ImeSim]::FindWindowW([NullString]::Value, $Title)
if ($h -eq [IntPtr]::Zero) { Write-Output "NOT_FOUND $Title"; exit 2 }
if ([ImeSim]::IsIconic($h)) { [ImeSim]::ShowWindow($h, 9) | Out-Null; Start-Sleep -Milliseconds 300 }
[ImeSim]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero); [ImeSim]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
[ImeSim]::SetForegroundWindow($h) | Out-Null
Start-Sleep -Milliseconds 400
Write-Output ("FG is target: " + ([ImeSim]::GetForegroundWindow() -eq $h))
$r = New-Object ImeSim+RECT
[ImeSim]::GetWindowRect($h, [ref]$r) | Out-Null
$w = $r.Right - $r.Left; $hh = $r.Bottom - $r.Top
$scale = $w / 1440.0
Write-Output ("WINDOW rect=({0},{1},{2}x{3}) scale={4:N2}" -f $r.Left, $r.Top, $w, $hh, $scale)

function Capture([string]$path) {
    $rr = New-Object ImeSim+RECT
    [ImeSim]::GetWindowRect($h, [ref]$rr) | Out-Null
    $ww = $rr.Right - $rr.Left; $hgt = $rr.Bottom - $rr.Top
    $bmp = [System.Drawing.Bitmap]::new($ww, $hgt, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen($rr.Left, $rr.Top, 0, 0, [System.Drawing.Size]::new($ww, $hgt), [System.Drawing.CopyPixelOperation]::SourceCopy)
    $g.Dispose(); $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png); $bmp.Dispose()
    Write-Output "CAPTURED $path ($ww x $hgt)"
}

# 点击输入框获取焦点
$px = [int]($r.Left + 1265 * $scale); $py = [int]($r.Top + 303 * $scale)
[ImeSim]::SetCursorPos($px, $py) | Out-Null
Start-Sleep -Milliseconds 120
[ImeSim]::mouse_event(0x0002, 0, 0, 0, [UIntPtr]::Zero)
Start-Sleep -Milliseconds 60
[ImeSim]::mouse_event(0x0004, 0, 0, 0, [UIntPtr]::Zero)
Start-Sleep -Milliseconds 450

# 用虚拟键码输入拼音字母（走系统输入法）
foreach ($ch in $Pinyin.ToCharArray()) {
    $vk = [byte][char]([string]$ch).ToUpper()[0]
    [ImeSim]::TapKey($vk)
}
Start-Sleep -Milliseconds 450
Capture "$OutPrefix-preedit.png"
# 空格选第一个候选词提交
[ImeSim]::TapKey(0x20)
Start-Sleep -Milliseconds 500
Capture "$OutPrefix-commit.png"
Write-Output 'DONE'
