<#
.SYNOPSIS
  WinFlow 真实桌面 + 真实软件自动化测试与录屏脚本
  测试对象：
    1. 文件资源管理器 (explorer.exe - 原生 Win11 窗口)
    2. Microsoft Edge (msedge.exe - Chromium/CIG 保护窗口，验证零注入优势)
  不会关闭你原本已打开的任何窗口，仅操作脚本新创建的测试窗口。
#>

$ErrorActionPreference = "Continue"
$RootDir = Split-Path -Parent $PSScriptRoot
$OutDir  = $PSScriptRoot
$ExePath = Join-Path $RootDir "winflow.exe"

if (-not (Test-Path $ExePath)) {
    Write-Host "[错误] 未找到 $ExePath，请先在项目根目录运行 cargo build --release" -ForegroundColor Red
    exit 1
}

$ffmpeg = Get-Command ffmpeg -ErrorAction SilentlyContinue
if (-not $ffmpeg) {
    Write-Host "[错误] 未在 PATH 中找到 ffmpeg，无法录屏。" -ForegroundColor Red
    exit 1
}

Add-Type @"
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;

public class RealDesktopTester {
    public delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);

    [DllImport("user32.dll")] public static extern bool EnumWindows(EnumWindowsProc lpEnumFunc, IntPtr lParam);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int nCmdShow);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr hWnd, uint Msg, IntPtr wParam, IntPtr lParam);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetClassName(IntPtr hWnd, StringBuilder lpClassName, int nMaxCount);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindow(string cls, string title);

    public static List<IntPtr> GetVisibleWindowsByClass(string targetClass) {
        var result = new List<IntPtr>();
        EnumWindows((hWnd, lParam) => {
            if (IsWindowVisible(hWnd)) {
                var sb = new StringBuilder(128);
                GetClassName(hWnd, sb, sb.Capacity);
                if (string.Equals(sb.ToString(), targetClass, StringComparison.OrdinalIgnoreCase)) {
                    result.Add(hWnd);
                }
            }
            return true;
        }, IntPtr.Zero);
        return result;
    }
}
"@

function Wait-NewWindow([string]$ClassName, [IntPtr[]]$Existing, [int]$TimeoutMs = 6000) {
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    while ($sw.ElapsedMilliseconds -lt $TimeoutMs) {
        $now = [RealDesktopTester]::GetVisibleWindowsByClass($ClassName)
        foreach ($h in $now) {
            if ($Existing -notcontains $h) {
                return $h
            }
        }
        Start-Sleep -Milliseconds 150
    }
    return [IntPtr]::Zero
}

function Exercise-Window([string]$Label, [IntPtr]$Hwnd) {
    if ($Hwnd -eq [IntPtr]::Zero) {
        Write-Host "[跳过] 未能捕获到新的 $Label 窗口" -ForegroundColor Yellow
        return
    }
    Write-Host ">>> 正在测试真实软件: $Label (HWND=$Hwnd)" -ForegroundColor Cyan
    [RealDesktopTester]::SetForegroundWindow($Hwnd) | Out-Null
    Start-Sleep -Milliseconds 900

    Write-Host "    - 最小化 (Genie / SpringScale)..."
    [RealDesktopTester]::ShowWindow($Hwnd, 6) | Out-Null   # SW_MINIMIZE
    Start-Sleep -Milliseconds 950

    Write-Host "    - 还原..."
    [RealDesktopTester]::ShowWindow($Hwnd, 9) | Out-Null   # SW_RESTORE
    Start-Sleep -Milliseconds 950

    Write-Host "    - 第二次最小化..."
    [RealDesktopTester]::ShowWindow($Hwnd, 6) | Out-Null   # SW_MINIMIZE
    Start-Sleep -Milliseconds 950

    Write-Host "    - 还原..."
    [RealDesktopTester]::ShowWindow($Hwnd, 9) | Out-Null   # SW_RESTORE
    Start-Sleep -Milliseconds 950

    Write-Host "    - 关闭窗口 (物理淡出)..."
    [RealDesktopTester]::PostMessage($Hwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) | Out-Null # WM_CLOSE
    Start-Sleep -Milliseconds 900
}

$Timestamp  = Get-Date -Format "yyyyMMdd_HHmmss"
$VideoPath  = Join-Path $OutDir "winflow_real_desktop_$Timestamp.mp4"
$LogPath    = Join-Path $OutDir "winflow_real_desktop_$Timestamp.log"
$ReportPath = Join-Path $OutDir "winflow_real_report_$Timestamp.txt"

Write-Host "=====================================================" -ForegroundColor Cyan
Write-Host "  WinFlow 真实桌面 & 真实软件自动化录屏测试" -ForegroundColor Cyan
Write-Host "=====================================================" -ForegroundColor Cyan
Write-Host "输出视频: $VideoPath"
Write-Host "运行日志: $LogPath"
Write-Host "[提示] 请确保 Windhawk 的 windows-animations 模组已暂时关闭。" -ForegroundColor Yellow
Start-Sleep -Milliseconds 1000

# 停止旧实例
Get-Process -Name winflow -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 300

# 1. 启动 WinFlow（带 --allow-capture 以便 ffmpeg 完整录到覆盖层）
$wf = Start-Process -FilePath $ExePath -ArgumentList "--allow-capture" -WorkingDirectory $RootDir -RedirectStandardError $LogPath -PassThru
Start-Sleep -Milliseconds 1200

