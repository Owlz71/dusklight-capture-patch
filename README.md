# Dusklight 截图与 30 秒录制回放补丁

一个为 Windows 版 **Dusklight**（《塞尔达传说：黄昏公主》PC 移植版）制作的纯原生轻量 DLL 代理补丁（`version.dll`），使用 **Nintendo Switch Pro 手柄**的截图键（Capture）复刻 Switch 原生体验：

- **短按截图键**（< 0.7 秒松开）：瞬间截取 **仅限 Dusklight 窗口客户区** 的 PNG 截图（不截标题栏与窗口外任何内容），响 1 声提示音。
- **长按截图键**（按住 ≥ 0.7 秒）：立刻将 **过去最多 30 秒** 的游戏画面与声音封装保存为 `.mp4` 回放视频，响 2 声提示音。保存后自动清空已保存缓存，若距离上次录制不足 30 秒则仅保存新增片段（与原版 Switch 行为一致，不重复录制）。

## 特性

- **随游戏自动启停**：通过 `version.dll` 代理注入，直接放到 Dusklight 根目录即可随 `dusklight.exe` 自动加载、随游戏退出自动卸载，平时零后台驻留；删掉 `version.dll` 即彻底还原。
- **纯原生零外部依赖**：基于 Rust + Windows 原生 API（Raw Input + Media Foundation + WASAPI），**无需安装 OBS 或 FFmpeg**，单文件即可运行。
- **硬件编码 + 内存环形缓冲**：优先调用系统硬件 H.264 编码器（如 Intel QSV / NVENC / AMF，失败自动回退系统软件编码），平时仅在内存中循环保留最近 30 秒压缩流（不写硬盘、不伤 SSD），触发时直接 H.264 直通封装（Pass-through）秒存 MP4。
- **只录游戏本身**：画面严格限定在 Dusklight 窗口客户区；音频采用 Windows 11 原生进程级音频环回（WASAPI Process Loopback），**只录 Dusklight 进程声音**，不录系统其他软件声音。
- **不干扰原生手柄**：通过非独占 Raw Input 监听 Switch Pro 手柄（`VID 0x057E / PID 0x2009`），完全不影响游戏内的按键映射与陀螺仪体感。

## 安装与使用

1. 前往 [Releases](../../releases) 下载最新的 `Dusklight-Capture-Patch-v0.2.1-win64.zip`。
2. 解压后，将 `version.dll` 和 `dusklight_screenshot.ini` 放入 `dusklight.exe` 所在目录（例如 `E:\NS\Dusklight\`）。
3. （可选）用记事本打开 `dusklight_screenshot.ini` 修改截图/回放的保存目录或录制参数。
4. 正常启动 `dusklight.exe` 即可：
   - **短按** Switch Pro 手柄截图键 → 保存 `Dusklight_YYYYMMDD_HHMMSS_mmm.png`
   - **长按 0.7 秒** Switch Pro 手柄截图键 → 保存 `Dusklight_Replay_YYYYMMDD_HHMMSS.mp4`

> 提示：运行日志会自动写入同目录的 `dusklight_screenshot.log`，可用于确认插件加载状态与硬件编码器信息。

## 配置说明（`dusklight_screenshot.ini`）

```ini
# 截图与回放视频保存目录（不存在会自动创建）
output_dir=E:\NS\Dusklight\screenshots

# 是否启用提示音（短按 1 声，长按保存回放 2 声）
sound=true

# 是否开启 30 秒内存环形录制回放
replay_enabled=true

# 回放缓存时长（秒）
replay_seconds=30

# 回放录制帧率（推荐 30，可按需调整）
replay_fps=30

# 视频码率（kbps）
replay_bitrate_kbps=8000

# 是否录制 Dusklight 进程音频（需 Windows 11 / Win10 2004+）
replay_audio=true

# 判定为长按保存回放的按住时长（毫秒，接近原版 Switch 的 0.7 秒手感）
hold_ms=700
```

## 卸载方法

关闭 Dusklight 后，直接删除游戏目录下的 `version.dll`（以及可选的 `dusklight_screenshot.ini`、`dusklight_screenshot.log`）即可，对游戏本体与系统文件零修改。

## 从源码构建

需要 Rust 工具链（`x86_64-pc-windows-gnu` 或 `x86_64-pc-windows-msvc`）：

```powershell
# 使用 GNU 工具链编译 64 位 release 版 version.dll
cargo +stable-x86_64-pc-windows-gnu build --release

# 产物位于：
# target\release\version.dll
```

## 免责声明

本项目仅用于单机/本地运行环境下的游戏截图与回放辅助，**请勿将其用于任何包含反作弊系统的联机游戏**。

## License

[MIT](LICENSE)
