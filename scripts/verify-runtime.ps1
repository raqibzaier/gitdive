$ErrorActionPreference = "Stop"

$repoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$gitDiveRoot = Join-Path $repoRoot "GitDive"
$AppRoot = Join-Path $repoRoot "App"

$distIndex = Join-Path $gitDiveRoot "dist\index.html"
$distCursor = Join-Path $gitDiveRoot "dist\cursor.html"
$releaseExe = Join-Path $gitDiveRoot "src-tauri\target\release\gitdive.exe"
$debugExe = Join-Path $gitDiveRoot "src-tauri\target\debug\gitdive.exe"

Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

namespace RuntimeVerify {
    [StructLayout(LayoutKind.Sequential)]
    public struct RECT {
        public int Left;
        public int Top;
        public int Right;
        public int Bottom;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct POINT {
        public int X;
        public int Y;
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Auto)]
    public struct MONITORINFO {
        public int cbSize;
        public RECT rcMonitor;
        public RECT rcWork;
        public uint dwFlags;
    }

    public class WindowInfo {
        public IntPtr Hwnd;
        public uint Pid;
        public string Title;
        public string ClassName;
        public bool Visible;
        public RECT Rect;
        public uint Dpi;
    }

    public static class Win32 {
        private delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);

        [DllImport("user32.dll")]
        private static extern bool EnumWindows(EnumWindowsProc lpEnumFunc, IntPtr lParam);

        [DllImport("user32.dll")]
        private static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint lpdwProcessId);

        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        private static extern int GetWindowTextW(IntPtr hWnd, StringBuilder lpString, int nMaxCount);

        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        private static extern int GetWindowTextLengthW(IntPtr hWnd);

        [DllImport("user32.dll", CharSet = CharSet.Unicode)]
        private static extern int GetClassNameW(IntPtr hWnd, StringBuilder lpClassName, int nMaxCount);

        [DllImport("user32.dll")]
        private static extern bool IsWindowVisible(IntPtr hWnd);

        [DllImport("user32.dll")]
        private static extern bool GetWindowRect(IntPtr hWnd, out RECT lpRect);

        [DllImport("user32.dll")]
        private static extern uint GetDpiForWindow(IntPtr hwnd);

        [DllImport("user32.dll")]
        private static extern IntPtr MonitorFromWindow(IntPtr hwnd, uint dwFlags);

        [DllImport("user32.dll", CharSet = CharSet.Auto)]
        private static extern bool GetMonitorInfo(IntPtr hMonitor, ref MONITORINFO lpmi);

        [DllImport("user32.dll")]
        private static extern bool GetCursorPos(out POINT lpPoint);

        [DllImport("user32.dll")]
        private static extern bool SystemParametersInfoW(uint uiAction, uint uiParam, IntPtr pvParam, uint fWinIni);

        [DllImport("user32.dll")]
        private static extern bool SetProcessDpiAwarenessContext(IntPtr value);

        public static bool EnablePerMonitorDpi() {
            try {
                return SetProcessDpiAwarenessContext(new IntPtr(-4)); // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2
            } catch {
                return false;
            }
        }

        public static List<WindowInfo> EnumerateWindows() {
            var list = new List<WindowInfo>();
            EnumWindows(delegate(IntPtr hwnd, IntPtr lParam) {
                uint pid = 0;
                GetWindowThreadProcessId(hwnd, out pid);
                int len = GetWindowTextLengthW(hwnd);
                var titleSb = new StringBuilder(Math.Max(len + 1, 256));
                if (len > 0) {
                    GetWindowTextW(hwnd, titleSb, titleSb.Capacity);
                }
                var classSb = new StringBuilder(256);
                GetClassNameW(hwnd, classSb, classSb.Capacity);
                RECT rect;
                GetWindowRect(hwnd, out rect);
                uint dpi = 96;
                try {
                    uint d = GetDpiForWindow(hwnd);
                    if (d > 0) dpi = d;
                } catch { }
                list.Add(new WindowInfo {
                    Hwnd = hwnd,
                    Pid = pid,
                    Title = titleSb.ToString(),
                    ClassName = classSb.ToString(),
                    Visible = IsWindowVisible(hwnd),
                    Rect = rect,
                    Dpi = dpi
                });
                return true;
            }, IntPtr.Zero);
            return list;
        }

        public static RECT GetPrimaryMonitorRect() {
            IntPtr mon = MonitorFromWindow(IntPtr.Zero, 1); // MONITOR_DEFAULTTOPRIMARY
            var info = new MONITORINFO();
            info.cbSize = Marshal.SizeOf(typeof(MONITORINFO));
            if (GetMonitorInfo(mon, ref info)) {
                return info.rcMonitor;
            }
            return new RECT { Left = 0, Top = 0, Right = 1920, Bottom = 1080 };
        }

        public static POINT CursorPos() {
            POINT p;
            GetCursorPos(out p);
            return p;
        }

        public static bool RestoreCursors() {
            return SystemParametersInfoW(0x0057, 0, IntPtr.Zero, 0);
        }
    }
}
"@