$wfProc   = Get-Process -Id $wf.Id -ErrorAction SilentlyContinue
$idlePriv = if ($wfProc) { [math]::Round($wfProc.PrivateMemorySize64 / 1MB, 1) } else { 0 }
$idleWs   = if ($wfProc) { [math]::Round($wfProc.WorkingSet64 / 1MB, 1) } else { 0 }
Write-Host ("WinFlow 已启动: PID={0}, 空闲私有内存={1} MB, 工作集={2} MB" -f $wf.Id, $idlePriv, $idleWs)

# 2. 启动 ffmpeg 60fps 真实桌面录屏（用 -t 固定时长自动优雅封包 moov，不阻塞 stderr 管道）
$ffErrLog = Join-Path $OutDir "_ffmpeg_stderr.log"
$ffArgs = @(
    "-y",
    "-f", "gdigrab",
    "-framerate", "60",
    "-t", "16",
    "-i", "desktop",
    "-vf", "scale=1920:-2",
    "-c:v", "libx264",
    "-preset", "ultrafast",
    "-crf", "20",
    "-pix_fmt", "yuv420p",
    "`"$VideoPath`""
)
$ff = Start-Process -FilePath $ffmpeg.Source -ArgumentList $ffArgs -RedirectStandardError $ffErrLog -WindowStyle Hidden -PassThru
Start-Sleep -Milliseconds 800

# 3. 真实软件 1：文件资源管理器 (explorer.exe)
$existingExplorer = [RealDesktopTester]::GetVisibleWindowsByClass("CabinetWClass").ToArray()
Start-Process explorer.exe -ArgumentList "`"$OutDir`""
$expHwnd = Wait-NewWindow -ClassName "CabinetWClass" -Existing $existingExplorer
Exercise-Window -Label "文件资源管理器 (Explorer)" -Hwnd $expHwnd

# 4. 真实软件 2：Microsoft Edge (msedge.exe - Chromium / CIG 保护进程)
$edgePaths = @(
    "$env:ProgramFiles (x86)\Microsoft\Edge\Application\msedge.exe",
    "$env:ProgramFiles\Microsoft\Edge\Application\msedge.exe"
)
$edgeExe = $edgePaths | Where-Object { Test-Path $_ } | Select-Object -First 1
if ($edgeExe) {
    $existingEdge = [RealDesktopTester]::GetVisibleWindowsByClass("Chrome_WidgetWin_1").ToArray()
    Start-Process -FilePath $edgeExe -ArgumentList "--new-window --window-size=1080,700 `"about:blank`""
    $edgeHwnd = Wait-NewWindow -ClassName "Chrome_WidgetWin_1" -Existing $existingEdge
    Exercise-Window -Label "Microsoft Edge (Chromium/CIG)" -Hwnd $edgeHwnd
} else {
    Write-Host "[跳过] 未检测到 msedge.exe" -ForegroundColor Yellow
}

Start-Sleep -Milliseconds 600

$wfProc    = Get-Process -Id $wf.Id -ErrorAction SilentlyContinue
$afterPriv = if ($wfProc) { [math]::Round($wfProc.PrivateMemorySize64 / 1MB, 1) } else { 0 }
$afterWs   = if ($wfProc) { [math]::Round($wfProc.WorkingSet64 / 1MB, 1) } else { 0 }

# 5. 等待 ffmpeg 到达 -t 时长后自行优雅封包 MP4 并退出
if (-not $ff.HasExited) {
    $ff.WaitForExit(20000) | Out-Null
}
if (-not $ff.HasExited) {
    Stop-Process -Id $ff.Id -Force -ErrorAction SilentlyContinue
}
Remove-Item $ffErrLog -Force -ErrorAction SilentlyContinue

# 6. 优雅退出 WinFlow（恢复 Windows 原生动画开关）
$hostHwnd = [RealDesktopTester]::FindWindow("WinFlowTrayWndClass", "WinFlow Host")
if ($hostHwnd -ne [IntPtr]::Zero) {
    [RealDesktopTester]::PostMessage($hostHwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) | Out-Null
    Start-Sleep -Milliseconds 600
}
if (-not $wf.HasExited) { Stop-Process -Id $wf.Id -Force -ErrorAction SilentlyContinue }

# 7. 输出汇总报告
$report = @(
    "=== WinFlow 真实桌面实机测试报告 ($Timestamp) ===",
    "可执行文件大小: $([math]::Round((Get-Item $ExePath).Length / 1KB, 1)) KB",
    "空闲内存: Private=$idlePriv MB / WorkingSet=$idleWs MB",
    "动画后内存: Private=$afterPriv MB / WorkingSet=$afterWs MB",
    "录屏视频: $VideoPath",
    "",
    "--- WinFlow 运行日志（含捕获模式、触发记录与实测 FPS）---"
)
if (Test-Path $LogPath) {
    $report += (Get-Content $LogPath)
}
Set-Content -Path $ReportPath -Value $report -Encoding UTF8

Write-Host ""
Write-Host "实机测试完成！" -ForegroundColor Green
Write-Host "录屏视频: $VideoPath" -ForegroundColor Green
Write-Host "测试报告: $ReportPath" -ForegroundColor Green
Get-Content $ReportPath
