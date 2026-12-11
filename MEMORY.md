# Windows _animations — 项目记忆（跨会话整理）

> 范围：`D:\Win自带分类文件夹\桌面\Windows _animations`（含 `winflow` 与 `flowstage` 两个独立 Rust 插件，Windows 11 / `windows 0.58` / DirectComposition / DXGI / HLSL / 180Hz）。
> 已剔除过程性汇报、闲聊问答及被后期 Stage 取代的旧结论。

## [architecture] 双插件定位与模块边界
- `winflow`（主线，位于 `winflow\`）：负责窗口最小化、还原、关闭的过渡动画（genie/spring），带计划任务提权自启；核心模块 `window_tracker.rs`、`window_cloak.rs`、`taskbar.rs`、`tray.rs`、`animator.rs`、`render/overlay.rs`、`autostart.rs`。
- `flowstage`（独立二进制 crate，无 lib target）：负责 `Win+Tab` Mission Control 与 `Alt+Tab` 切换覆盖层（主题「A1 琥珀日落」）；核心模块 `layout.rs`、`animator.rs`、`window_enum.rs`、`capture/`、`render/`、`gpu_verify.rs`、`shaders/{blur_kawase,card_sdf,hud_glass}.hlsl`。
- 两者互不依赖、可同时运行，共同替代 Windhawk 的 `windows-animations` C++ 注入模组，共用 `record_demo.ps1` 录制；测试 `flowstage` 必须用 `cargo test --bin flowstage <filter>`（`--lib` 会报错）。

## [decision] 呈现管线：双 visual + Present(0) + 单次 DwmFlush（已取代旧单链 Present(1)+waitable）
- `DirectCompOverlay` 持有 `dcomp_root`、`hold_visual` 与 `anim_visual` 两条 visual 与两条交换链：`AddVisual(&hold_visual, BOOL(0), None)` 严格在下层，`AddVisual(&anim_visual, BOOL(1), Some(&hold_visual))` 在上层；交接时清空 `hold_visual`、写动画链，只调用一次 `dcomp_device.Commit()`。
- Stage 21 起**彻底删除** `IDXGISwapChain2`、`DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT`、`SetMaximumFrameLatency` 与 `Present(1)`（Stage 24 复审确认全仓不得残留）；所有呈现统一 `Present(0, DXGI_PRESENT(0))` + 单次 `DwmFlush()`（约 5.7ms/帧、175fps，换取 20/20 hold 帧稳定上屏）。
- 交换链参数：`DXGI_FORMAT_B8G8R8A8_UNORM`、`BufferCount: 2`、`DXGI_SCALING_STRETCH`、`DXGI_SWAP_EFFECT_FLIP_DISCARD`、`DXGI_ALPHA_MODE_PREMULTIPLIED`；混合状态 `SrcBlend = ONE`、`DestBlend = INV_SRC_ALPHA`，着色器输出预乘颜色。

## [gotcha] DwmFlush 返回与 FLIP_DISCARD 丢帧特性
- `DwmFlush` 只能证明提交，不能当作“已扫描出”屏障：180Hz 主机实测 `Present(0)+Commit+DwmFlush` 返回后，像素还要再过 **11.1–11.8ms** 才上屏（连续多次 `DwmFlush` 仍滞后 ~11.76ms）；`DCompositionWaitForCompositorClock` 也早 ~2ms 返回。真机验证上屏时序应使用 GDI 屏幕取样。
- `FLIP_DISCARD` 双缓冲下，未扫描出的缓冲在下一次 `Present` 时会被直接丢弃（0.16ms 内连发 `Present(1)` 会把刚提交的 hold 帧整帧吞掉）。
- PreHold 过期时间 `PRE_HOLD_TIMEOUT = 45ms`；动画进行中且 `exclude_from_capture_active` 为真时也允许插入 `active_holds`（`immediate: true` + `rendered_this_iter` 防重绘）。

## [gotcha] WM_DISPLAYCHANGE 重建 DirectComposition Target 顺序
- `CreateTargetForHwnd(hwnd, BOOL(1))` 在旧 `IDCompositionTarget` 未释放时会返回 `DCOMPOSITION_ERROR_WINDOW_ALREADY_COMPOSED`（且原逻辑吞掉了错误导致坐标停在旧分辨率）。
- 正确顺序：先把旧 overlay 置透明并 `*overlay = None` drop 旧 target，再重建 `GpuContext`、overlay 与 pipeline。

## [architecture] 动画层序两带与 burst_id 防反转（Stage 12 取代 Stage 9）
- `LayerSortKey` 最终顺序：`Restoring(u64)` 为 Band 0（先绘制、在下层）；`Receding(Reverse<u64>, Reverse<u32>, Reverse<u64>)`（`burst_id`、`z_rank`、`seq`）为 Band 1（后绘制、在上层）。
- Windows 点击后台/任务栏常先发 `FOREGROUND(B)` 再发 `MINIMIZESTART(A)` 翻转 `z_rank`；修复为在 WinEvent 入口最先采集 `event_time: Instant` 传给 `start_or_reverse_at`，仅当两次 `Minimize`/`Close` 在 `RECEDING_BURST_WINDOW = 25ms` 内且该 burst 在飞时复用 `burst_id`，否则新开 burst（`Restore` 恒为 0）。
- 按 `event_time` 分组（不与 `anim_start_now` 混用），避免处理延迟把隔几百毫秒的点击错并成同一 burst；`CancelHold` 须按 HWND 定向取消。

## [bugfix] 窗口隐藏（Cloak）、Reveal 异步化与 LoL/WeGame 边界
- `window_cloak.rs` 靠 `WS_EX_LAYERED` + `LWA_ALPHA = 0` 加 `WinFlowConcealed` / `WinFlowHadLayered` / `WinFlowRegionCleared` 属性标记隐藏窗口；`SavedRgn` 用 RAII + `ManuallyDrop` 管理 `HRGN`（`SetWindowRgn` 成功由内核接管不可再 `DeleteObject`，失败才自删）。
- **UIPI 权限边界**：`LeagueClientUx.exe`、`LeagueClient.exe`、`RiotClientServices.exe`、`wegame.exe` 等为 High 完整性（`0x3000`），Medium 权限的 `winflow` 写入 `WS_EX_LAYERED` 被拒后会跳过打开/恢复动画（关闭只需快照无需写目标窗口，故正常）；管理员权限运行即可恢复。
- **LoL 还原抹样式坑**：`LeagueClientUx.exe`（类 `RCLIENT`，样式 `0x14020000` 无 `WS_CAPTION`）在恢复后 9–26ms 内会自行去掉 `WS_EX_LAYERED` 导致闪现；需用 `SetWindowRgn(CreateRectRgn(0,0,0,0), FALSE)` 空区域双遮蔽兜底（可跨最小化/还原保持）。
- **WeGame 辅助窗**：类 `TWINCONTROL` 走 `UpdateLayeredWindow`/DComp 自绘（`GetLayeredWindowAttributes` 报 203），加 `WS_EX_LAYERED` 改 alpha 对其不成立。
- **异步 Reveal 与防闪光**：`RevealDoneGuard(Arc<AtomicBool>)` 在 `Drop` 中以 `Ordering::Release` 置位（覆盖正常与内联失败回退四条路径），动画末帧等待信号后才进入 Post-Restore Settle Hold；异步揭示交给 `winflow-reveal` 线程（`SWP_ASYNCWINDOWPOS`，无 `RDW_UPDATENOW`）。
- **其他边界**：先置 `was_minimized = true` 再判 `EVENT_OBJECT_HIDE`，防最小化被误当关闭；`restore.duration_ms` 超过 1800ms 会触发看门狗提前 reveal（现 350ms）；LoL 右下角 2px 尺寸漂移是 LoL/CEF 自身行为，与 `SetWindowRgn` 无关。

## [gotcha] Win11 任务栏 UIA 实测与精确匹配规则
- 实测 2560×1600 / DPI 192 下 `Shell_TrayWnd` 矩形 `(0,1536,2560,1600)`、高 64，后代 32 元素（25 Button，无 `ListItem`），按钮矩形无重叠且 `center_y = 1568` 正好等于槽位中心，直接以按钮几何中心作锚点即可消除漂移。
- `Name` 会追加 `已固定` / ` - 1 个运行窗口` 等后缀；`AutomationId` 普遍带 `Appid: ` 前缀，直接 `contains` 会让 `app.exe` / `Code.exe` 跨应用误配（如命中 `ZCode` / `T3 Code`）。
- `taskbar.rs` 规则：先剥离 `appid:` 前缀并按 `!` 截断入口点，再做精确/去扩展名/token 等值比较（对 `code` 强制整名相等），`contains_phrase` 按字节边界加 `chars()` 切片防截断中文；托盘/系统按钮单独过滤。

## [architecture] flowstage 布局、采集、模糊与着色器细节（含 Stage 40 最新口径）
- **坐标系与 DPI**：布局统一用 `monitor.work_rect`（本机 2560×1528），非 `rect`（2560×1600）；进程需声明 Per-Monitor DPI aware，窗口圆角依 `DWMWA_WINDOW_CORNER_PREFERENCE` 决定。
- **Mission Control 参数与 Z 锁**：已移除旧 `260` 弹簧刚度上限（`mc_stiff = 460.0`、`mc_damp = 40.0`）；入场期 `entry_z_locked = true`（前台 `desktop_z = 220`，其余 `100..=190`）；Frame 0 必须满足 `shadow_strength == 0.0`、`backdrop_alpha == 1.0 && blur_strength == 0.0` 防首帧爆闪与鬼影。
- **窗口激活**：已移除 `HWND_TOPMOST`/`HWND_NOTOPMOST` 写入，改为 `AllowSetForegroundWindow(ASFW_ANY)` + `SetForegroundWindow` + 零位移鼠标输入 + `VK 0xE8` 静默掩码键，非 topmost 仅用 `HWND_TOP`。
- **Alt+Tab 门控**：指针移动超 `4px` 才启用悬停高亮；每会话注入一次 `VK 0xE8`；点击图标直接跳转取消二次锁定。
- **背景模糊（已取代早期 4 趟 1/4 Dual-Kawase）**：`blur_kawase.hlsl` 采用 4 拍降采样 + 25 拍一维可分离高斯（`sigma = max(offset, 0.35)`）+ `sampleBicubicBSpline` 升采样（6 趟至 1/8 分辨率，1.80 倍 vibrancy）；`IDCompositionEffectGroup::SetOpacity` 在 `windows 0.58` 必须调用 `SetOpacity2(1.0)`。
- **防裁剪错乱与白边修复**：非完全在监视器内的窗口（`!is_fully_inside_monitor`）改走异步 `PrintWindow`；桌面背景复用拒绝超过 120ms 的 DXGI 超时旧帧；桌面裁剪前沿 `GW_HWNDPREV` 做遮挡校验；无边框 `WS_EX_LAYERED` 窗口（如微信）用全周长 `bleed_transparent_border_bgra` + 着色器 `sampleCardOpaqueSanitized` 消除 1–3px 暗边；`CardParams`/`QuadParams` 须与 HLSL 保持 64 字节 / 16 字节对齐。
- **四层空闲回收（idle 30s）**：缩交换链至 1×1、GPU `Trim()` + 工作集回收、清 DirectWrite/blur 纹理、释放 DXGI duplicator；冷唤醒用有界 GPU 等待 + `DwmFlush` 消 1 帧黑闪；`--allow-capture`（`exclude_from_capture = false`）需同步设置 `set_allow_dxgi_while_visible(false)` 防卡片套娃。
- **其他着色器/动画**：`1 - e^{-8t}cos(10t)` 需在 1.0 处加斜率连续软上限将过冲从 ~11% 压到 3–4%；`genie.hlsl` 无 Close 分支（Close 走 spring）；图标加载 4 级回退至 FNV-1a 确定性字母圆角图标。

## [decision] 构建、提权、自启与验收规范
- **Release 清单**：`winflow\build.rs` 仅在 `PROFILE == "release"` 时内嵌 `requireAdministrator` + `PerMonitorV2` 清单（debug/`cargo test` 保持 `asInvoker`，`RT_MANIFEST count=0`）；`flowstage` 通过 `rc.exe` 内嵌图标资源 `#1`。
- **自启与单实例**：`autostart.rs` 注册 `\WinFlow` 计划任务（UTF-16LE 带 BOM XML，`LogonType=InteractiveToken` + `RunLevel=HighestAvailable`，`ExecutionTimeLimit=PT0S`）；优雅退出信号 `Local\WinFlowShutdownEvent`，单实例互斥量 `Local\WinFlowSingleInstanceMutex`（重启前需轮询等旧进程退出）。
- **不可变基线**：`winflow\config.toml`（716 字节，SHA-256 `24E34C8862CA9088F83A2EE856F707AC0403885B44595263F87BD9455D03BFEE`）任何阶段不得改动；交付需过 `cargo check --all-targets`、`cargo test --locked`（零 warning）、`cargo build --release --locked` 并比对产物 SHA-256。
- **并行与沙箱限制**：隔离沙箱桌面（`exebox-...`）无法使用 `SendInput` 或 DXGI 抓真屏，真机压测须在交互桌面跑；诊断日志需 `--trace` 或 `WINFLOW_TRACE=1` 才生成；并行 Worker 严禁修改 `Cargo.toml`/`types.rs`/`config.rs`/`main.rs` 等契约文件，局部验证可在 `D:\Ethan_Cole\tmp\` 建临时 scratch crate。

## [gotcha] 演示录屏（ffmpeg + ddagrab）坑点
- Windows 上 ffmpeg 按键检测依赖控制台 `_kbhit()`，向重定向 stdin 写入 `q` 无法退出，强杀会导致 MP4 缺 `moov` 原子损坏；必须用 `-t <时长>` 或 `CloseMainWindow()` + `WaitForExit` 并持续消费 stderr；`record_demo.ps1` 需同时切换两插件 `--allow-capture`。
- `ddagrab` 平均帧率约 105fps 属桌面静止期 `dup_frames=1` 退化到 60fps 所致，动画爆发段实测 185–197fps；需要严格恒定帧率需加 `fps=180` 或 `-fps_mode cfr`。