function Test-TcpPortOpen {
    param(
        [string]$HostName = "127.0.0.1",
        [int]$Port,
        [int]$TimeoutMs = 200
    )
    $client = New-Object System.Net.Sockets.TcpClient
    try {
        $iar = $client.BeginConnect($HostName, $Port, $null, $null)
        if (-not $iar.AsyncWaitHandle.WaitOne($TimeoutMs, $false)) {
            return $false
        }
        $client.EndConnect($iar)
        return $true
    } catch {
        return $false
    } finally {
        $client.Close()
    }
}

function Assert-BinaryAssets {
    param(
        [string]$ExePath,
        [string]$MainJsName
    )
    if (-not (Test-Path $ExePath)) {
        throw "Expected binary missing: $ExePath"
    }
    $bytes = [System.IO.File]::ReadAllBytes($ExePath)
    $ascii = [System.Text.Encoding]::ASCII.GetString($bytes)
    if ($ascii -notmatch [regex]::Escape($MainJsName)) {
        throw "Binary missing embedded dist bundle ($MainJsName): $ExePath"
    }
    if ($ascii -notmatch "cursor\.html") {
        throw "Binary missing embedded cursor.html asset key: $ExePath"
    }
    if ($ascii -notmatch "index\.html") {
        throw "Binary missing embedded index.html asset key: $ExePath"
    }
    Write-Host "[OK] Binary custom-protocol asset scan passed ($MainJsName + index.html + cursor.html): $ExePath"
}

function Read-WsJson {
    param(
        [System.Net.WebSockets.ClientWebSocket]$Ws,
        [int]$TimeoutMs = 5000
    )
    $cts = New-Object System.Threading.CancellationTokenSource($TimeoutMs)
    $ms = New-Object System.IO.MemoryStream
    $buf = New-Object byte[] 4096
    try {
        do {
            $seg = New-Object System.ArraySegment[byte]($buf, 0, $buf.Length)
            $res = $Ws.ReceiveAsync($seg, $cts.Token).GetAwaiter().GetResult()
            if ($res.MessageType -eq [System.Net.WebSockets.WebSocketMessageType]::Close) {
                throw "WebSocket closed unexpectedly while waiting for message"
            }
            if ($res.Count -gt 0) {
                $ms.Write($buf, 0, $res.Count)
            }
        } while (-not $res.EndOfMessage)
        $text = [System.Text.Encoding]::UTF8.GetString($ms.ToArray())
        return ($text | ConvertFrom-Json)
    } finally {
        $ms.Dispose()
        $cts.Dispose()
    }
}

function Wait-WsState {
    param(
        [System.Net.WebSockets.ClientWebSocket]$Ws,
        [scriptblock]$Predicate,
        [string]$Description,
        [int]$TimeoutMs = 6000
    )
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $seen = @()
    while ($sw.ElapsedMilliseconds -lt $TimeoutMs) {
        $remaining = [Math]::Max(200, [int]($TimeoutMs - $sw.ElapsedMilliseconds))
        $msg = Read-WsJson -Ws $Ws -TimeoutMs $remaining
        $seen += ($msg | ConvertTo-Json -Compress)
        if (& $Predicate $msg) {
            return $msg
        }
    }
    throw "Timed out waiting for WebSocket state ($Description). Seen: $($seen -join '; ')"
}

