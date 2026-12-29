# Agent Note: 桌面端改用内核级单实例窗口唤醒并补齐 Windows 开机自启

Status: implemented

## Problem

桌面端安装覆盖与启动体验存在两处结构缺陷：

1. [lib.rs](../../../desktop/src-tauri/src/lib.rs) 自研的 `instance.lock` 文件锁在检测到重复实例时直接 `std::process::exit(0)` 静默退出，既不会把托盘中的已有窗口拉到前台，又会在 NSIS 覆盖安装强杀旧进程后因锁残留/PID 回收竞态导致新安装版本首次拉起时静默退出（表现为用户看到“装完没弹出、双击打不开”）。
2. 设置页仅实现了应用启动后的 `auto_proxy`（[SettingsView.vue](../../../desktop/src/views/SettingsView.vue)），未注册 Windows 当前用户开机自启项，导致电脑重启后应用与代理均不会自动启动。

## Decision

1. **内核级单实例与已有窗口唤醒**：
   - 引入 `tauri-plugin-single-instance`（[Cargo.toml](../../../desktop/src-tauri/Cargo.toml)）并在 [lib.rs](../../../desktop/src-tauri/src/lib.rs) 首位注册，取代手写 `instance.lock` 文件锁；二次启动（含双击图标或安装完成拉起）时回调 `show_main_window` 将主窗口显示、取消最小化并聚焦。
   - [tauri.conf.json](../../../desktop/src-tauri/tauri.conf.json) 主窗口设置 `visible: false`，由 `setup()` 根据启动参数决定显隐：普通启动立即显示并聚焦主窗口，`--autostart` 开机自启保持静默驻留托盘零闪烁。
   - 启动时顺带删除历史遗留的 `instance.lock` 文件，兼容从旧版本平滑覆盖升级。
2. **Windows 当前用户开机自启**：
   - 新增 [autostart.rs](../../../desktop/src-tauri/src/proxy/autostart.rs)，基于 `winreg` 读写 `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\Pony Proxy`（无需管理员权限，匹配 `installMode: currentUser`），写入带双引号的 `"<exe>" --autostart`。
   - 偏好键 `app_config.auto_start` 缺省为 `true`（与 `auto_proxy` 对齐）；应用每次启动同步注册表路径，确保覆盖安装或目录变更后启动项持续有效；卸载时在 [installer-hooks.nsh](../../../desktop/src-tauri/windows/installer-hooks.nsh) 的 `NSIS_HOOK_PREUNINSTALL` 清理该注册表项。
   - 新增命令 `app_autostart_get` / `app_autostart_set`，设置页拆分为「开机自动启动应用」与「启动时自动开启代理」两项独立开关（默认均开启）。

## Alternatives considered

- **继续修补手写 `instance.lock`（增加轮询等待或 Win32 `FindWindowW`）**：文件锁在强杀场景仍存在 PID 复用和残留风险，且需要自行维护跨进程窗口消息通信，维护成本高于官方 `tauri-plugin-single-instance`。
- **引入 `tauri-plugin-autostart` 外部插件**：项目已依赖 `winreg` 且当前仅发布 Windows NSIS，直接封装不足百行的 `autostart.rs` 无额外前端/后端插件版本锁耦合，行为与卸载清理完全可控。
- **开机自启直接弹出主窗口**：登录桌面时强行弹窗打扰用户，改为 `--autostart` 静默进托盘并自动开启代理，需要查看时双击图标或点托盘即可唤醒。

## Consequences

- 覆盖安装后或软件在托盘运行时再次点击图标，主窗口可稳定弹出并聚焦，不再静默退出。
- Windows 登录后应用自动在托盘启动并接管代理；用户可在设置页分别开关「开机自动启动应用」和「启动时自动开启代理」，卸载时自动清理启动项。
