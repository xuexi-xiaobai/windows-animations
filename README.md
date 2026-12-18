# Windows Animations (`winflow` + `flowstage`)

两个轻量级、零注入、纯 GPU 渲染的 Windows 11 桌面动画增强插件（Rust + DirectComposition + DXGI + HLSL）：

- **[winflow](./winflow)**：窗口最小化、还原与关闭过渡动画引擎（Genie / Spring 物理曲线），支持任务栏精准锚点对齐、异步显隐防闪光与计划任务提权自启。
- **[flowstage](./flowstage)**：macOS 风格 `Win+Tab`（Mission Control 堆叠/磁吸窗口概览）与 `Alt+Tab` 应用切换覆盖层，配备可分离高斯背景模糊、卡片圆角 SDF 与「A1 琥珀日落」毛玻璃 HUD。

## 环境要求

- Windows 11（支持 Direct3D 11 / DirectComposition / DXGI Desktop Duplication）
- 若需自行编译：Rust 工具链（`edition = "2021"`）

## 快速运行与构建

```powershell
# 构建 Release 版本
cd winflow
cargo build --release --locked

cd ..\flowstage
cargo build --release --locked
```

构建产物位于各自 `target\release\` 目录：
- `winflow.exe`（Release 清单默认请求管理员权限以兼容高完整性窗口动画）
- `flowstage.exe`

也可直接前往 [Releases](https://github.com/xuexi-xiaobai/windows-animations/releases) 下载预编译可执行文件。

## 测试与录屏

```powershell
# 单元测试
cd winflow ; cargo test --locked
cd ..\flowstage ; cargo test --bin flowstage --locked

# 演示录屏（需本机已安装支持 ddagrab 的 FFmpeg）
.\record_demo.ps1 -Duration 20
```
