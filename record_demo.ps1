#Requires -Version 5.1
[CmdletBinding()]
param(
    [int]$Fps = 180,
    [int]$Height = 720,
    [int]$Duration = 0,
    [int]$Countdown = 3,
    [int]$Cq = 19,
    [string]$OutputPath = "",
    [switch]$DryRun,
    [switch]$UseCpuFallback,
    [switch]$SkipFlowStage,
    [switch]$SkipWinFlow
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

try {
    [Console]::OutputEncoding = [System.Text.Encoding]::UTF8
} catch {
}
$OutputEncoding = [System.Text.Encoding]::UTF8

# Win32 helpers (C# 5 compatible for Windows PowerShell 5.1)
if (-not ("FlowStageDemo.NativeMethods" -as [Type])) {
    Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;

namespace FlowStageDemo {
    public static class NativeMethods {
        [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Auto)]
        public struct DEVMODE {
            [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)]
            public string dmDeviceName;
            public short dmSpecVersion;
            public short dmDriverVersion;
            public short dmSize;
            public short dmDriverExtra;
            public int dmFields;
            public int dmPositionX;
            public int dmPositionY;
            public int dmDisplayOrientation;
            public int dmDisplayFixedOutput;
            public short dmColor;
            public short dmDuplex;
            public short dmYResolution;
            public short dmTTOption;
            public short dmCollate;
            [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)]
            public string dmFormName;
            public short dmLogPixels;
            public int dmBitsPerPel;
            public int dmPelsWidth;
            public int dmPelsHeight;
            public int dmDisplayFlags;
            public int dmDisplayFrequency;
        }

        private const int ENUM_CURRENT_SETTINGS = -1;

        [DllImport("user32.dll", CharSet = CharSet.Auto)]
        private static extern bool EnumDisplaySettings(string lpszDeviceName, int iModeNum, ref DEVMODE lpDevMode);

        [DllImport("user32.dll")]
        private static extern short GetAsyncKeyState(int vKey);

        public static int[] GetPrimaryDisplayMode() {
            DEVMODE dm = new DEVMODE();
            dm.dmSize = (short)Marshal.SizeOf(typeof(DEVMODE));
            if (EnumDisplaySettings(null, ENUM_CURRENT_SETTINGS, ref dm)) {
                return new int[] { dm.dmPelsWidth, dm.dmPelsHeight, dm.dmDisplayFrequency };
            }
            return new int[] { 0, 0, 0 };
        }

        public static bool IsStopHotkeyPressed() {
            // VK_CONTROL = 0x11, VK_SHIFT = 0x10, VK_F9 = 0x78
            bool ctrl = (GetAsyncKeyState(0x11) & 0x8000) != 0;
            bool shift = (GetAsyncKeyState(0x10) & 0x8000) != 0;
            bool f9 = (GetAsyncKeyState(0x78) & 0x8000) != 0;
            return ctrl && shift && f9;
        }
    }
}
"@
}

function Format-CommandArgs {
    param([string[]]$Arguments)
    $formatted = New-Object System.Collections.Generic.List[string]
    foreach ($arg in $Arguments) {
        if ($arg -match '[\s"&|<>^]') {
            $escaped = $arg.Replace('"', '\"')
            $formatted.Add('"' + $escaped + '"')
        } else {
            $formatted.Add($arg)
        }
    }
    return ($formatted -join " ")
}

function Stop-FfmpegProcess {
    param(
        [System.Diagnostics.Process]$Process,
        [int]$WaitMs = 10000
    )
    if ($null -eq $Process) {
        return
    }
    try {
        if ($Process.HasExited) {
            return
        }
    } catch {
        return
    }

    try {
        # Send raw ASCII "q\n" without UTF-8 BOM so ffmpeg cleanly finalizes +faststart MP4
        $bytes = [byte[]]@(0x71, 0x0A)
        $Process.StandardInput.BaseStream.Write($bytes, 0, $bytes.Length)
        $Process.StandardInput.BaseStream.Flush()
    } catch {
    }

    $exited = $false
    try {
        $exited = $Process.WaitForExit($WaitMs)
    } catch {
        $exited = $false
    }

    if (-not $exited) {
        try {
            if (-not $Process.HasExited) {
                Write-Host "[警告] ffmpeg 未在 $($WaitMs)ms 内退出，正在强制终止..." -ForegroundColor Yellow
                $Process.Kill()
                $Process.WaitForExit(3000) | Out-Null
            }
        } catch {
        }
    }
}

