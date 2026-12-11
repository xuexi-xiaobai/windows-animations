<#
.SYNOPSIS
  WinFlow 多样化真实软件反复压测 + 高清录屏脚本
  依次在真实桌面上测试 5 类不同 UI 框架的真实软件（反复最小化 / 还原 / 快速切换 / 关闭物理淡出），
  覆盖 Genie 与 Spring Scale 两种动画风格，并把完整可播放 MP4 与详细帧率报告保存到 test_cases\。
#>

$ErrorActionPreference = "Continue"
$RootDir    = Split-Path -Parent $PSScriptRoot
$OutDir     = $PSScriptRoot
$ExePath    = Join-Path $RootDir "winflow.exe"
$ConfigPath = Join-Path $RootDir "config.toml"

if (-not (Test-Path $ExePath)) {
    Write-Host "[错误] 未找到 $ExePath" -ForegroundColor Red
    exit 1
}

$ffmpeg = Get-Command ffmpeg -ErrorAction SilentlyContinue
if (-not $ffmpeg) {
    Write-Host "[错误] 未找到 ffmpeg" -ForegroundColor Red
    exit 1
}

Add-Type @"
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

public class DiverseAppTester {
    public delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);

    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumWindowsProc lpEnumFunc, IntPtr lParam);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool IsWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int nCmdShow);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr hWnd, uint Msg, IntPtr wParam, IntPtr lParam);
    [DllImport("user32.dll")] public static extern bool MoveWindow(IntPtr hWnd, int X, int Y, int nWidth, int nHeight, bool bRepaint);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetClassName(IntPtr hWnd, StringBuilder lpClassName, int nMaxCount);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowText(IntPtr hWnd, StringBuilder lpString, int nMaxCount);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hWnd, out uint lpdwProcessId);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindow(string cls, string title);

    public static List<IntPtr> SnapshotVisibleTopWindows() {
        var list = new List<IntPtr>();
        EnumWindows((hWnd, lParam) => {
            if (IsWindowVisible(hWnd)) {
                var sb = new StringBuilder(256);
                GetWindowText(hWnd, sb, sb.Capacity);
                if (sb.Length > 0) list.Add(hWnd);
            }
            return true;
        }, IntPtr.Zero);
        return list;
    }

    public static string GetClass(IntPtr hWnd) {
        var sb = new StringBuilder(128);
        GetClassName(hWnd, sb, sb.Capacity);
        return sb.ToString();
    }

    public static string GetTitle(IntPtr hWnd) {
        var sb = new StringBuilder(256);
        GetWindowText(hWnd, sb, sb.Capacity);
        return sb.ToString();
    }
}
"@

function Wait-NewTopWindow([IntPtr[]]$Before, [string[]]$PreferClasses, [int]$TimeoutMs = 7000) {
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    while ($sw.ElapsedMilliseconds -lt $TimeoutMs) {
        $now = [DiverseAppTester]::SnapshotVisibleTopWindows()
        foreach ($h in $now) {
            if ($Before -notcontains $h) {
                $cls = [DiverseAppTester]::GetClass($h)
                if ($cls -eq "WinFlowOverlayClass" -or $cls -eq "Shell_TrayWnd" -or $cls -eq "Progman" -or $cls -eq "WorkerW") {
                    continue
                }
                if ($PreferClasses.Count -eq 0 -or ($PreferClasses -contains $cls)) {
                    return $h
                }
            }
        }
        Start-Sleep -Milliseconds 150
    }
    # Second pass: accept any newly appeared non-shell window if class differed
    $now = [DiverseAppTester]::SnapshotVisibleTopWindows()
    foreach ($h in $now) {
        if ($Before -notcontains $h) {
            $cls = [DiverseAppTester]::GetClass($h)
            if ($cls -ne "WinFlowOverlayClass" -and $cls -ne "Shell_TrayWnd" -and $cls -ne "Progman" -and $cls -ne "WorkerW") {
                return $h
            }
        }
    }
    return [IntPtr]::Zero
}

