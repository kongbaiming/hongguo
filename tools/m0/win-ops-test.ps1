param([string]$Title = '红果短剧')
$ErrorActionPreference = 'Stop'
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class WinOps {
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindowW(string cls, string title);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int cmd);
    [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);
    [DllImport("user32.dll")] public static extern bool IsZoomed(IntPtr h);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extra);
    [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
    [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr ctx);
    public static void Down() { mouse_event(0x0002, 0, 0, 0, UIntPtr.Zero); }
    public static void Up() { mouse_event(0x0004, 0, 0, 0, UIntPtr.Zero); }
}
"@
[WinOps]::SetProcessDpiAwarenessContext([IntPtr](-4)) | Out-Null
$h = [WinOps]::FindWindowW([NullString]::Value, $Title)
if ($h -eq [IntPtr]::Zero) { Write-Output "NOT_FOUND"; exit 2 }
if ([WinOps]::IsIconic($h)) { [WinOps]::ShowWindow($h, 9) | Out-Null; Start-Sleep -Milliseconds 300 }
[WinOps]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero); [WinOps]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
[WinOps]::SetForegroundWindow($h) | Out-Null
Start-Sleep -Milliseconds 400
Write-Output ("FG target: " + ([WinOps]::GetForegroundWindow() -eq $h))

function Rect() {
    $r = New-Object WinOps+RECT
    [WinOps]::GetWindowRect($h, [ref]$r) | Out-Null
    return $r
}
$r0 = Rect
$scale = ($r0.Right - $r0.Left) / 1440.0
Write-Output ("R0 left={0} top={1} w={2} h={3} zoomed={4}" -f $r0.Left, $r0.Top, ($r0.Right - $r0.Left), ($r0.Bottom - $r0.Top), [WinOps]::IsZoomed($h))

# 1) 拖动标题栏：逻辑坐标 (600, 20) -> 物理
$px = [int]($r0.Left + 600 * $scale); $py = [int]($r0.Top + 20 * $scale)
[WinOps]::SetCursorPos($px, $py) | Out-Null
Start-Sleep -Milliseconds 150
[WinOps]::Down()
Start-Sleep -Milliseconds 120
for ($i = 1; $i -le 12; $i++) {
    [WinOps]::SetCursorPos($px + $i * 15, $py + $i * 10) | Out-Null
    Start-Sleep -Milliseconds 25
}
Start-Sleep -Milliseconds 120
[WinOps]::Up()
Start-Sleep -Milliseconds 450
$r1 = Rect
Write-Output ("R1 after drag left={0} top={1}  (delta=({2},{3}) expected≈(180,120))" -f $r1.Left, $r1.Top, ($r1.Left - $r0.Left), ($r1.Top - $r0.Top))

# 2) 双击标题栏最大化 / 还原
$px = [int]($r1.Left + 500 * $scale); $py = [int]($r1.Top + 20 * $scale)
[WinOps]::SetCursorPos($px, $py) | Out-Null
Start-Sleep -Milliseconds 150
for ($k = 0; $k -lt 2; $k++) { [WinOps]::Down(); Start-Sleep -Milliseconds 40; [WinOps]::Up(); Start-Sleep -Milliseconds 60 }
Start-Sleep -Milliseconds 600
$r2 = Rect
Write-Output ("R2 after dblclick zoomed={0} rect=({1},{2},{3}x{4})" -f [WinOps]::IsZoomed($h), $r2.Left, $r2.Top, ($r2.Right - $r2.Left), ($r2.Bottom - $r2.Top))
# 最大化后标题栏已移到新位置：按当前窗口 rect 重新计算标题栏坐标
$px = [int]($r2.Left + 500 * $scale); $py = [int]($r2.Top + 20 * $scale)
[WinOps]::SetCursorPos($px, $py) | Out-Null
Start-Sleep -Milliseconds 150
for ($k = 0; $k -lt 2; $k++) { [WinOps]::Down(); Start-Sleep -Milliseconds 40; [WinOps]::Up(); Start-Sleep -Milliseconds 60 }
Start-Sleep -Milliseconds 600
$r3 = Rect
Write-Output ("R3 after dblclick again zoomed={0} rect=({1},{2},{3}x{4})" -f [WinOps]::IsZoomed($h), $r3.Left, $r3.Top, ($r3.Right - $r3.Left), ($r3.Bottom - $r3.Top))
Write-Output 'OPS_DONE'