function Stop-AppAndWaitExited {
    param(
        [string]$ProcessName,
        [int]$TimeoutMs = 2000
    )
    Stop-Process -Name $ProcessName -Force -ErrorAction SilentlyContinue
    $stopwatch = [System.Diagnostics.Stopwatch]::StartNew()
    while ($stopwatch.ElapsedMilliseconds -lt $TimeoutMs) {
        $remaining = @(Get-Process -Name $ProcessName -ErrorAction SilentlyContinue)
        if ($remaining.Count -eq 0) {
            return
        }
        Start-Sleep -Milliseconds 50
    }
}

# 1. Validate parameters
if ($Fps -le 0) {
    throw "参数错误：-Fps 必须大于 0（当前为 $Fps）。"
}
if ($Height -le 0) {
    throw "参数错误：-Height 必须大于 0（当前为 $Height）。"
}
if ($Duration -lt 0) {
    throw "参数错误：-Duration 不能为负数（当前为 $Duration）。"
}
if ($Countdown -lt 0) {
    throw "参数错误：-Countdown 不能为负数（当前为 $Countdown）。"
}
if ($Cq -lt 1 -or $Cq -gt 51) {
    throw "参数错误：-Cq 必须在 1 到 51 之间（当前为 $Cq）。"
}

# 2. Verify ffmpeg & ffprobe in PATH
$ffmpegCmd = Get-Command "ffmpeg" -ErrorAction SilentlyContinue
if ($null -eq $ffmpegCmd) {
    throw "未在 PATH 中找到 ffmpeg，请先安装并配置 FFmpeg。"
}
$ffprobeCmd = Get-Command "ffprobe" -ErrorAction SilentlyContinue

# Verify ddagrab filter is available
$filterList = & $ffmpegCmd.Source -hide_banner -filters 2>$null
if (-not ($filterList -match '\bddagrab\b')) {
    throw "当前 FFmpeg 不支持 ddagrab (DXGI Desktop Duplication) 滤镜。"
}

# 3. Detect primary monitor resolution (physical pixels, DPI-independent)
$displayMode = [FlowStageDemo.NativeMethods]::GetPrimaryDisplayMode()
$srcW = [int]$displayMode[0]
$srcH = [int]$displayMode[1]
$srcHz = [int]$displayMode[2]
if ($srcW -le 0 -or $srcH -le 0) {
    throw "无法检测主显示器分辨率。"
}

# Compute aspect-preserving even/16-aligned target dimensions
$targetH = [int]([Math]::Round($Height / 2.0) * 2)
if ($targetH -lt 2) { $targetH = 2 }
$rawTargetW = ($targetH * [double]$srcW) / [double]$srcH
$targetW = [int]([Math]::Round($rawTargetW / 2.0) * 2)
if ($targetW -lt 2) { $targetW = 2 }

# 4. Determine encoder (NVENC vs libx264 fallback)
$useNvenc = $false
$encoderDesc = ""
if ($UseCpuFallback) {
    $useNvenc = $false
    $encoderDesc = "libx264 (CPU 回退模式 -UseCpuFallback)"
} else {
    & $ffmpegCmd.Source -hide_banner -loglevel error -f lavfi -i "color=c=black:s=256x256:r=30:d=0.1" -c:v h264_nvenc -preset p1 -f null - 2>$null
    if ($LASTEXITCODE -eq 0) {
        $useNvenc = $true
        $encoderDesc = "h264_nvenc (NVENC 硬件编码)"
    } else {
        $useNvenc = $false
        $encoderDesc = "libx264 (NVENC 探测失败，自动回退 CPU)"
        Write-Host "[提示] h264_nvenc 探测失败，已自动回退到 libx264。" -ForegroundColor Yellow
    }
}

# 5. Resolve output path
if ([string]::IsNullOrWhiteSpace($OutputPath)) {
    $timestamp = Get-Date -Format "yyyyMMdd_HHmmss"
    $OutputPath = Join-Path $PSScriptRoot ("flowstage_demo_{0}_{1}p_{2}fps.mp4" -f $timestamp, $targetH, $Fps)
} else {
    if (-not [System.IO.Path]::IsPathRooted($OutputPath)) {
        $OutputPath = Join-Path (Get-Location).Path $OutputPath
    }
    $OutputPath = [System.IO.Path]::GetFullPath($OutputPath)
}

$outputDir = Split-Path -Path $OutputPath -Parent
if (-not (Test-Path -LiteralPath $outputDir)) {
    if (-not $DryRun) {
        New-Item -ItemType Directory -Path $outputDir -Force | Out-Null
    }
}

# 6. Build verified ffmpeg argument list
$filterComplex = "ddagrab=framerate=${Fps}:draw_mouse=1:dup_frames=1:output_fmt=bgra,hwdownload,format=bgra,scale=${targetW}:${targetH}:flags=bilinear"