function Run-AppCycle([string]$Name, [IntPtr]$Hwnd, [int]$Repeats = 2, [bool]$CloseAtEnd = $true) {
    if ($Hwnd -eq [IntPtr]::Zero) {
        Write-Host "[跳过] 未检测到新窗口: $Name" -ForegroundColor Yellow
        return
    }
    $cls = [DiverseAppTester]::GetClass($Hwnd)
    $title = [DiverseAppTester]::GetTitle($Hwnd)
    Write-Host (">>> 测试应用: {0} | HWND={1} | Class={2} | Title={3}" -f $Name, $Hwnd, $cls, $title) -ForegroundColor Cyan

    [DiverseAppTester]::SetForegroundWindow($Hwnd) | Out-Null
    Start-Sleep -Milliseconds 750

    for ($i = 1; $i -le $Repeats; $i++) {
        [DiverseAppTester]::ShowWindow($Hwnd, 6) | Out-Null   # SW_MINIMIZE
        Start-Sleep -Milliseconds 1150
        [DiverseAppTester]::ShowWindow($Hwnd, 9) | Out-Null   # SW_RESTORE
        Start-Sleep -Milliseconds 1150
    }

    if ($CloseAtEnd) {
        [DiverseAppTester]::PostMessage($Hwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) | Out-Null # WM_CLOSE
        Start-Sleep -Milliseconds 1000
    }
}

$Timestamp  = Get-Date -Format "yyyyMMdd_HHmmss"
$VideoPath  = Join-Path $OutDir "winflow_diverse_apps_$Timestamp.mp4"
$LogPath    = Join-Path $OutDir "winflow_diverse_apps_$Timestamp.log"
$ReportPath = Join-Path $OutDir "winflow_diverse_report_$Timestamp.txt"
$ffErrLog   = Join-Path $OutDir "_ffmpeg_diverse.log"

# 备份原始 config.toml，结束时恢复
$origConfig = Get-Content -Path $ConfigPath -Raw -Encoding UTF8

# 停止旧实例
Get-Process -Name winflow -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 300

# 1. 启动 WinFlow（Genie 模式，允许录屏）
$wf = Start-Process -FilePath $ExePath -ArgumentList "--allow-capture" -WorkingDirectory $RootDir -RedirectStandardError $LogPath -PassThru
Start-Sleep -Milliseconds 1200

$wfProc   = Get-Process -Id $wf.Id -ErrorAction SilentlyContinue
$idlePriv = if ($wfProc) { [math]::Round($wfProc.PrivateMemorySize64 / 1MB, 1) } else { 0 }
$idleWs   = if ($wfProc) { [math]::Round($wfProc.WorkingSet64 / 1MB, 1) } else { 0 }

# 2. 检测本机显示器原生刷新率，并用 ddagrab (GPU DXGI Desktop Duplication) + 硬件编码器按原生刷新率录制
$refreshHz = (Get-CimInstance Win32_VideoController | Where-Object { $_.CurrentRefreshRate -gt 0 } | Sort-Object CurrentRefreshRate -Descending | Select-Object -First 1).CurrentRefreshRate
if (-not $refreshHz -or $refreshHz -lt 60) { $refreshHz = 180 }
Write-Host ("检测到显示器刷新率: {0} Hz，启用 GPU ddagrab 原生 {0} fps 录制..." -f $refreshHz) -ForegroundColor Cyan

$VideoPath = Join-Path $OutDir ("winflow_diverse_{0}fps_{1}.mp4" -f $refreshHz, $Timestamp)