function Start-McpProcess {
    param(
        [string]$FilePath,
        [string]$Arguments
    )
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $FilePath
    $psi.Arguments = $Arguments
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.StandardOutputEncoding = New-Object System.Text.UTF8Encoding($false)
    $proc = New-Object System.Diagnostics.Process
    $proc.StartInfo = $psi
    [void]$proc.Start()
    $proc.BeginErrorReadLine()
    return $proc
}

function Invoke-McpRequest {
    param(
        [System.Diagnostics.Process]$Proc,
        [hashtable]$Payload,
        [int]$TimeoutMs = 5000
    )
    $json = $Payload | ConvertTo-Json -Depth 12 -Compress
    $Proc.StandardInput.WriteLine($json)
    $Proc.StandardInput.Flush()
    $task = $Proc.StandardOutput.ReadLineAsync()
    if (-not $task.Wait($TimeoutMs)) {
        throw "Timed out reading MCP stdout response for method $($Payload['method'])"
    }
    $line = $task.Result
    if ([string]::IsNullOrWhiteSpace($line)) {
        throw "MCP process closed stdout unexpectedly for method $($Payload['method'])"
    }
    return ($line | ConvertFrom-Json)
}

function Send-McpNotification {
    param(
        [System.Diagnostics.Process]$Proc,
        [hashtable]$Payload
    )
    $json = $Payload | ConvertTo-Json -Depth 12 -Compress
    $Proc.StandardInput.WriteLine($json)
    $Proc.StandardInput.Flush()
}

$guiProc = $null
$gitDiveMcpProc = $null
$AppMcpProc = $null
$ws = $null
$wsReplay = $null