$ffmpegArgs = New-Object System.Collections.Generic.List[string]
$ffmpegArgs.Add("-hide_banner")
$ffmpegArgs.Add("-loglevel")
$ffmpegArgs.Add("warning")
$ffmpegArgs.Add("-stats")
$ffmpegArgs.Add("-y")
$ffmpegArgs.Add("-filter_complex")
$ffmpegArgs.Add($filterComplex)

if ($useNvenc) {
    $ffmpegArgs.Add("-c:v")
    $ffmpegArgs.Add("h264_nvenc")
    $ffmpegArgs.Add("-preset")
    $ffmpegArgs.Add("p1")
    $ffmpegArgs.Add("-tune")
    $ffmpegArgs.Add("hq")
    $ffmpegArgs.Add("-rc")
    $ffmpegArgs.Add("vbr")
    $ffmpegArgs.Add("-cq")
    $ffmpegArgs.Add("$Cq")
    $ffmpegArgs.Add("-maxrate")
    $ffmpegArgs.Add("25M")
    $ffmpegArgs.Add("-bufsize")
    $ffmpegArgs.Add("50M")
} else {
    $ffmpegArgs.Add("-c:v")
    $ffmpegArgs.Add("libx264")
    $ffmpegArgs.Add("-preset")
    $ffmpegArgs.Add("ultrafast")
    $ffmpegArgs.Add("-crf")
    $ffmpegArgs.Add("20")
}

$ffmpegArgs.Add("-pix_fmt")
$ffmpegArgs.Add("yuv420p")
$ffmpegArgs.Add("-r")
$ffmpegArgs.Add("$Fps")
$ffmpegArgs.Add("-fps_mode")
$ffmpegArgs.Add("cfr")
$ffmpegArgs.Add("-movflags")
$ffmpegArgs.Add("+faststart")
$ffmpegArgs.Add($OutputPath)

$ffmpegArgArray = $ffmpegArgs.ToArray()
$ffmpegCmdLine = "ffmpeg " + (Format-CommandArgs -Arguments $ffmpegArgArray)

$managedPlugins = @(
    [PSCustomObject]@{
        Name                = "FlowStage"
        ProcessName         = "flowstage"
        ExePath             = (Join-Path $PSScriptRoot "flowstage\flowstage.exe")
        Enabled             = (-not $SkipFlowStage)
        SkipFlag            = "-SkipFlowStage"
        Exists              = $false
        WasRunning          = $false
        StartedAllowCapture = $false
    },
    [PSCustomObject]@{
        Name                = "WinFlow"
        ProcessName         = "winflow"
        ExePath             = (Join-Path $PSScriptRoot "winflow\winflow.exe")
        Enabled             = (-not $SkipWinFlow)
        SkipFlag            = "-SkipWinFlow"
        Exists              = $false
        WasRunning          = $false
        StartedAllowCapture = $false
    }
)
foreach ($plugin in $managedPlugins) {
    $plugin.Exists = Test-Path -LiteralPath $plugin.ExePath
}

Write-Host "============================================================" -ForegroundColor Cyan
Write-Host " FlowStage / WinFlow 高帧率录屏工具 (${targetH}p @ ${Fps}Hz)" -ForegroundColor Cyan
Write-Host "============================================================" -ForegroundColor Cyan
Write-Host "主显示器 : ${srcW}x${srcH} @ ${srcHz}Hz"
Write-Host "输出尺寸 : ${targetW}x${targetH} @ ${Fps} fps"
Write-Host "编码器   : $encoderDesc"
Write-Host "输出文件 : $OutputPath"
if ($Duration -gt 0) {
    Write-Host "录制时长 : ${Duration} 秒（自动停止）"
} else {
    Write-Host "停止方式 : 全局热键 Ctrl+Shift+F9 或控制台按 Q / Enter"
}
foreach ($plugin in $managedPlugins) {
    $label = "{0,-9}" -f $plugin.Name
    if (-not $plugin.Enabled) {
        if ($plugin.Exists) {
            Write-Host "${label}: 已跳过（已指定 $($plugin.SkipFlag)）" -ForegroundColor Yellow
        } else {
            Write-Host "${label}: 已跳过（已指定 $($plugin.SkipFlag)，且未检测到 $(Split-Path -Path $plugin.ExePath -Leaf)）" -ForegroundColor Yellow
        }
    } elseif ($plugin.Exists) {
        Write-Host "${label}: 已检测到 $($plugin.ExePath)"
    } else {
        Write-Host "${label}: 未检测到 $(Split-Path -Path $plugin.ExePath -Leaf)，将跳过管理" -ForegroundColor Yellow
    }
}

