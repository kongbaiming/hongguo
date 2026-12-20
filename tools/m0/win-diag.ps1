param(
    [Parameter(Mandatory = $true)][string]$Title,
    [ValidateSet('state', 'alt', 'attach', 'switch')][string]$Mode = 'state'
)
$ErrorActionPreference = 'Stop'
Add-Type @"
using System;
using System.Text;
using System.Collections.Generic;
using System.Runtime.InteropServices;
public static class DWin {
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
    public delegate bool EnumProc(IntPtr h, IntPtr l);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindowW(string cls, string title);
    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc cb, IntPtr l);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowTextW(IntPtr h, StringBuilder sb, int n);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);
    [DllImport("user32.dll", EntryPoint = "GetWindowLongPtrW")] public static extern IntPtr GetWindowLongPtrW(IntPtr h, int idx);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern bool BringWindowToTop(IntPtr h);
    [DllImport("user32.dll")] public static extern void SwitchToThisWindow(IntPtr h, bool altTab);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
    [DllImport("user32.dll")] public static extern bool AttachThreadInput(uint a, uint b, bool attach);
    [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr ctx);
    [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);

    public static string Describe(IntPtr h) {
        var sb = new StringBuilder(256); GetWindowTextW(h, sb, 256);
        long style = GetWindowLongPtrW(h, -16).ToInt64();
        long ex = GetWindowLongPtrW(h, -20).ToInt64();
        return string.Format("hwnd=0x{0:X} vis={1} iconic={2} topmost={3} title='{4}'", h.ToInt64(), IsWindowVisible(h), IsIconic(h), (ex & 0x8) != 0, sb);
    }

    public static List<string> ZOrder() {
        var res = new List<string>();
        int i = 0;
        EnumWindows((h, l) => {
            if (IsWindowVisible(h)) {
                var sb = new StringBuilder(256); GetWindowTextW(h, sb, 256);
                string t = sb.ToString();
                if (t == "红果短剧" || t == "红果短剧 · 小窗") {
                    long ex = GetWindowLongPtrW(h, -20).ToInt64();
                    res.Add(string.Format("z#{0} {1} topmost={2} hwnd=0x{3:X}", i, t, (ex & 0x8) != 0, h.ToInt64()));
                }
                i++;
            }
            return true;
        }, IntPtr.Zero);
        return res;
    }
}
"@
[DWin]::SetProcessDpiAwarenessContext([IntPtr](-4)) | Out-Null
$h = [DWin]::FindWindowW([NullString]::Value, $Title)
if ($h -eq [IntPtr]::Zero) { Write-Output "NOT_FOUND $Title"; exit 2 }
Write-Output ("BEFORE " + [DWin]::Describe($h))
$fg = [DWin]::GetForegroundWindow()
Write-Output ("FG before: " + [DWin]::Describe($fg))
switch ($Mode) {
    'alt' {
        # 模拟一次 ALT 按键以解除前台锁，再 SetForegroundWindow
        [DWin]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero)
        [DWin]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
        [DWin]::SetForegroundWindow($h) | Out-Null
    }
    'attach' {
        $pidFg = [uint32]0
        $fgThread = [DWin]::GetWindowThreadProcessId($fg, [ref]$pidFg)
        $cur = [DWin]::GetCurrentThreadId()
        [DWin]::AttachThreadInput($cur, $fgThread, $true) | Out-Null
        [DWin]::SetForegroundWindow($h) | Out-Null
        [DWin]::AttachThreadInput($cur, $fgThread, $false) | Out-Null
    }
    'switch' {
        [DWin]::SwitchToThisWindow($h, $true)
    }
}
Start-Sleep -Milliseconds 400
Write-Output ("AFTER  " + [DWin]::Describe($h))
Write-Output ("FG after: " + [DWin]::Describe([DWin]::GetForegroundWindow()))
[DWin]::ZOrder() | ForEach-Object { Write-Output $_ }
