param(
    [Parameter(Mandatory = $true)][string]$Title,
    [int]$ClickX = -1,
    [int]$ClickY = -1,
    [string]$TypeText = '',
    [string]$OutPng = ''
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Text;
using System.Runtime.InteropServices;
public static class SysInput {
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
    [StructLayout(LayoutKind.Sequential)] public struct KEYBDINPUT { public ushort wVk; public ushort wScan; public uint dwFlags; public uint time; public IntPtr dwExtraInfo; }
    [StructLayout(LayoutKind.Sequential)] public struct INPUT { public uint type; public KEYBDINPUT ki; public int pad1; public int pad2; }
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindowW(string cls, string title);
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int cmd);
    [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll")] public static extern void mouse_event(uint flags, uint dx, uint dy, uint data, UIntPtr extra);
    [DllImport("user32.dll", SetLastError = true)] public static extern uint SendInput(uint n, INPUT[] inputs, int size);
    [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
    [DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr ctx);
    [DllImport("user32.dll", EntryPoint = "GetWindowLongPtrW")] public static extern IntPtr GetWindowLongPtrW(IntPtr h, int idx);

    public static void TypeUnicode(string text) {
        foreach (char ch in text) {
            INPUT[] inp = new INPUT[2];
            inp[0].type = 1; inp[0].ki.wScan = ch; inp[0].ki.dwFlags = 0x0004;
            inp[1].type = 1; inp[1].ki.wScan = ch; inp[1].ki.dwFlags = 0x0004 | 0x0002;
            SendInput(2, inp, Marshal.SizeOf(typeof(INPUT)));
            System.Threading.Thread.Sleep(25);
        }
    }
}
"@
[SysInput]::SetProcessDpiAwarenessContext([IntPtr](-4)) | Out-Null
$h = [SysInput]::FindWindowW([NullString]::Value, $Title)
if ($h -eq [IntPtr]::Zero) { Write-Output "NOT_FOUND $Title"; exit 2 }
if ([SysInput]::IsIconic($h)) { [SysInput]::ShowWindow($h, 9) | Out-Null; Start-Sleep -Milliseconds 300 }
if ([SysInput]::GetForegroundWindow() -ne $h) {
    [SysInput]::keybd_event(0x12, 0, 0, [UIntPtr]::Zero)
    [SysInput]::keybd_event(0x12, 0, 2, [UIntPtr]::Zero)
    [SysInput]::SetForegroundWindow($h) | Out-Null
    Start-Sleep -Milliseconds 350
}
if ([SysInput]::GetForegroundWindow() -ne $h) { Write-Output 'WARN not foreground' }
$r = New-Object SysInput+RECT
[SysInput]::GetWindowRect($h, [ref]$r) | Out-Null
$w = $r.Right - $r.Left; $hh = $r.Bottom - $r.Top
$scale = $w / 1440.0
Write-Output ("WINDOW rect=({0},{1},{2}x{3}) scale={4:N2}" -f $r.Left, $r.Top, $w, $hh, $scale)
if ($ClickX -ge 0 -and $ClickY -ge 0) {
    $px = [int]($r.Left + $ClickX * $scale)
    $py = [int]($r.Top + $ClickY * $scale)
    [SysInput]::SetCursorPos($px, $py) | Out-Null
    Start-Sleep -Milliseconds 120
    [SysInput]::mouse_event(0x0002, 0, 0, 0, [UIntPtr]::Zero)
    Start-Sleep -Milliseconds 60
    [SysInput]::mouse_event(0x0004, 0, 0, 0, [UIntPtr]::Zero)
    Write-Output "CLICKED logical=($ClickX,$ClickY) physical=($px,$py)"
    Start-Sleep -Milliseconds 350
}
if ($TypeText -ne '') {
    [SysInput]::TypeUnicode($TypeText)
    Write-Output "TYPED len=$($TypeText.Length)"
    Start-Sleep -Milliseconds 400
}
if ($OutPng -ne '') {
    [SysInput]::GetWindowRect($h, [ref]$r) | Out-Null
    $w = $r.Right - $r.Left; $hh = $r.Bottom - $r.Top
    $bmp = [System.Drawing.Bitmap]::new($w, $hh, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen($r.Left, $r.Top, 0, 0, [System.Drawing.Size]::new($w, $hh), [System.Drawing.CopyPixelOperation]::SourceCopy)
    $g.Dispose()
    $bmp.Save($OutPng, [System.Drawing.Imaging.ImageFormat]::Png)
    $bmp.Dispose()
    Write-Output "CAPTURED $OutPng ($w x $hh)"
}