if ($DryRun) {
    Write-Host ""
    Write-Host "[DryRun] 验证通过，未启动实际录制。完整 FFmpeg 命令：" -ForegroundColor Green
    Write-Host $ffmpegCmdLine -ForegroundColor Gray
    exit 0
}

# 7. FlowStage / WinFlow --allow-capture lifecycle + recording
foreach ($plugin in $managedPlugins) {
    if ($plugin.Exists -and $plugin.Enabled) {
        $plugin.WasRunning = @(Get-Process -Name $plugin.ProcessName -ErrorAction SilentlyContinue).Count -gt 0
    }
}
$ffmpegProcess = $null

try {
    $anyStarted = $false
    foreach ($plugin in $managedPlugins) {
        if ($plugin.Exists -and $plugin.Enabled) {
            if ($plugin.WasRunning) {
                Write-Host "[$($plugin.Name)] 正在暂停当前运行的正常模式实例..." -ForegroundColor Yellow
                Stop-AppAndWaitExited -ProcessName $plugin.ProcessName -TimeoutMs 2000
            }
            Write-Host "[$($plugin.Name)] 正在以 --allow-capture 模式启动，确保界面动画与面板可被完整录制..." -ForegroundColor Cyan
            Start-Process -FilePath $plugin.ExePath -ArgumentList "--allow-capture" -WorkingDirectory (Split-Path -Path $plugin.ExePath -Parent) | Out-Null
            $plugin.StartedAllowCapture = $true
            $anyStarted = $true
        }
    }
    if ($anyStarted) {
        Start-Sleep -Milliseconds 750
    }

    if ($Countdown -gt 0) {
        Write-Host ""
        for ($i = $Countdown; $i -ge 1; $i--) {
            Write-Host "[准备] 录制将在 $i 秒后开始，请切换到要演示的窗口..." -ForegroundColor Yellow
            Start-Sleep -Seconds 1
        }
    }

    Write-Host ""
    if ($Duration -gt 0) {
        Write-Host "[录制中] 正在以 ${targetW}x${targetH} @ ${Fps}fps 录制（${Duration} 秒后自动停止，或提前按 Ctrl+Shift+F9 / Q 停止）..." -ForegroundColor Green
    } else {
        Write-Host "[录制中] 正在以 ${targetW}x${targetH} @ ${Fps}fps 录制。随时按 Ctrl+Shift+F9（任意窗口全局有效）或在本窗口按 Q / Enter 停止..." -ForegroundColor Green
    }

    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $ffmpegCmd.Source
    $psi.Arguments = Format-CommandArgs -Arguments $ffmpegArgArray
    $psi.UseShellExecute = $false
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $false
    $psi.RedirectStandardError = $false
    $psi.CreateNoWindow = $false

    $ffmpegProcess = New-Object System.Diagnostics.Process
    $ffmpegProcess.StartInfo = $psi
    [void]$ffmpegProcess.Start()

    $stopwatch = [System.Diagnostics.Stopwatch]::StartNew()
    $stopReason = ""

    while (-not $ffmpegProcess.HasExited) {
        if ($Duration -gt 0 -and $stopwatch.Elapsed.TotalSeconds -ge $Duration) {
            $stopReason = "已达到设定时长 ${Duration} 秒"
            break
        }

        if ([FlowStageDemo.NativeMethods]::IsStopHotkeyPressed()) {
            $stopReason = "检测到全局热键 Ctrl+Shift+F9"
            break
        }

        $consoleStop = $false
        try {
            while ([Console]::KeyAvailable) {
                $keyInfo = [Console]::ReadKey($true)
                if ($keyInfo.Key -eq [ConsoleKey]::Q -or $keyInfo.Key -eq [ConsoleKey]::Enter) {
                    $consoleStop = $true
                    $stopReason = "检测到控制台按键 $($keyInfo.Key)"
                    break
                }
            }
        } catch {
        }
        if ($consoleStop) {
            break
        }

        Start-Sleep -Milliseconds 60
    }

    if (-not $ffmpegProcess.HasExited) {
        Write-Host ""
        Write-Host "[停止] $stopReason，正在通知 ffmpeg 安全写入 MP4 文件尾 (+faststart)..." -ForegroundColor Cyan
        Stop-FfmpegProcess -Process $ffmpegProcess -WaitMs 10000
    } else {
        Write-Host ""
        Write-Host "[完成] ffmpeg 进程已退出（退出码：$($ffmpegProcess.ExitCode)）。" -ForegroundColor Cyan
    }

    # Print summary via ffprobe if file exists and is non-empty
    if (Test-Path -LiteralPath $OutputPath) {
        $fileInfo = Get-Item -LiteralPath $OutputPath
        if ($fileInfo.Length -gt 0) {
            $sizeMb = [Math]::Round($fileInfo.Length / 1MB, 2)
            Write-Host ""
            Write-Host "==================== 录制结果摘要 ====================" -ForegroundColor Green
            Write-Host "文件路径 : $($fileInfo.FullName)"
            Write-Host "文件大小 : $sizeMb MB"

            if ($null -ne $ffprobeCmd) {
                try {
                    $probeLines = & $ffprobeCmd.Source -v error -select_streams v:0 -show_entries "stream=width,height,avg_frame_rate,nb_frames,duration" -show_entries "format=duration" -of json $OutputPath 2>$null
                    $probeJson = ($probeLines -join "`n")
                    if ($LASTEXITCODE -eq 0 -and -not [string]::IsNullOrWhiteSpace($probeJson)) {
                        $probeData = $probeJson | ConvertFrom-Json
                        $stream = $null
                        if ($null -ne $probeData.PSObject.Properties['streams'] -and $probeData.streams.Count -gt 0) {
                            $stream = $probeData.streams[0]
                        }

                        if ($null -ne $stream) {
                            $actualRes = "$($stream.width)x$($stream.height)"
                            $avgFpsStr = "未知"
                            $avgRateProp = $stream.PSObject.Properties['avg_frame_rate']
                            if ($null -ne $avgRateProp -and -not [string]::IsNullOrWhiteSpace([string]$avgRateProp.Value) -and ([string]$avgRateProp.Value) -match '^(\d+)/(\d+)$') {
                                $num = [double]$Matches[1]
                                $den = [double]$Matches[2]
                                if ($den -gt 0) {
                                    $avgFpsStr = "{0:N2} fps" -f ($num / $den)
                                }
                            }
                            $nbFramesProp = $stream.PSObject.Properties['nb_frames']
                            $frameCount = if ($null -ne $nbFramesProp -and -not [string]::IsNullOrWhiteSpace([string]$nbFramesProp.Value)) { [string]$nbFramesProp.Value } else { "未知" }
                            $durSec = $null
                            $streamDurProp = $stream.PSObject.Properties['duration']
                            if ($null -ne $streamDurProp -and -not [string]::IsNullOrWhiteSpace([string]$streamDurProp.Value)) {
                                $durSec = [double]$streamDurProp.Value
                            } elseif ($null -ne $probeData.PSObject.Properties['format'] -and $null -ne $probeData.format.PSObject.Properties['duration'] -and -not [string]::IsNullOrWhiteSpace([string]$probeData.format.duration)) {
                                $durSec = [double]$probeData.format.duration
                            }
                            $durStr = if ($null -ne $durSec) { "{0:N2} 秒" -f $durSec } else { "未知" }

                            Write-Host "实际分辨率: $actualRes"
                            Write-Host "平均帧率 : $avgFpsStr"
                            Write-Host "总帧数   : $frameCount"
                            Write-Host "视频时长 : $durStr"
                        }
                    }
                } catch {
                    Write-Host "[提示] ffprobe 解析媒体信息失败：$($_.Exception.Message)" -ForegroundColor Yellow
                }
            }
            Write-Host "======================================================" -ForegroundColor Green
        } else {
            Write-Host "[警告] 输出文件大小为 0 字节：$OutputPath" -ForegroundColor Red
        }
    } else {
        Write-Host "[警告] 未找到输出文件：$OutputPath" -ForegroundColor Red
    }
}
finally {
    if ($null -ne $ffmpegProcess) {
        try {
            if (-not $ffmpegProcess.HasExited) {
                Stop-FfmpegProcess -Process $ffmpegProcess -WaitMs 5000
            }
        } catch {
        }
        try {
            $ffmpegProcess.Dispose()
        } catch {
        }
    }

    foreach ($plugin in $managedPlugins) {
        if ($plugin.StartedAllowCapture) {
            Write-Host "[$($plugin.Name)] 正在关闭 --allow-capture 实例..." -ForegroundColor Cyan
            Stop-AppAndWaitExited -ProcessName $plugin.ProcessName -TimeoutMs 2000

            if ($plugin.WasRunning) {
                Write-Host "[$($plugin.Name)] 正在恢复正常隐私保护模式..." -ForegroundColor Cyan
                Start-Process -FilePath $plugin.ExePath -WorkingDirectory (Split-Path -Path $plugin.ExePath -Parent) | Out-Null
            }
        }
    }
}