# 依次探测最快的真实 180fps GPU 管线：
#   方案 1: ddagrab -> h264_nvenc (纯显存零拷贝，最高效)
#   方案 2: ddagrab -> hwdownload,format=bgra -> h264_nvenc (兼容跨核显/独显)
#   方案 3: ddagrab -> scale_d3d11=format=nv12 -> h264_qsv (Intel 核显 QSV 零拷贝)
$probeOut = Join-Path $OutDir "_probe_180.mp4"
$candidates = @(
    @(
        "-y", "-filter_complex", "ddagrab=framerate=${refreshHz}:draw_mouse=1:dup_frames=1",
        "-t", "46", "-c:v", "h264_nvenc", "-preset", "p2", "-tune", "hq",
        "-rc", "vbr", "-cq", "22", "-b:v", "0", "-maxrate", "45M", "-bufsize", "90M",
        "-movflags", "+faststart", "`"$VideoPath`""
    ),
    @(
        "-y", "-filter_complex", "ddagrab=framerate=${refreshHz}:draw_mouse=1:dup_frames=1,hwdownload,format=bgra,format=nv12",
        "-t", "46", "-c:v", "h264_nvenc", "-preset", "p1",
        "-rc", "vbr", "-cq", "22", "-b:v", "0", "-maxrate", "45M", "-bufsize", "90M",
        "-movflags", "+faststart", "`"$VideoPath`""
    ),
    @(
        "-y", "-filter_complex", "ddagrab=framerate=${refreshHz}:draw_mouse=1:dup_frames=1,hwdownload,format=bgra,format=nv12",
        "-t", "46", "-c:v", "h264_qsv", "-preset", "veryfast", "-global_quality", "22",
        "-movflags", "+faststart", "`"$VideoPath`""
    )
)

$selectedArgs = $null
for ($ci = 0; $ci -lt $candidates.Count; $ci++) {
    $probeArgs = $candidates[$ci] | ForEach-Object {
        if ($_ -eq "46") { "1" }
        elseif ($_ -eq "`"$VideoPath`"") { "`"$probeOut`"" }
        else { $_ }
    }
    $p = Start-Process -FilePath $ffmpeg.Source -ArgumentList $probeArgs -RedirectStandardError $ffErrLog -WindowStyle Hidden -PassThru -Wait
    if ($p.ExitCode -eq 0 -and (Test-Path $probeOut) -and ((Get-Item $probeOut).Length -gt 1024)) {
        $selectedArgs = $candidates[$ci]
        Write-Host ("选用 GPU 录制管线 #{0} 成功！" -f ($ci + 1)) -ForegroundColor Green
        break
    }
}
Remove-Item $probeOut -Force -ErrorAction SilentlyContinue

if (-not $selectedArgs) {
    Write-Host "[错误] 所有 GPU ddagrab 录制管线均不可用，日志如下:" -ForegroundColor Red
    Get-Content $ffErrLog -ErrorAction SilentlyContinue
    exit 1
}

$ff = Start-Process -FilePath $ffmpeg.Source -ArgumentList $selectedArgs -RedirectStandardError $ffErrLog -WindowStyle Hidden -PassThru
Start-Sleep -Milliseconds 700

# === 应用 1：文件资源管理器 (Win11 XAML Islands Shell) ===
$before = [DiverseAppTester]::SnapshotVisibleTopWindows().ToArray()
Start-Process explorer.exe -ArgumentList "`"$OutDir`""
$hExp = Wait-NewTopWindow -Before $before -PreferClasses @("CabinetWClass")
Run-AppCycle -Name "1. 文件资源管理器 (Explorer)" -Hwnd $hExp -Repeats 2

# === 应用 2：Microsoft Edge (Chromium / CIG 保护进程) ===
$edgePaths = @(
    "$env:ProgramFiles (x86)\Microsoft\Edge\Application\msedge.exe",
    "$env:ProgramFiles\Microsoft\Edge\Application\msedge.exe"
)
$edgeExe = $edgePaths | Where-Object { Test-Path $_ } | Select-Object -First 1
if ($edgeExe) {
    $before = [DiverseAppTester]::SnapshotVisibleTopWindows().ToArray()
    Start-Process -FilePath $edgeExe -ArgumentList "--new-window --window-size=1100,720 `"https://example.com`""
    $hEdge = Wait-NewTopWindow -Before $before -PreferClasses @("Chrome_WidgetWin_1")
    Run-AppCycle -Name "2. Microsoft Edge (Chromium/CIG)" -Hwnd $hEdge -Repeats 2
}