try {
    # 1. Pre-flight checks: no dev server on 1420, no stale WS/bridge listeners, dist files & binary scans
    if ((Test-TcpPortOpen -Port 1420) -or (Test-TcpPortOpen -HostName "::1" -Port 1420)) {
        throw "Port 1420 is already listening; stop Vite dev server before running standalone runtime verification."
    }
    if ((Test-TcpPortOpen -Port 8787) -or (Test-TcpPortOpen -Port 8789)) {
        throw "Ports 8787/8789 are already in use before launching GitDive; close existing GitDive instance first."
    }
    if (-not (Test-Path $distIndex)) { throw "Missing dist/index.html at $distIndex" }
    if (-not (Test-Path $distCursor)) { throw "Missing dist/cursor.html at $distCursor" }
    $distHtml = Get-Content -Raw $distIndex
    if ($distHtml -notmatch "GitDive Notch") {
        throw "dist/index.html missing 'GitDive Notch'"
    }
    $mainJsFile = Get-ChildItem (Join-Path $gitDiveRoot "dist\assets\main-*.js") | Select-Object -First 1 -ExpandProperty Name
    if ([string]::IsNullOrWhiteSpace($mainJsFile)) {
        throw "Missing dist/assets/main-*.js bundle"
    }
    Write-Host "[OK] Pre-flight ports clear and dist/index.html ('GitDive Notch') + dist/cursor.html + $mainJsFile exist"

    Assert-BinaryAssets -ExePath $releaseExe -MainJsName $mainJsFile
    if (Test-Path $debugExe) {
        $dbgTime = (Get-Item $debugExe).LastWriteTime
        $distTime = (Get-Item $distIndex).LastWriteTime
        if ($dbgTime -ge $distTime) {
            Assert-BinaryAssets -ExePath $debugExe -MainJsName $mainJsFile
        } else {
            Write-Host "[INFO] Skipping stale debug binary ($debugExe, $dbgTime < dist $distTime)"
        }
    }

    # 2. Launch release GitDive GUI and wait for WS (8787) + bridge TCP (8789)
    $guiProc = Start-Process -FilePath $releaseExe -PassThru
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    $wsReady = $false
    $bridgeReady = $false
    while ($sw.ElapsedMilliseconds -lt 15000) {
        if ($guiProc.HasExited) {
            throw "GitDive GUI exited prematurely with code $($guiProc.ExitCode)"
        }
        if (-not $wsReady) { $wsReady = Test-TcpPortOpen -Port 8787 }
        if (-not $bridgeReady) { $bridgeReady = Test-TcpPortOpen -Port 8789 }
        if ($wsReady -and $bridgeReady) { break }
        Start-Sleep -Milliseconds 150
    }
    if (-not ($wsReady -and $bridgeReady)) {
        throw "Timed out waiting for GitDive listeners (8787=$wsReady, 8789=$bridgeReady)"
    }
    Write-Host "[OK] GitDive GUI PID=$($guiProc.Id) listening on 127.0.0.1:8787 (WS) and 127.0.0.1:8789 (Bridge)"

    $dpiAware = [RuntimeVerify.Win32]::EnablePerMonitorDpi()
    $mon = [RuntimeVerify.Win32]::GetPrimaryMonitorRect()

    # 3. Inspect top-level windows: no chrome-error DevTools, no console window, visible Notch at top-center
    $notchWin = $null
    $winSw = [System.Diagnostics.Stopwatch]::StartNew()
    while ($winSw.ElapsedMilliseconds -lt 8000) {
        $windows = [RuntimeVerify.Win32]::EnumerateWindows()
        foreach ($w in $windows) {
            if ($w.Title -like "*chrome-error://chromewebdata/*") {
                throw "Detected forbidden chrome-error window: '$($w.Title)' (PID=$($w.Pid))"
            }
            if ($w.Pid -eq $guiProc.Id -and $w.ClassName -eq "ConsoleWindowClass") {
                throw "Detected unexpected ConsoleWindowClass for GUI PID=$($guiProc.Id)"
            }
        }
        $candidate = $windows | Where-Object {
            $_.Pid -eq $guiProc.Id -and $_.Visible -and $_.Title -like "*GitDive*"
        } | Select-Object -First 1
        if ($null -ne $candidate) {
            $notchWin = $candidate
            if ([Math]::Abs($candidate.Rect.Top - $mon.Top) -le 10) {
                break
            }
        }
        Start-Sleep -Milliseconds 200
    }
    if ($null -eq $notchWin) {
        throw "Visible 'GitDive' Notch window not found for GUI PID=$($guiProc.Id)"
    }

    $scale = if ($dpiAware) { [double]$notchWin.Dpi / 96.0 } else { 1.0 }
    $actualWidth = $notchWin.Rect.Right - $notchWin.Rect.Left
    $expectedWidth = 520.0 * $scale
    $relTop = $notchWin.Rect.Top - $mon.Top
    $winCenterX = ($notchWin.Rect.Left + $notchWin.Rect.Right) / 2.0
    $monCenterX = ($mon.Left + $mon.Right) / 2.0

    if ($relTop -gt 10 -or $relTop -lt -10) {
        throw "Notch window top y=$($notchWin.Rect.Top) (monitor top=$($mon.Top)) is not near top edge (y <= 10)"
    }
    if ([Math]::Abs($actualWidth - $expectedWidth) -gt 32) {
        throw "Notch window width=$actualWidth does not match expected ~520*scale ($expectedWidth, dpi=$($notchWin.Dpi))"
    }
    if ([Math]::Abs($winCenterX - $monCenterX) -gt 32) {
        throw "Notch window centerX=$winCenterX is not centered on primary monitor centerX=$monCenterX"
    }
    Write-Host "[OK] Notch window visible at top-center (top=$($notchWin.Rect.Top), width=$actualWidth, expected=$expectedWidth, dpi=$($notchWin.Dpi))"

    # 4. Connect ClientWebSocket to ws://127.0.0.1:8787
    $ws = New-Object System.Net.WebSockets.ClientWebSocket
    $ctsConnect = New-Object System.Threading.CancellationTokenSource(5000)
    try {
        [void]$ws.ConnectAsync([Uri]"ws://127.0.0.1:8787", $ctsConnect.Token).GetAwaiter().GetResult()
    } finally {
        $ctsConnect.Dispose()
    }
    if ($ws.State -ne [System.Net.WebSockets.WebSocketState]::Open) {
        throw "WebSocket failed to open (state=$($ws.State))"
    }
    Write-Host "[OK] WebSocket connected to ws://127.0.0.1:8787 (state=$($ws.State))"

    # 5. Spawn gitdive.exe mcp and verify Claude Code move -> cursor moved + WS active -> cooldown ready
    $beforePos = [RuntimeVerify.Win32]::CursorPos()
    $targetX = 0.52
    $targetY = 0.52
    $monW = [Math]::Max(1, $mon.Right - $mon.Left)
    $monH = [Math]::Max(1, $mon.Bottom - $mon.Top)
    if ([Math]::Abs(($beforePos.X - $mon.Left) / [double]$monW - 0.52) -lt 0.03 -and
        [Math]::Abs(($beforePos.Y - $mon.Top) / [double]$monH - 0.52) -lt 0.03) {
        $targetX = 0.42
        $targetY = 0.42
    }

    $gitDiveMcpProc = Start-McpProcess -FilePath $releaseExe -Arguments "mcp"
    $initResp = Invoke-McpRequest -Proc $gitDiveMcpProc -Payload @{
        jsonrpc = "2.0"
        id = 1
        method = "initialize"
        params = @{
            protocolVersion = "2024-11-05"
            clientInfo = @{ name = "Claude Code"; version = "1.0" }
            capabilities = @{}
        }
    }
    if ($null -eq $initResp.result) {
        throw "gitdive mcp initialize failed: $($initResp | ConvertTo-Json -Compress)"
    }
    Send-McpNotification -Proc $gitDiveMcpProc -Payload @{
        jsonrpc = "2.0"
        method = "notifications/initialized"
    }

    $actResp = Invoke-McpRequest -Proc $gitDiveMcpProc -TimeoutMs 8000 -Payload @{
        jsonrpc = "2.0"
        id = 2
        method = "tools/call"
        params = @{
            name = "desktop_act"
            arguments = @{
                action = "move"
                x = $targetX
                y = $targetY
            }
        }
    }
    if ($null -eq $actResp.result -or $actResp.result.isError -eq $true) {
        throw "gitdive mcp desktop_act move failed: $($actResp | ConvertTo-Json -Compress)"
    }

    $afterPos = [RuntimeVerify.Win32]::CursorPos()
    if ($afterPos.X -eq $beforePos.X -and $afterPos.Y -eq $beforePos.Y) {
        throw "Cursor position did not change after gitdive mcp move ($($beforePos.X),$($beforePos.Y))"
    }

    $activeFrame = Wait-WsState -Ws $ws -Description "Claude Code active" -TimeoutMs 5000 -Predicate {
        param($m) $m.status -eq "active" -and $m.agentName -eq "Claude Code"
    }
    Write-Host "[OK] gitdive mcp move verified: cursor ($($beforePos.X),$($beforePos.Y))->($($afterPos.X),$($afterPos.Y)), WS active agentName=$($activeFrame.agentName)"

    $cooldownFrame = Wait-WsState -Ws $ws -Description "cooldown ready after Claude Code" -TimeoutMs 7000 -Predicate {
        param($m) $m.status -eq "ready" -and $m.agentName -eq "GitDive"
    }
    Write-Host "[OK] Cooldown standby confirmed: status=$($cooldownFrame.status), agentName=$($cooldownFrame.agentName)"

    # Confirm latest_state standby replay on fresh WebSocket connect/reconnect
    $wsReplay = New-Object System.Net.WebSockets.ClientWebSocket
    $ctsReplay = New-Object System.Threading.CancellationTokenSource(5000)
    try {
        [void]$wsReplay.ConnectAsync([Uri]"ws://127.0.0.1:8787", $ctsReplay.Token).GetAwaiter().GetResult()
    } finally {
        $ctsReplay.Dispose()
    }
    $replayed = Wait-WsState -Ws $wsReplay -Description "replayed standby on reconnect" -TimeoutMs 5000 -Predicate {
        param($m) $m.status -eq "ready" -and $m.agentName -eq "GitDive"
    }
    Write-Host "[OK] Reconnect standby replay confirmed: status=$($replayed.status), agentName=$($replayed.agentName)"
    $wsReplay.Abort()
    $wsReplay.Dispose()
    $wsReplay = $null

    $gitDiveMcpProc.StandardInput.Close()
    [void]$gitDiveMcpProc.WaitForExit(3000)

    # 6. Conditional App MCP verification if App.exe is built
    $AppExe = @(
        (Join-Path $AppRoot "target\release\App.exe"),
        (Join-Path $AppRoot "target\debug\App.exe")
    ) | Where-Object { Test-Path $_ } | Select-Object -First 1

    if ($null -ne $AppExe) {
        $beforeDd = [RuntimeVerify.Win32]::CursorPos()
        $ddX = 0.48
        $ddY = 0.48
        if ([Math]::Abs(($beforeDd.X - $mon.Left) / [double]$monW - 0.48) -lt 0.03 -and
            [Math]::Abs(($beforeDd.Y - $mon.Top) / [double]$monH - 0.48) -lt 0.03) {
            $ddX = 0.58
            $ddY = 0.58
        }

        $AppMcpProc = Start-McpProcess -FilePath $AppExe -Arguments "mcp --headless"
        $ddInit = Invoke-McpRequest -Proc $AppMcpProc -Payload @{
            jsonrpc = "2.0"
            id = 1
            method = "initialize"
            params = @{
                protocolVersion = "2025-06-18"
                clientInfo = @{ name = "Gemini CLI"; version = "1.0" }
                capabilities = @{}
            }
        }
        if ($null -eq $ddInit.result) {
            throw "App mcp initialize failed: $($ddInit | ConvertTo-Json -Compress)"
        }
        Send-McpNotification -Proc $AppMcpProc -Payload @{
            jsonrpc = "2.0"
            method = "notifications/initialized"
        }

        $ddAct = Invoke-McpRequest -Proc $AppMcpProc -TimeoutMs 8000 -Payload @{
            jsonrpc = "2.0"
            id = 2
            method = "tools/call"
            params = @{
                name = "desktop_act"
                arguments = @{
                    action = @{
                        move = @{
                            target = @{
                                point = @{ x = $ddX; y = $ddY }
                            }
                        }
                    }
                }
            }
        }
        if ($null -eq $ddAct.result -or $ddAct.result.isError -eq $true) {
            throw "App mcp desktop_act move failed: $($ddAct | ConvertTo-Json -Compress)"
        }

        $afterDd = [RuntimeVerify.Win32]::CursorPos()
        if ($afterDd.X -eq $beforeDd.X -and $afterDd.Y -eq $beforeDd.Y) {
            throw "Cursor position did not change after App mcp move ($($beforeDd.X),$($beforeDd.Y))"
        }

        $ddActive = Wait-WsState -Ws $ws -Description "Gemini CLI active" -TimeoutMs 5000 -Predicate {
            param($m) $m.status -eq "active" -and $m.agentName -eq "Gemini CLI"
        }
        Write-Host "[OK] App mcp move verified ($AppExe): cursor ($($beforeDd.X),$($beforeDd.Y))->($($afterDd.X),$($afterDd.Y)), WS active agentName=$($ddActive.agentName)"

        $ddCooldown = Wait-WsState -Ws $ws -Description "cooldown ready after Gemini CLI" -TimeoutMs 7000 -Predicate {
            param($m) $m.status -eq "ready"
        }
        Write-Host "[OK] App cooldown standby confirmed: status=$($ddCooldown.status)"

        $AppMcpProc.StandardInput.Close()
        [void]$AppMcpProc.WaitForExit(3000)
    } else {
        Write-Host "[SKIP] App.exe not built in target\release or target\debug; skipping App live binary check."
    }

    Write-Host "[PASS] All GitDive runtime checks succeeded."
} finally {
    foreach ($sock in @($ws, $wsReplay)) {
        if ($null -ne $sock) {
            try { $sock.Abort() } catch { }
            try { $sock.Dispose() } catch { }
        }
    }
    foreach ($proc in @($gitDiveMcpProc, $AppMcpProc, $guiProc)) {
        if ($null -ne $proc) {
            try {
                if (-not $proc.HasExited) {
                    $proc.Kill()
                    $proc.WaitForExit(3000) | Out-Null
                }
            } catch { }
            try { $proc.Dispose() } catch { }
        }
    }
    try {
        [void][RuntimeVerify.Win32]::RestoreCursors()
    } catch { }
}
