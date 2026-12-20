param([string]$MainTitle = '红果短剧', [string]$MiniTitle = '红果短剧 · 小窗')
$ErrorActionPreference = 'Stop'
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class MiniTest {
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindowW(string cls, string title);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int cmd);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);
    [DllImport("user32.dll")] public static extern bool IsZoomed(IntPtr h);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extra);
    [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
    [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr ctx);
    [DllImport("user32.dll", EntryPoint = "GetWindowLongPtrW")] public static extern IntPtr GetWindowLongPtrW(IntPtr h, int idx);
    public static bool Topmost(IntPtr h) { return ((long)GetWindowLongPtrW(h, -20) & 0x8) != 0; }
    public static void Down() { mouse_event(0x0002, 0, 0, 0, UIntPtr.Zero); }
    public static void Up() { mouse_event(0x0004, 0, 0, 0, UIntPtr.Zero); }
}
"@
[MiniTest]::SetProcessDpiAwarenessContext([IntPtr](-4)) | Out-Null
$main = [MiniTest]::FindWindowW([NullString]::Value, $MainTitle)
if ($main -eq [IntPtr]::Zero) { Write-Output 'MAIN_NOT_FOUND'; exit 2 }

function RectOf([IntPtr]$h) {
    $r = New-Object MiniTest+RECT
    [MiniTest]::GetWindowRect($h, [ref]$r) | Out-Null
    return $r
}
function FocusWin([IntPtr]$h) {
    [MiniTest]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero)
    [MiniTest]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
    [MiniTest]::SetForegroundWindow($h) | Out-Null
    Start-Sleep -Milliseconds 300
}
function CursorTo([IntPtr]$h, [double]$logicalW, [double]$lx, [double]$ly) {
    $r = RectOf $h
    $scale = ($r.Right - $r.Left) / $logicalW
    [MiniTest]::SetCursorPos([int]($r.Left + $lx * $scale), [int]($r.Top + $ly * $scale)) | Out-Null
    Start-Sleep -Milliseconds 160
}
function ClickWin([IntPtr]$h, [double]$logicalW, [double]$lx, [double]$ly) {
    CursorTo $h $logicalW $lx $ly
    [MiniTest]::Down(); Start-Sleep -Milliseconds 50; [MiniTest]::Up()
    Start-Sleep -Milliseconds 600
}
function MiniH() { return [MiniTest]::FindWindowW([NullString]::Value, $MiniTitle) }
function MiniInfo([string]$tag) {
    $m = MiniH
    if ($m -eq [IntPtr]::Zero) { Write-Output "$tag mini=absent"; return }
    $r = RectOf $m
    Write-Output ("$tag mini visible={0} topmost={1} rect=({2},{3},{4}x{5})" -f [MiniTest]::IsWindowVisible($m), [MiniTest]::Topmost($m), $r.Left, $r.Top, ($r.Right - $r.Left), ($r.Bottom - $r.Top))
}
function OpenMini {
    if ([MiniTest]::IsIconic($main)) { [MiniTest]::ShowWindow($main, 9) | Out-Null; Start-Sleep -Milliseconds 300 }
    FocusWin $main
    ClickWin $main 1440 1194 551
    Start-Sleep -Milliseconds 500
}

# A) 打开小窗
OpenMini
MiniInfo 'A_open'
# B) 点击小窗关闭按钮（右上角 X，逻辑 574,26）
$m = MiniH
if ($m -ne [IntPtr]::Zero) {
    FocusWin $m
    ClickWin $m 600 574 26
    Start-Sleep -Milliseconds 400
}
MiniInfo 'B_after_close_btn'

# C) 重新打开 + 小窗还原主窗口按钮（底栏最右，逻辑 572,148）
OpenMini
MiniInfo 'C_reopen'
$m = MiniH
if ($m -ne [IntPtr]::Zero) {
    FocusWin $m
    ClickWin $m 600 572 148
    Start-Sleep -Milliseconds 500
    Write-Output ("C_after_restore_btn main visible={0} iconic={1} fg={2}" -f [MiniTest]::IsWindowVisible($main), [MiniTest]::IsIconic($main), ([MiniTest]::GetForegroundWindow() -eq $main))
}
MiniInfo 'C_after_restore'

# D) 重新打开 + 小窗拖动（从逻辑 300,90 拖动 +90,+60 物理像素）
OpenMini
$m = MiniH
if ($m -ne [IntPtr]::Zero) {
    FocusWin $m
    $rd = RectOf $m
    $scale = ($rd.Right - $rd.Left) / 600.0
    $px = [int]($rd.Left + 300 * $scale); $py = [int]($rd.Top + 90 * $scale)
    [MiniTest]::SetCursorPos($px, $py) | Out-Null
    Start-Sleep -Milliseconds 160
    [MiniTest]::Down()
    Start-Sleep -Milliseconds 120
    for ($i = 1; $i -le 10; $i++) { [MiniTest]::SetCursorPos($px + $i * 9, $py + $i * 6) | Out-Null; Start-Sleep -Milliseconds 25 }
    Start-Sleep -Milliseconds 120
    [MiniTest]::Up()
    Start-Sleep -Milliseconds 500
    $rd2 = RectOf $m
    Write-Output ("D_drag delta=({0},{1}) expected≈(90,60)" -f ($rd2.Left - $rd.Left), ($rd2.Top - $rd.Top))
}

# E) 小窗双击 → 还原主窗口
$m = MiniH
if ($m -ne [IntPtr]::Zero) {
    FocusWin $m
    $rd = RectOf $m
    $scale = ($rd.Right - $rd.Left) / 600.0
    $px = [int]($rd.Left + 300 * $scale); $py = [int]($rd.Top + 60 * $scale)
    [MiniTest]::SetCursorPos($px, $py) | Out-Null
    Start-Sleep -Milliseconds 160
    for ($k = 0; $k -lt 2; $k++) { [MiniTest]::Down(); Start-Sleep -Milliseconds 40; [MiniTest]::Up(); Start-Sleep -Milliseconds 60 }
    Start-Sleep -Milliseconds 700
    Write-Output ("E_after_dblclick main visible={0} iconic={1} fg={2}" -f [MiniTest]::IsWindowVisible($main), [MiniTest]::IsIconic($main), ([MiniTest]::GetForegroundWindow() -eq $main))
}
MiniInfo 'E_after_dblclick'
Write-Output 'MINI_TEST_DONE'