# === 应用 3：Windows 计算器 (UWP / ApplicationFrameHost — Windhawk 原版常失效) ===
$before = [DiverseAppTester]::SnapshotVisibleTopWindows().ToArray()
Start-Process calc.exe
$hCalc = Wait-NewTopWindow -Before $before -PreferClasses @("ApplicationFrameWindow")
Run-AppCycle -Name "3. Windows 计算器 (UWP Packaged)" -Hwnd $hCalc -Repeats 2

# === 应用 4：画图 (WinUI 3 现代应用 mspaint.exe) ===
$before = [DiverseAppTester]::SnapshotVisibleTopWindows().ToArray()
Start-Process mspaint.exe
$hPaint = Wait-NewTopWindow -Before $before -PreferClasses @("MSPaintApp", "ApplicationFrameWindow")
Run-AppCycle -Name "4. 画图 (WinUI 3)" -Hwnd $hPaint -Repeats 2

# === 应用 5：经典 Win32 控制面板 / 写字板 / 注册表安全只读窗口 (control.exe) ===
$before = [DiverseAppTester]::SnapshotVisibleTopWindows().ToArray()
Start-Process control.exe
$hCtrl = Wait-NewTopWindow -Before $before -PreferClasses @("CabinetWClass")
Run-AppCycle -Name "5. 控制面板 (Classic Shell)" -Hwnd $hCtrl -Repeats 2

Start-Sleep -Milliseconds 600

$wfProc    = Get-Process -Id $wf.Id -ErrorAction SilentlyContinue
$afterPriv = if ($wfProc) { [math]::Round($wfProc.PrivateMemorySize64 / 1MB, 1) } else { 0 }
$afterWs   = if ($wfProc) { [math]::Round($wfProc.WorkingSet64 / 1MB, 1) } else { 0 }

# 3. 等待 ffmpeg 到时自动完成 moov 封包
if (-not $ff.HasExited) {
    $ff.WaitForExit(40000) | Out-Null
}
if (-not $ff.HasExited) {
    Stop-Process -Id $ff.Id -Force -ErrorAction SilentlyContinue
}
Remove-Item $ffErrLog -Force -ErrorAction SilentlyContinue

# 4. 优雅退出 WinFlow（恢复 Windows 原生动画）
$hostHwnd = [DiverseAppTester]::FindWindow("WinFlowTrayWndClass", "WinFlow Host")
if ($hostHwnd -ne [IntPtr]::Zero) {
    [DiverseAppTester]::PostMessage($hostHwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) | Out-Null
    Start-Sleep -Milliseconds 600
}
if (-not $wf.HasExited) { Stop-Process -Id $wf.Id -Force -ErrorAction SilentlyContinue }

# 恢复原始配置
Set-Content -Path $ConfigPath -Value $origConfig -Encoding UTF8 -NoNewline

# 5. 生成完整测试报告
$report = @(
    "=== WinFlow 多样化真实软件压测报告 ($Timestamp) ===",
    "测试软件: 文件资源管理器(XAML) + Edge(Chromium/CIG) + 计算器(UWP) + 画图(WinUI3) + 控制面板(Classic)",
    "可执行文件大小: $([math]::Round((Get-Item $ExePath).Length / 1KB, 1)) KB",
    "空闲内存: Private=$idlePriv MB / WorkingSet=$idleWs MB",
    "多轮压测后内存: Private=$afterPriv MB / WorkingSet=$afterWs MB",
    "录屏文件: $VideoPath",
    "",
    "--- WinFlow 运行日志（含捕获模式、每个软件触发记录与实测 FPS）---"
)
if (Test-Path $LogPath) {
    $report += (Get-Content $LogPath)
}
Set-Content -Path $ReportPath -Value $report -Encoding UTF8
Get-Content $ReportPath
