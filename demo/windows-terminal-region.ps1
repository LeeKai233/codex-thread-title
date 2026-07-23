param(
    [int]$ProcessId = 0,
    [switch]$Activate,
    [switch]$RequireForeground
)

$ErrorActionPreference = 'Stop'

$source = @'
using System;
using System.Runtime.InteropServices;

public static class CodexThreadTitleWin32
{
    [StructLayout(LayoutKind.Sequential)]
    public struct Rect
    {
        public int Left;
        public int Top;
        public int Right;
        public int Bottom;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct Point
    {
        public int X;
        public int Y;
    }

    [DllImport("user32.dll")]
    public static extern bool GetWindowRect(IntPtr hWnd, out Rect rect);

    [DllImport("user32.dll")]
    public static extern bool GetClientRect(IntPtr hWnd, out Rect rect);

    [DllImport("user32.dll")]
    public static extern bool ClientToScreen(IntPtr hWnd, ref Point point);

    [DllImport("user32.dll")]
    public static extern IntPtr GetForegroundWindow();

    [DllImport("user32.dll")]
    public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint processId);

    [DllImport("user32.dll")]
    public static extern bool IsWindowVisible(IntPtr hWnd);

    [DllImport("user32.dll")]
    public static extern bool IsIconic(IntPtr hWnd);

    [DllImport("user32.dll")]
    public static extern bool ShowWindow(IntPtr hWnd, int command);

    [DllImport("user32.dll")]
    public static extern bool SetForegroundWindow(IntPtr hWnd);

    [DllImport("user32.dll")]
    public static extern int GetSystemMetrics(int index);

    [DllImport("user32.dll")]
    public static extern uint GetDpiForWindow(IntPtr hWnd);
}
'@

Add-Type -TypeDefinition $source

$foregroundHandle = [CodexThreadTitleWin32]::GetForegroundWindow()
$foregroundPid = [uint32]0
[CodexThreadTitleWin32]::GetWindowThreadProcessId($foregroundHandle, [ref]$foregroundPid) | Out-Null

$candidates = @(Get-Process WindowsTerminal -ErrorAction SilentlyContinue | Where-Object {
    $_.MainWindowHandle -ne 0 -and $_.Path -like '*WindowsTerminalPreview*'
})

if ($ProcessId -gt 0) {
    $terminal = Get-Process -Id $ProcessId -ErrorAction Stop
} elseif ($candidates.Count -eq 1) {
    $terminal = $candidates[0]
} elseif ($candidates.Count -gt 1) {
    $terminal = $candidates | Where-Object { $_.Id -eq $foregroundPid } | Select-Object -First 1
    if ($null -eq $terminal) {
        throw 'multiple Windows Terminal Preview windows found; pass -ProcessId'
    }
} else {
    throw 'Windows Terminal Preview window not found'
}

if ($terminal.Path -notlike '*WindowsTerminalPreview*') {
    throw 'selected process is not Windows Terminal Preview'
}

if ($Activate) {
    if ([CodexThreadTitleWin32]::IsIconic($terminal.MainWindowHandle)) {
        [CodexThreadTitleWin32]::ShowWindow($terminal.MainWindowHandle, 9) | Out-Null
    }
    [CodexThreadTitleWin32]::SetForegroundWindow($terminal.MainWindowHandle) | Out-Null
    Start-Sleep -Milliseconds 250
    $foregroundHandle = [CodexThreadTitleWin32]::GetForegroundWindow()
    $foregroundPid = [uint32]0
    [CodexThreadTitleWin32]::GetWindowThreadProcessId($foregroundHandle, [ref]$foregroundPid) | Out-Null
}

if ($RequireForeground -and $foregroundPid -ne $terminal.Id) {
    throw 'Windows Terminal Preview is not the foreground window; keep it visible during capture'
}

if (-not [CodexThreadTitleWin32]::IsWindowVisible($terminal.MainWindowHandle)) {
    throw 'Windows Terminal Preview window is not visible'
}

$windowRect = New-Object CodexThreadTitleWin32+Rect
$clientRect = New-Object CodexThreadTitleWin32+Rect
$clientOrigin = New-Object CodexThreadTitleWin32+Point
[CodexThreadTitleWin32]::GetWindowRect($terminal.MainWindowHandle, [ref]$windowRect) | Out-Null
[CodexThreadTitleWin32]::GetClientRect($terminal.MainWindowHandle, [ref]$clientRect) | Out-Null
[CodexThreadTitleWin32]::ClientToScreen($terminal.MainWindowHandle, [ref]$clientOrigin) | Out-Null

[pscustomobject]@{
    pid = $terminal.Id
    title = $terminal.MainWindowTitle
    process_path = $terminal.Path
    handle = $terminal.MainWindowHandle.ToInt64()
    foreground_pid = [int]$foregroundPid
    window_x = $windowRect.Left
    window_y = $windowRect.Top
    window_width = $windowRect.Right - $windowRect.Left
    window_height = $windowRect.Bottom - $windowRect.Top
    client_x = $clientOrigin.X
    client_y = $clientOrigin.Y
    client_width = $clientRect.Right - $clientRect.Left
    client_height = $clientRect.Bottom - $clientRect.Top
    dpi = [int][CodexThreadTitleWin32]::GetDpiForWindow($terminal.MainWindowHandle)
    screen_width = [CodexThreadTitleWin32]::GetSystemMetrics(0)
    screen_height = [CodexThreadTitleWin32]::GetSystemMetrics(1)
} | ConvertTo-Json -Compress
