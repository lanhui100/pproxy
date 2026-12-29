//! Windows 当前用户开机自启管理（HKCU\...\Run，无需管理员权限）。
//!
//! 契约：
//! - 注册命令格式：`"C:\...\pony-desktop.exe" --autostart`；
//! - `--autostart` 启动时静默驻留托盘不弹出主窗口，避免开机弹窗打扰；
//! - 偏好键 `app_config.auto_start` 缺省为 `true`（与 `auto_proxy` 一致），
//!   每次应用启动按偏好同步注册表，确保覆盖安装或路径变化后启动项始终有效。

use std::path::Path;

/// 开机自启时附加的命令行参数，用于识别静默进托盘启动。
pub const AUTOSTART_ARG: &str = "--autostart";

#[cfg(windows)]
const RUN_REG_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const RUN_VALUE_NAME: &str = "Pony Proxy";

/// 判断启动参数列表是否包含开机静默自启标记。
pub fn is_autostart_args<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    args.into_iter().any(|a| a.as_ref() == AUTOSTART_ARG)
}

/// 当前进程是否由开机自启拉起。
pub fn is_autostart_launch() -> bool {
    is_autostart_args(std::env::args())
}

/// 构造写入 Windows `Run` 注册表的命令行（路径含空格时必须加双引号）。
#[cfg_attr(not(windows), allow(dead_code))]
pub fn format_run_command(exe_path: &Path) -> String {
    format!("\"{}\" {}", exe_path.display(), AUTOSTART_ARG)
}

/// 从 `app_config` JSON 解析 `auto_start` 偏好（未显式关闭时默认开启）。
pub fn resolve_auto_start_pref(cfg: &serde_json::Value) -> bool {
    cfg.get("auto_start")
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

/// 写入或删除当前用户的 Windows 开机自启注册表项。
#[cfg(windows)]
pub fn set_registered(enabled: bool) -> Result<(), String> {
    use winreg::enums::{HKEY_CURRENT_USER, KEY_WRITE};
    use winreg::RegKey;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (key, _) = hkcu
        .create_subkey_with_flags(RUN_REG_PATH, KEY_WRITE)
        .map_err(|e| format!("打开开机自启注册表失败: {e}"))?;

    if enabled {
        let exe = std::env::current_exe().map_err(|e| format!("获取当前程序路径失败: {e}"))?;
        let cmd = format_run_command(&exe);
        key.set_value(RUN_VALUE_NAME, &cmd)
            .map_err(|e| format!("写入开机自启项失败: {e}"))?;
    } else {
        match key.delete_value(RUN_VALUE_NAME) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("删除开机自启项失败: {e}")),
        }
    }
    Ok(())
}

/// 非 Windows 平台占位实现（桌面端当前仅发布 Windows NSIS 安装包）。
#[cfg(not(windows))]
pub fn set_registered(_enabled: bool) -> Result<(), String> {
    Ok(())
}

/// 按 `app_config` 偏好同步开机自启注册表；失败仅记录警告，不阻塞应用启动。
pub fn sync_from_config(cfg: &serde_json::Value) {
    let enabled = resolve_auto_start_pref(cfg);
    if let Err(e) = set_registered(enabled) {
        log::warn!("autostart sync (enabled={enabled}) failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn detects_autostart_arg() {
        assert!(is_autostart_args(["pony-desktop.exe", "--autostart"]));
        assert!(!is_autostart_args(["pony-desktop.exe"]));
        assert!(!is_autostart_args(["pony-desktop.exe", "--autostart=false"]));
    }

    #[test]
    fn formats_quoted_run_command_for_spaced_paths() {
        let p = PathBuf::from(r"C:\Users\Alice\AppData\Local\Pony Proxy\pony-desktop.exe");
        assert_eq!(
            format_run_command(&p),
            r#""C:\Users\Alice\AppData\Local\Pony Proxy\pony-desktop.exe" --autostart"#
        );
    }

    #[test]
    fn auto_start_pref_defaults_to_true() {
        assert!(resolve_auto_start_pref(&serde_json::json!({})));
        assert!(resolve_auto_start_pref(&serde_json::json!({ "auto_start": true })));
        assert!(!resolve_auto_start_pref(&serde_json::json!({ "auto_start": false })));
    }
}
