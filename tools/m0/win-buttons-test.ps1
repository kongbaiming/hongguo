param([string]$Title = '红果短剧')
$ErrorActionPreference = 'Stop'
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class WinBtnTest {
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindowW(string cls, string title);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int cmd);
    [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);
    [DllImport("user32.dll")] public static extern bool IsZoomed(IntPtr h);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extra);
    [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
    [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr ctx);
    public static void Click() {
        mouse_event(0x0002, 0, 0, 0, UIntPtr.Zero);
        System.Threading.Thread.Sleep(60);
        mouse_event(0x0004, 0, 0, 0, UIntPtr.Zero);
    }
}
"@
[WinBtnTest]::SetProcessDpiAwarenessContext([IntPtr](-4)) | Out-Null
$h = [WinBtnTest]::FindWindowW([NullString]::Value, $Title)
if ($h -eq [IntPtr]::Zero) { Write-Output 'NOT_FOUND'; exit 2 }

function Rect() {
    $r = New-Object WinBtnTest+RECT
    [WinBtnTest]::GetWindowRect($h, [ref]$r) | Out-Null
    return $r
}
function Focus() {
    [WinBtnTest]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero)
    [WinBtnTest]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
    [WinBtnTest]::SetForegroundWindow($h) | Out-Null
    Start-Sleep -Milliseconds 300
}
# 还原到常规窗口
if ([WinBtnTest]::IsIconic($h)) { [WinBtnTest]::ShowWindow($h, 9) | Out-Null; Start-Sleep -Milliseconds 300 }
if ([WinBtnTest]::IsZoomed($h)) { [WinBtnTest]::ShowWindow($h, 9) | Out-Null; Start-Sleep -Milliseconds 400 }
Focus
Write-Output ("FG target: " + ([WinBtnTest]::GetForegroundWindow() -eq $h))
$r0 = Rect
$scale = ($r0.Right - $r0.Left) / 1440.0
Write-Output ("B0 restored rect=({0},{1},{2}x{3}) zoomed={4} iconic={5}" -f $r0.Left, $r0.Top, ($r0.Right - $r0.Left), ($r0.Bottom - $r0.Top), [WinBtnTest]::IsZoomed($h), [WinBtnTest]::IsIconic($h))

function ClickLogical([double]$lx, [double]$ly) {
    $r = Rect
    $px = [int]($r.Left + $lx * $scale)
    $py = [int]($r.Top + $ly * $scale)
    [WinBtnTest]::SetCursorPos($px, $py) | Out-Null
    Start-Sleep -Milliseconds 150
    [WinBtnTest]::Click()
    Start-Sleep -Milliseconds 600
}

# 1) 最大化按钮 (逻辑 1374,20)
ClickLogical 1374 20
Write-Output ("B1 maximize-btn zoomed={0} rect=({1},{2},{3}x{4})" -f [WinBtnTest]::IsZoomed($h), (Rect).Left, (Rect).Top, ((Rect).Right - (Rect).Left), ((Rect).Bottom - (Rect).Top))
# 2) 再点一次还原
ClickLogical 1374 20
$r2 = Rect
Write-Output ("B2 restore-btn zoomed={0} rect=({1},{2},{3}x{4})" -f [WinBtnTest]::IsZoomed($h), $r2.Left, $r2.Top, ($r2.Right - $r2.Left), ($r2.Bottom - $r2.Top))
# 3) 最小化按钮 (逻辑 1330,20)
ClickLogical 1330 20
Write-Output ("B3 minimize-btn iconic={0} visible={1}" -f [WinBtnTest]::IsIconic($h), [WinBtnTest]::IsWindowVisible($h))
# 还原现场，便于后续测试
[WinBtnTest]::ShowWindow($h, 9) | Out-Null
Start-Sleep -Milliseconds 400
Write-Output ("B4 after-restore iconic={0} zoomed={1}" -f [WinBtnTest]::IsIconic($h), [WinBtnTest]::IsZoomed($h))
Write-Output 'BTN_DONE'
