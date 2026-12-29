mod proxy;

use std::sync::atomic::{AtomicBool, Ordering as AOrd};
use std::sync::OnceLock;
use tokio::sync::watch;

static TRAY_TOGGLE_ITEM: OnceLock<tauri::menu::CheckMenuItem<tauri::Wry>> = OnceLock::new();
static TRAY_MODE_WL_ITEM: OnceLock<tauri::menu::CheckMenuItem<tauri::Wry>> = OnceLock::new();
static TRAY_MODE_GB_ITEM: OnceLock<tauri::menu::CheckMenuItem<tauri::Wry>> = OnceLock::new();

#[tauri::command]
fn proxy_prepare_update_exit(app: tauri::AppHandle) -> Result<(), String> {
  log::info!("proxy_prepare_update_exit: 准备更新退出，复原系统代理并停止局域网监听");
  // 0. 停掉 LAN CONNECT 监听（C4），避免更新过渡期残留监听任务
  abort_lan_listener_now();
  // 1. 复原系统代理，防止安装过渡期系统断网
  if let Err(e) = proxy_disable_inner(app) {
    log::warn!("proxy_prepare_update_exit: proxy_disable failed: {e}");
  }
  // 2. 清理历史旧版遗留的锁文件（新版已切至内核级单实例插件）
  let _ = std::fs::remove_file(data_dir().join("instance.lock"));
  Ok(())
}

#[tauri::command]
fn app_autostart_get() -> Result<bool, String> {
  Ok(proxy::autostart::resolve_auto_start_pref(&app_config_get()))
}

#[tauri::command]
fn app_autostart_set(enabled: bool) -> Result<bool, String> {
  proxy::autostart::set_registered(enabled)?;
  app_config_set(serde_json::json!({ "auto_start": enabled }))?;
  Ok(enabled)
}

/// 按当前系统托盘 DPI（Windows SM_CXSMICON）选取像素级匹配的 RGBA 图标，
/// 避免直接把 512x512 窗口主图标交给 Windows GDI 缩放导致托盘模糊。
fn load_tray_icon() -> tauri::image::Image<'static> {
  #[cfg(windows)]
  let target_px: i32 = unsafe {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSMICON};
    GetSystemMetrics(SM_CXSMICON)
  };
  #[cfg(not(windows))]
  let target_px: i32 = 32;

  match target_px {
    1..=16 => tauri::image::Image::new(include_bytes!("../icons/tray-16.rgba"), 16, 16),
    17..=20 => tauri::image::Image::new(include_bytes!("../icons/tray-20.rgba"), 20, 20),
    21..=24 => tauri::image::Image::new(include_bytes!("../icons/tray-24.rgba"), 24, 24),
    _ => tauri::image::Image::new(include_bytes!("../icons/tray-32.rgba"), 32, 32),
  }
}

/// 唤起并聚焦主窗口（用于正常启动与单实例二次点击唤醒）。
fn show_main_window(app: &tauri::AppHandle) {
  use tauri::Manager;
  if let Some(w) = app.get_webview_window("main") {
    let _ = w.show();
    let _ = w.unminimize();
    let _ = w.set_focus();
  }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
  // 清理历史旧版遗留的 instance.lock 文件（避免旧版与新版过渡期残留）
  let _ = std::fs::remove_file(data_dir().join("instance.lock"));

  let ctx = tauri::generate_context!();
  let app = tauri::Builder::default()
    // 内核级单实例保护（须置首位）：已有实例在后台/托盘运行时，再次双击或安装拉起直接唤醒主窗口到前台；
    // 覆盖安装强杀进程后内核自动释放互斥量，不再出现旧锁残留导致新进程静默退出。
    .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
      show_main_window(app);
    }))
    .plugin(tauri_plugin_notification::init())
    .plugin(tauri_plugin_http::init())
    .plugin(tauri_plugin_process::init())
    .plugin(tauri_plugin_updater::Builder::new().build())
    .setup(|app| {
      use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
      use tauri::tray::TrayIconBuilder;
      use tauri::Emitter;
      // 窗口默认 visible=false：开机 --autostart 静默驻留托盘零闪烁；其余正常启动立刻显示并聚焦主窗口
      if !proxy::autostart::is_autostart_launch() {
        show_main_window(app.handle());
      }
      // 同步开机自启注册表（默认开启，覆盖安装后同步最新 exe 路径）
      proxy::autostart::sync_from_config(&app_config_get());
      // T3 重排：cleanup_stale(持久化还原) → init_watch_from_file → (engine.bind 成功后才 sysproxy::enable 在 proxy_enable 内) → broadcast → emit proxy-ready
      proxy::sysproxy::cleanup_stale();
      init_watch_from_file();
      let current_mode = load_proxy_mode_from_file();
      let on = ENGINE_ON.load(AOrd::SeqCst);
      let show = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
      let toggle = CheckMenuItem::with_id(app, "proxy_toggle", if on { "系统代理: 已启用" } else { "系统代理: 已停用" }, true, on, None::<&str>)?;
      let mode_wl = CheckMenuItem::with_id(app, "mode_whitelist", "  白名单模式 (智能分流)", true, current_mode == proxy::pac::ProxyMode::Whitelist, None::<&str>)?;
      let mode_gb = CheckMenuItem::with_id(app, "mode_global", "  全局模式 (全部流量)", true, current_mode == proxy::pac::ProxyMode::Global, None::<&str>)?;
      let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
      let sep1 = PredefinedMenuItem::separator(app)?;
      let sep2 = PredefinedMenuItem::separator(app)?;
      let menu = Menu::with_items(app, &[&show, &sep1, &toggle, &mode_wl, &mode_gb, &sep2, &quit])?;
      let _ = TRAY_TOGGLE_ITEM.set(toggle.clone());
      let _ = TRAY_MODE_WL_ITEM.set(mode_wl.clone());
      let _ = TRAY_MODE_GB_ITEM.set(mode_gb.clone());

      let icon = load_tray_icon();
      TrayIconBuilder::with_id("main")
        .icon(icon)
        .tooltip("Pony Proxy")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, ev| match ev.id.as_ref() {
          "show" => {
            show_main_window(app);
          }
          "proxy_toggle" => {
            let on = ENGINE_ON.load(AOrd::SeqCst);
            let res = if on { proxy_disable_inner(app.clone()) } else { proxy_enable_inner(app.clone()) };
            if let Err(e) = res { log::warn!("proxy_toggle failed: {e}"); }
          }
          "mode_whitelist" => {
            let _ = proxy_mode_set(app.clone(), "whitelist".into());
          }
          "mode_global" => {
            let _ = proxy_mode_set(app.clone(), "global".into());
          }
          "quit" => {
            if let Err(e) = proxy_disable_inner(app.clone()) { log::warn!("proxy_disable on quit failed: {e}"); }
            app.exit(0);
          }
          _ => {}
        })
        .on_tray_icon_event(|tray, ev| {
          use tauri::tray::TrayIconEvent;
          let is_click = matches!(ev, TrayIconEvent::Click { button: tauri::tray::MouseButton::Left, .. } | TrayIconEvent::DoubleClick { button: tauri::tray::MouseButton::Left, .. });
          if is_click {
            show_main_window(tray.app_handle());
          }
        })
        .build(app)?;
      if cfg!(debug_assertions) {
        app.handle().plugin(tauri_plugin_log::Builder::default().level(log::LevelFilter::Info).build())?;
      }
      let handle = app.handle().clone();
      let _ = handle.emit("proxy-ready", serde_json::json!({"ready": true, "mode": match current_mode { proxy::pac::ProxyMode::Whitelist => "whitelist", proxy::pac::ProxyMode::Global => "global" }}));
      // 启动自启：默认开启智能模式代理 (auto_proxy 缺省为 true)
      let auto_handle = app.handle().clone();
      tauri::async_runtime::spawn(async move {
        let cfg = app_config_get();
        let auto_proxy = cfg.get("auto_proxy").and_then(|v| v.as_bool()).unwrap_or(true);
        if auto_proxy {
          let res = tauri::async_runtime::spawn_blocking({
            let app = auto_handle.clone();
            move || proxy_enable_inner(app)
          }).await;
          match res {
            Ok(Ok(())) => log::info!("Auto-enabled proxy on startup in smart mode"),
            Ok(Err(e)) => log::info!("Auto-enable proxy skipped or pending config: {e}"),
            Err(e) => log::warn!("Auto-enable task join error: {e}"),
          }
        }
      });
      // LAN 接入开关持久化还原（C4）：配置为真则恢复 0.0.0.0:<PPROXY_LAN_PORT> 监听
      tauri::async_runtime::spawn(async move {
        if lan_enabled_from_config() {
          match start_lan_listener().await {
            Ok(info) => log::info!("LAN listener restored: {info}"),
            Err(e) => log::warn!("LAN listener restore failed: {e}"),
          }
        }
      });
      // 流量统计周期落盘（60s）：进程崩溃最多损失一个周期的计数
      tauri::async_runtime::spawn(async move {
        loop {
          tokio::time::sleep(std::time::Duration::from_secs(60)).await;
          traffic_flush();
        }
      });
      Ok(())
    })
    .on_window_event(|window, event| {
      if let tauri::WindowEvent::CloseRequested { api, .. } = event {
        api.prevent_close();
        let _ = window.hide();
        use tauri::Manager;
        let app_handle = window.app_handle().clone();
        tauri::async_runtime::spawn(async move {
          let cfg = app_config_get();
          let shown = cfg.get("balloon_shown").and_then(|v| v.as_bool()).unwrap_or(false);
          if !shown {
            use tauri_plugin_notification::NotificationExt;
            let _ = app_handle.notification().builder().title("Pony Proxy").body("已最小化到托盘，代理仍在运行。右键托盘可退出").show();
            let _ = app_config_set(serde_json::json!({"balloon_shown": true}));
          }
        });
      }
    })
    .invoke_handler(tauri::generate_handler![
      proxy_whitelist_get, proxy_whitelist_set, proxy_mode_get, proxy_mode_set,
      proxy_enable, proxy_disable, proxy_pac, proxy_status, proxy_test_sites,
      proxy_tunnel_get, proxy_tunnel_set_url, tunnel_token_save, tunnel_token_clear,
      tunnel_connect_code_import, tunnel_self_check, tunnel_config_set,
      proxy_auto_config_get, proxy_auto_config_set, app_config_get, app_config_set,
      app_autostart_get, app_autostart_set,
      proxy_bypass_hosts,
      proxy_rescue, proxy_import_sync, proxy_mode_switch, proxy_get_current_config,
      proxy_traffic_stats, proxy_test_egress, proxy_test_site_via, proxy_test_site_local,
      proxy_clash_config_get, proxy_clash_export,
      proxy_lan_toggle,
      proxy_cluster_nodes_get, proxy_user_profile,
      open_external_url, proxy_prepare_update_exit, proxy_open_log_dir,
    ])
    .build(ctx)
    .expect("error while building tauri application");
  app.run(|app_handle, event| {
    match event {
      tauri::RunEvent::ExitRequested { .. } => { abort_lan_listener_now(); if let Err(e)=proxy_disable_inner(app_handle.clone()){log::warn!("ExitRequested disable failed: {e}");} }
      tauri::RunEvent::Exit => { abort_lan_listener_now(); let _ = proxy_disable_inner(app_handle.clone()); }
      _ => {}
    }
  });
}

const CREDENTIAL_SERVICE: &str = "pony-desktop";
const CREDENTIAL_USER_TUNNEL: &str = "tunnel_token";
/// 方案 B（chained）远端代理密码的独立凭据槽；凭据按用途分槽，严禁混用。
const CREDENTIAL_USER_PROXY: &str = "proxy_password";

fn cred_entry(user: &str) -> Result<keyring::Entry, String> {
  keyring::Entry::new(CREDENTIAL_SERVICE, user).map_err(|e| format!("keyring entry error: {e}"))
}
#[cfg(debug_assertions)]
fn cred_dev_file(user: &str) -> Option<std::path::PathBuf> {
  std::env::var("PONY_DESKTOP_DEV_FILE_KEYRING").ok().map(|_| std::env::temp_dir().join("pony-desktop-dev-keyring").join(user))
}
fn cred_fallback_file(user: &str) -> std::path::PathBuf {
  data_dir().join(format!(".{user}.dat"))
}

/// 凭据写入审计（P0/E7：本地写入时间线——无它 H1/H2 永远扯皮）。
/// 只记时间戳/来源/指纹，永不记明文。
#[derive(Clone, serde::Serialize, serde::Deserialize, Default)]
#[serde(default)]
struct CredMeta {
  last_write_ts: u64,
  source: String,
  fp8: String,
}
fn cred_meta_path(user: &str) -> std::path::PathBuf {
  data_dir().join(format!(".{user}.meta.json"))
}
fn cred_meta_load(user: &str) -> CredMeta {
  std::fs::read_to_string(cred_meta_path(user))
    .ok()
    .and_then(|s| serde_json::from_str::<CredMeta>(&s).ok())
    .unwrap_or_default()
}
fn cred_meta_record(user: &str, source: &str, secret: &str) {
  use sha2::{Digest, Sha256};
  let fp8 = hex::encode(&Sha256::digest(secret.as_bytes())[..4]);
  let meta = CredMeta {
    last_write_ts: std::time::SystemTime::now()
      .duration_since(std::time::UNIX_EPOCH)
      .map(|d| d.as_secs())
      .unwrap_or(0),
    source: source.to_string(),
    fp8,
  };
  let dir = data_dir();
  let _ = std::fs::create_dir_all(&dir);
  let tmp = dir.join(format!(".{user}.meta.json.tmp"));
  if std::fs::write(&tmp, serde_json::to_string(&meta).unwrap_or_default()).is_ok() {
    let _ = std::fs::rename(&tmp, cred_meta_path(user));
  }
}

/// 分源指纹（P0/E4：H2 实锤的前提——fallback 与 keyring 任一分叉即本地坏）。
/// 现只返回赢家时 keyring 污染在 fallback 存在下永久隐身，故三分全暴露。
#[derive(Clone, serde::Serialize, Default)]
struct CredDetail {
  /// 有效值（keyring 优先，见 cred_get_impl）
  value: Option<String>,
  fp_fallback: Option<String>,
  fp_keyring: Option<String>,
  keyring_error: Option<String>,
  winner: &'static str,
}
fn cred_fingerprint_of(s: &str) -> String {
  use sha2::{Digest, Sha256};
  hex::encode(&Sha256::digest(s.as_bytes())[..4])
}
/// 时间戳备份裁剪：只保留最近 5 个 `.dat.bak.<millis>_<pid>`（按文件名排序删旧；最新 `.bak` 不在此列）。
fn cred_prune_timestamped_backups(fb_path: &std::path::Path) {
  let prefix = format!("{}.bak.", fb_path.display());
  let dir = match fb_path.parent() {
    Some(d) => d,
    None => return,
  };
  let mut olds: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
    .ok()
    .map(|rd| rd.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.display().to_string().starts_with(&prefix)).collect())
    .unwrap_or_default();
  olds.sort();
  while olds.len() > 5 {
    let victim = olds.remove(0);
    let _ = std::fs::remove_file(victim);
  }
}

/// 时间戳备份全删（显式清除路径：.dat.bak + 全部时间戳副本，不留活密钥）。
fn cred_remove_timestamped_backups(fb_path: &std::path::Path) {
  let prefix = format!("{}.bak.", fb_path.display());
  let dir = match fb_path.parent() {
    Some(d) => d,
    None => return,
  };
  if let Ok(rd) = std::fs::read_dir(dir) {
    for e in rd.filter_map(|e| e.ok()) {
      let p = e.path();
      if p.display().to_string().starts_with(&prefix) {
        let _ = std::fs::remove_file(p);
      }
    }
  }
}

/// 新时间戳备份名（毫秒 + pid：秒级同名在高频分叉下会覆盖丢代）。
fn cred_timestamped_bak_path(fb_path: &std::path::Path) -> std::path::PathBuf {
  let ms = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map(|d| d.as_millis())
    .unwrap_or(0);
  std::path::PathBuf::from(format!("{}.bak.{ms}_{}", fb_path.display(), std::process::id()))
}

/// Unix 显式 0600（fallback 存明文密钥；Windows 走 ACL，不动）。
#[cfg(unix)]
fn cred_restrict_permissions(p: &std::path::Path) {
  use std::os::unix::fs::PermissionsExt;
  let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600));
}

/// 分叉自修复写段（锁内串行）：重读 fallback，仍分叉才备份 + tmp/rename 覆盖 + 审计。
/// 调用方 `cred_detail_impl` 不持锁（keyring IPC 已在锁外完成），此处只锁文件读改写，
/// 与 `cred_set` / `cred_delete` 互斥，并发“读-改-写自愈 × 写”不撕裂。
/// 返回 winner；重读已一致（并发 set 抢先）则无需覆盖，返回 `"keyring"`。
fn cred_self_heal_locked(user: &str, keyring_val: &str) -> &'static str {
  let _guard = CRED_LOCK.lock().unwrap_or_else(|p| p.into_inner());
  let fb_path = cred_fallback_file(user);
  let cur_fb = std::fs::read_to_string(&fb_path)
    .ok()
    .as_deref()
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .map(|s| s.to_string());
  match cur_fb {
    Some(f) if f != keyring_val => {
      let bak_path = fb_path.with_extension("dat.bak");
      let _ = std::fs::copy(&fb_path, &bak_path);
      let ts_bak = cred_timestamped_bak_path(&fb_path);
      let _ = std::fs::copy(&fb_path, &ts_bak);
      cred_prune_timestamped_backups(&fb_path);
      let tmp = fb_path.with_extension("dat.tmp");
      if std::fs::write(&tmp, keyring_val.as_bytes()).is_ok()
        && std::fs::rename(&tmp, &fb_path).is_ok()
      {
        #[cfg(unix)]
        cred_restrict_permissions(&fb_path);
        cred_meta_record(user, "self_heal_diverged", keyring_val);
        log::warn!("credential divergence for {user}: keyring wins, fallback self-healed (old kept at .bak)");
      } else {
        log::warn!("credential divergence for {user}: keyring wins in memory, fallback heal failed");
      }
      "keyring(diverged)"
    }
    _ => "keyring",
  }
}
fn cred_detail_impl(user: &str) -> Result<CredDetail, String> {
  #[cfg(debug_assertions)]
  if let Some(p) = cred_dev_file(user) {
    let v = std::fs::read_to_string(p).ok().filter(|s| !s.trim().is_empty()).map(|s| s.trim().to_string());
    let fp = v.as_deref().map(cred_fingerprint_of);
    return Ok(CredDetail { value: v, fp_fallback: fp.clone(), fp_keyring: fp, keyring_error: None, winner: "dev_file" });
  }
  let fallback_raw = std::fs::read_to_string(cred_fallback_file(user)).ok();
  let fallback_val = fallback_raw.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(|s| s.to_string());
  let fp_fallback = fallback_val.as_deref().map(cred_fingerprint_of);
  let (keyring_val, keyring_error) = match cred_entry(user) {
    Err(e) => (None, Some(e)),
    Ok(ent) => match ent.get_password() {
      Ok(v) => {
        let t = v.trim().to_string();
        if t.is_empty() { (None, None) } else { (Some(t), None) }
      }
      Err(keyring::Error::NoEntry) => (None, None),
      Err(e) => (None, Some(format!("credential get failed: {e}"))),
    },
  };
  let fp_keyring = keyring_val.as_deref().map(cred_fingerprint_of);
  // P0-3 降级方向：keyring（系统凭据库）> fallback（本地备份）。
  // 旧 fallback 残留曾永久屏蔽 keyring 新值；现分叉时以 keyring 为准并自修复 fallback，同时上报。
  // Must-fix D：自修复前先备份旧 fallback（.bak），成功后补审计——keyring 被污染时不销毁唯一正确副本。
  // 新鲜度仲裁：meta 证明 fallback 是人工写入来源的最新值（meta.fp8 == fallback 且 != keyring）
  // → 疑似 keyring 被外部污染，不覆盖 fallback，只反向告警，等人工裁决。
  let meta = cred_meta_load(user);
  // 权威 store 决策（产品裁决：分叉永不静默覆盖，以“最后一次人工写入”为准）：
  // - meta.fp8 == fallback 且 != keyring → keyring 疑似被外部污染，有效值取 fallback，
  //   winner=`fallback(diverged-unhealed)`，只告警，等用户显式重贴统一（不自动覆盖）。
  // - 其余分叉 → keyring 为准并自修复 fallback（旧副本留 .bak + 时间戳多代），winner=`keyring(diverged)`。
  // meta 仅为 advisory（本地可写文件，不做信任假设；缺失/损坏即回退 keyring-wins）。
  let (value, winner) = match (&keyring_val, &fallback_val) {
    (Some(k), Some(f)) if k != f => {
      let fp_f = fp_fallback.as_deref().unwrap_or("");
      let fp_k = fp_keyring.as_deref().unwrap_or("");
      let manual = matches!(meta.source.as_str(), "tunnel_token_save" | "connect_code_import" | "configure_direct_tunnel" | "tunnel_config_set");
      if manual && !meta.fp8.is_empty() && meta.fp8 == fp_f && meta.fp8 != fp_k {
        log::warn!("credential divergence for {user}: fallback matches last manual write fp8={fp_f} (source={}), keyring fp8={fp_k} suspect — effective value is fallback, awaiting explicit re-paste", meta.source);
        (Some(f.clone()), "fallback(diverged-unhealed)")
      } else {
        // 锁内串行读改写（与 cred_set / cred_delete 互斥），重读仍分叉才覆盖
        let winner = cred_self_heal_locked(user, k);
        (Some(k.clone()), winner)
      }
    }
    (Some(k), _) => (Some(k.clone()), "keyring"),
    (None, Some(f)) => (Some(f.clone()), "fallback"),
    (None, None) => (None, "none"),
  };
  Ok(CredDetail { value, fp_fallback, fp_keyring, keyring_error, winner })
}

#[allow(dead_code)]
fn cred_set_impl(user: &str, secret: String) -> Result<(), String> {
  cred_set_impl_with_source(user, secret, "unknown")
}

/// 凭据文件互斥：所有触碰 fallback/.bak/meta 的读改写必须经此锁串行
///（`cred_set` 全段、`cred_self_heal_locked` 写段、`cred_delete` 全段；
/// `cred_detail_impl` 的 keyring IPC 在锁外，重读-覆盖收敛到 `cred_self_heal_locked` 内）。
/// meta 写只发生在上述三处锁内，不存在独立调用方。禁止在 async 上下文持锁（均为同步命令路径）。
static CRED_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 带来源审计的凭据写入（P0）：双写任一失败即 Err（禁止“内存先行、磁盘静默失败”导致的内存-磁盘分裂）。
fn cred_set_impl_with_source(user: &str, secret: String, source: &str) -> Result<(), String> {
  let _guard = CRED_LOCK.lock().unwrap_or_else(|p| p.into_inner());
  #[cfg(debug_assertions)]
  if let Some(p) = cred_dev_file(user) {
    std::fs::create_dir_all(p.parent().unwrap()).map_err(|e| e.to_string())?;
    std::fs::write(p, &secret).map_err(|e| e.to_string())?;
    cred_meta_record(user, source, &secret);
    return Ok(());
  }

  // 1. 先写系统凭据库（主）。失败即整体失败——禁止 fallback 先行造成“备份新、主旧”分叉。
  let ent = cred_entry(user)?;
  ent.set_password(&secret).map_err(|e| format!("credential set failed: {e}"))?;

  // 2. 再写本地私有目录备份（与 meta 同目录顺序写：先 fallback tmp+rename，再审计）。
  // 失败同样整体失败，但 keyring 已成功 → 返回半写分类错误，调用方必须向用户报错重贴。
  let dir = data_dir();
  let fallback = dir.join(format!(".{user}.dat"));
  std::fs::create_dir_all(&dir).map_err(|e| format!("half-written:keyring-ok,fallback-dir-{e}"))?;
  let tmp = dir.join(format!(".{user}.dat.tmp"));
  std::fs::write(&tmp, secret.as_bytes()).map_err(|e| format!("half-written:keyring-ok,fallback-{e}"))?;
  std::fs::rename(&tmp, &fallback).map_err(|e| format!("half-written:keyring-ok,fallback-{e}"))?;

  cred_meta_record(user, source, &secret);
  Ok(())
}

/// Must-fix E 口径（value-first + 显式告警）：
/// keyring 报错但 fallback 有有效值时，返回 fallback 值并附带 keyring 告警（两接口一致），
/// 禁止“同一时刻 proxy_tunnel_get 说有、self_check 说无”的矛盾。
/// 无 keyring 环境声明：本应用要求系统凭据库可用；keyring 持续报错时 UI 会显式告警，
/// 用户应检查凭据库权限/服务（如 Linux secret-service），而非静默降级。
fn cred_get_with_warning(user: &str) -> (Result<Option<String>, String>, Option<String>) {
  #[cfg(debug_assertions)]
  if let Some(p) = cred_dev_file(user) {
    return (Ok(std::fs::read_to_string(p).ok()), None);
  }
  match cred_detail_impl(user) {
    Err(e) => (Err(e), None),
    Ok(d) => {
      let warn = d.keyring_error.clone().map(|e| format!("系统凭据库告警（已用本地备份继续，请检查凭据库权限/服务）：{e}"));
      match (d.value, d.keyring_error) {
        (v, Some(_)) if v.is_some() => (Ok(v), warn),
        (_v, Some(e)) => (Err(e), None),
        (v, None) => (Ok(v), None),
      }
    }
  }
}

fn cred_get_impl(user: &str) -> Result<Option<String>, String> {
  #[cfg(debug_assertions)]
  if let Some(p) = cred_dev_file(user) { return Ok(std::fs::read_to_string(p).ok()); }

  let d = cred_detail_impl(user)?;
  // value-first：fallback 有有效值即返回（附带告警由调用方透出），无值才 Err
  if d.value.is_some() {
    return Ok(d.value);
  }
  if let Some(e) = d.keyring_error {
    return Err(e);
  }
  Ok(None)
}

#[allow(dead_code)]
fn cred_delete_impl(user: &str) -> Result<(), String> {
  cred_delete_impl_with_source(user, "unknown")
}

/// fallback 全件套删除（显式清除路径：.dat + .dat.bak + 全部时间戳副本，不留活密钥；
/// 与自愈“保留 .bak”严格区分）。纯文件操作，不碰 keyring，可独立单测。
fn cred_remove_fallback_all(user: &str) {
  let fallback = cred_fallback_file(user);
  let _ = std::fs::remove_file(&fallback);
  let _ = std::fs::remove_file(fallback.with_extension("dat.bak"));
  cred_remove_timestamped_backups(&fallback);
}

fn cred_delete_impl_with_source(user: &str, source: &str) -> Result<(), String> {
  let _guard = CRED_LOCK.lock().unwrap_or_else(|p| p.into_inner());
  #[cfg(debug_assertions)]
  if let Some(p) = cred_dev_file(user) { let _=std::fs::remove_file(p); return Ok(()); }

  // 顺序：keyring 先删（失败即整体失败，fallback 完好可续命，不分裂）；
  // 再删 fallback 全件套（.dat + .bak + 时间戳多代——显式清除不留活密钥，
  // 与自愈“保留 .bak”严格区分）；最后 tombstone 审计。
  if let Ok(ent) = cred_entry(user) {
    match ent.delete_credential() {
      Ok(()) => {}
      // NoEntry 视为成功（本来就无值）；其他 Err 上抛，禁止吞掉
      Err(keyring::Error::NoEntry) => {}
      Err(e) => return Err(format!("credential delete failed: {e}")),
    }
  }
  cred_remove_fallback_all(user);
  // Must-fix F：删除保留审计 tombstone（禁止审计归零——何时/何因清除是 H2 关键时间线）
  cred_meta_record_tombstone(user, source);
  Ok(())
}

/// 删除审计 tombstone（值已清，但保留何时/何因清除）。
fn cred_meta_record_tombstone(user: &str, source: &str) {
  let meta = CredMeta {
    last_write_ts: std::time::SystemTime::now()
      .duration_since(std::time::UNIX_EPOCH)
      .map(|d| d.as_secs())
      .unwrap_or(0),
    source: format!("{source}:cleared"),
    fp8: String::new(),
  };
  let dir = data_dir();
  let _ = std::fs::create_dir_all(&dir);
  let tmp = dir.join(format!(".{user}.meta.json.tmp"));
  if std::fs::write(&tmp, serde_json::to_string(&meta).unwrap_or_default()).is_ok() {
    let _ = std::fs::rename(&tmp, cred_meta_path(user));
  }
}

// ---- M6 + T1 watch 通道 ----
static WHITELIST_TX: OnceLock<watch::Sender<Vec<String>>> = OnceLock::new();
static PROXY_MODE_TX: OnceLock<watch::Sender<proxy::pac::ProxyMode>> = OnceLock::new();
// 契约：所有读方必须 clone 后立即 drop guard，再做 matches/generate_pac，不持锁跨 await
// 已通过 tokio::sync::watch 实现 clone-then-drop；编译期 lint: #[deny(clippy::await_holding_lock)] 在 engine.rs

fn seed() -> Vec<String> {
    ["github.com", "githubusercontent.com", "google.com", "youtube.com", "googlevideo.com", "githubassets.com", "googleusercontent.com", "gstatic.com", "googleapis.com", "ytimg.com", "ggpht.com","openai.com", "chatgpt.com", "anthropic.com", "claude.ai"].iter().map(|s| s.to_string()).collect()
}
const ALWAYS_TUNNEL: &[&str] = &["github.com", "githubusercontent.com"];
fn data_dir() -> std::path::PathBuf {
    static LOG_ONCE: std::sync::Once = std::sync::Once::new();
    #[cfg(windows)]
    let (dir, via_temp) = match std::env::var("APPDATA") {
        Ok(v) => (std::path::PathBuf::from(v).join("pony-desktop"), false),
        Err(_) => (std::env::temp_dir().join("pony-desktop"), true),
    };
    #[cfg(not(windows))]
    let (dir, via_temp): (std::path::PathBuf, bool) = match std::env::var("HOME") {
        Ok(h) => (std::path::PathBuf::from(h).join(".pony-desktop"), false),
        Err(_) => (std::env::temp_dir(), true),
    };
    LOG_ONCE.call_once(|| {
        log::info!("data_dir resolved: {}", dir.display());
    });
    // via_temp 时每次 warn 会刷日志（data_dir 调用频繁）——限频：进程内只告警一次
    if via_temp {
        static WARN_ONCE: std::sync::Once = std::sync::Once::new();
        WARN_ONCE.call_once(|| {
            log::warn!("data_dir: 环境变量缺失，已回退到系统临时目录: {}", dir.display());
        });
    }
    dir
}
/// 双源回读校验（A-P0-2）：禁止 value-first 单源通过——要求 fallback 与 keyring
/// 双指纹都等于期望 secret 指纹。任一源缺失/分叉即 Err（half-written 可证伪），
/// 防止 keyring-ok+fallback-fail 或 keyring 瞬时错读被误判为落盘成功。
fn cred_verify_dual_source(user: &str, secret: &str) -> Result<(), String> {
  let want = cred_fingerprint_of(secret.trim());
  let d = cred_detail_impl(user).map_err(|e| format!("隧道凭据落盘校验失败：{e}"))?;
  let ok_fb = d.fp_fallback.as_deref() == Some(want.as_str());
  let ok_kr = d.fp_keyring.as_deref() == Some(want.as_str());
  if ok_fb && ok_kr {
    return Ok(());
  }
  Err(format!(
    "隧道凭据落盘校验失败（双源不一致：fallback={} keyring={}，期望 fp8={want}）：请重试或检查系统凭据库权限",
    if ok_fb { "ok" } else { "mismatch" },
    if ok_kr { "ok" } else { "mismatch" },
  ))
}
/// 数据目录是否走了临时回退（供前端展示重启丢失风险警告；与 `data_dir()` 同口径，不读盘）。
fn data_dir_tmp_fallback() -> bool {
    #[cfg(windows)]
    {
        std::env::var("APPDATA").is_err()
    }
    #[cfg(not(windows))]
    {
        std::env::var("HOME").is_err()
    }
}
fn app_config_path() -> std::path::PathBuf { data_dir().join("app_config.json") }
fn whitelist_file_path() -> std::path::PathBuf { data_dir().join("whitelist.json") }
fn load_whitelist_from_file() -> Vec<String> {
    std::fs::read_to_string(whitelist_file_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(seed)
}
fn load_proxy_mode_from_file() -> proxy::pac::ProxyMode {
    let cfg = app_config_get();
    if let Some(m) = cfg.get("proxy_mode").and_then(|v| v.as_str()) {
        m.parse().unwrap_or(proxy::pac::ProxyMode::Whitelist)
    } else {
        proxy::pac::ProxyMode::Whitelist
    }
}
fn init_watch_from_file() {
    if WHITELIST_TX.get().is_none() {
        let wl = load_whitelist_from_file();
        let (tx, _rx) = watch::channel(wl);
        let _ = WHITELIST_TX.set(tx);
    }
    if PROXY_MODE_TX.get().is_none() {
        let mode = load_proxy_mode_from_file();
        let (tx, _rx) = watch::channel(mode);
        let _ = PROXY_MODE_TX.set(tx);
    }
}
fn ensure_watch() -> &'static watch::Sender<Vec<String>> {
    WHITELIST_TX.get_or_init(|| {
        let wl = load_whitelist_from_file();
        let (tx, _rx) = watch::channel(wl);
        tx
    })
}
fn ensure_mode_watch() -> &'static watch::Sender<proxy::pac::ProxyMode> {
    PROXY_MODE_TX.get_or_init(|| {
        let mode = load_proxy_mode_from_file();
        let (tx, _rx) = watch::channel(mode);
        tx
    })
}
static TUNNEL_TX: OnceLock<watch::Sender<(Option<String>, Option<String>)>> = OnceLock::new();
fn ensure_tunnel_watch() -> &'static watch::Sender<(Option<String>, Option<String>)> {
    TUNNEL_TX.get_or_init(|| {
        let (u, t) = tunnel_config_load();
        let (tx, _rx) = watch::channel((u, t));
        tx
    })
}
static UPSTREAM_TX: OnceLock<watch::Sender<Option<proxy::engine::Upstream>>> = OnceLock::new();
fn ensure_upstream_watch() -> &'static watch::Sender<Option<proxy::engine::Upstream>> {
    UPSTREAM_TX.get_or_init(|| {
        let (tx, _rx) = watch::channel(None);
        tx
    })
}
#[tauri::command]
fn proxy_whitelist_get() -> Vec<String> {
    if let Some(tx) = WHITELIST_TX.get() {
        let snapshot = { let g = tx.borrow(); g.clone() };
        return snapshot;
    }
    load_whitelist_from_file()
}
#[tauri::command]
fn proxy_mode_get() -> String {
    let mode = if let Some(tx) = PROXY_MODE_TX.get() {
        *tx.borrow()
    } else {
        load_proxy_mode_from_file()
    };
    match mode {
        proxy::pac::ProxyMode::Whitelist => "whitelist".into(),
        proxy::pac::ProxyMode::Global => "global".into(),
    }
}
#[tauri::command]
fn proxy_mode_set(app: tauri::AppHandle, mode: String) -> Result<(), String> {
    let parsed_mode: proxy::pac::ProxyMode = mode.parse()?;
    let tx = ensure_mode_watch();
    let _ = tx.send(parsed_mode);
    let _ = app_config_set(serde_json::json!({ "proxy_mode": mode }));
    if ENGINE_ON.load(AOrd::SeqCst) {
        let _ = proxy::sysproxy::update_pac_timestamp();
    }
    sync_tray_and_emit(&app, ENGINE_ON.load(AOrd::SeqCst));
    use tauri::Emitter;
    let _ = app.emit("proxy-mode-changed", serde_json::json!({ "mode": mode }));
    Ok(())
}
fn is_valid_domain(e: &str) -> bool {
    if e.is_empty() || e.len() > 253 { return false; }
    if e.contains('_') || e.contains('*') || e.contains(':') || e.contains('/') || e.contains('?') || e.contains('#') || e.contains(' ') { return false; }
    let parts: Vec<&str> = e.split('.').collect();
    if parts.len() < 2 { return false; } // 必须包含二级域及以上，严禁单段 TLD 通配
    for (i, p) in parts.iter().enumerate() {
        if p.is_empty() || p.len() > 63 { return false; }
        let bytes = p.as_bytes();
        if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len()-1].is_ascii_alphanumeric() { return false; }
        if !bytes.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-') { return false; }
        // 顶级域 (TLD) 不得为纯数字或带减号，且长度 >= 2
        if i == parts.len() - 1 && (!p.chars().all(|c| c.is_ascii_alphabetic()) || p.len() < 2) {
            return false;
        }
    }
    true
}
fn suffix_match(host: &str, entry: &str) -> bool {
    let h = host.to_ascii_lowercase();
    let e = entry.to_ascii_lowercase();
    if h == e { return true; }
    h.ends_with(&format!(".{e}"))
}
#[tauri::command]
fn proxy_whitelist_set(entries: Vec<String>) -> Result<(), String> {
    let mut normalized: Vec<String> = entries.iter().map(|s| {
        let mut h = s.trim().to_ascii_lowercase();
        while h.ends_with('.') { h.pop(); }
        h
    }).filter(|s| !s.is_empty()).collect();
    normalized.sort_unstable();
    normalized.dedup();
    for e in &normalized {
        if !is_valid_domain(e) { return Err(format!("无效域名: {e}")); }
    }
    // PAC 注入面：禁止包含管理面 host
    {
        let bypass_set = proxy::pac::collect_bypass_hosts();
        for b in bypass_set.iter() {
            if normalized.iter().any(|e| e == b) || normalized.iter().any(|e| suffix_match(b, e)) {
                return Err(format!("白名单禁止包含管理面 host: {b}"));
            }
            if proxy::whitelist::matches(b, &normalized) {
                return Err(format!("白名单禁止包含管理面 host: {b}"));
            }
        }
    }
    let existing = if let Some(tx) = WHITELIST_TX.get() { tx.borrow().clone() } else { load_whitelist_from_file() };
    for e in &normalized {
        if !existing.contains(e) && proxy::whitelist::matches(e, &existing) {
            if let Some(cover) = existing.iter().find(|c| proxy::whitelist::matches(e, &[(*c).clone()])) {
                return Err(format!("{} 已包含在 {} 中，无需重复添加", e, cover));
            }
            // 通用兜底：已被别名覆盖但未找到显式 cover 文案时仍拒绝
            return Err(format!("{} 已包含在现有名单的别名中，无需重复添加", e));
        }
    }
    // 父域合并子域自动移除：计算最小集
    let mut sorted = normalized.clone();
    sorted.sort_by(|a,b| a.len().cmp(&b.len()).then(a.cmp(b)));
    let mut minimal: Vec<String> = Vec::new();
    for cand in sorted {
        if proxy::whitelist::matches(&cand, &minimal) { continue; }
        minimal.retain(|ex| !proxy::whitelist::matches(ex, std::slice::from_ref(&cand)));
        minimal.push(cand);
    }
    minimal.sort_unstable();
    // validate→normalize→write tmp+rename→watch.send→broadcast_change 顺序，广播在锁外
    let dir = data_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let tmp = dir.join("whitelist.json.tmp");
    std::fs::write(&tmp, serde_json::to_string(&minimal).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, dir.join("whitelist.json")).map_err(|e| e.to_string())?;
    let tx = ensure_watch();
    let _ = tx.send(minimal.clone());
    if ENGINE_ON.load(AOrd::SeqCst) {
        let _ = proxy::sysproxy::update_pac_timestamp();
    } else {
        let ok = proxy::sysproxy::broadcast_change();
        if !ok { log::warn!("broadcast_change after whitelist set failed"); }
    }
    Ok(())
}

// ---- 隧道中继配置 ----
const TUNNEL_FILE: &str = "tunnel.json";
/// gate 隧道端点（WS↔TCP 桥）：部署于 rn.ponygo.fun/ws（本私有部署 Rust gate-server，
/// 唯一启用 USER_VERIFYING_KEY 多租户验签 + 单令牌 fallback 兼容的出口，见 crates/gate-server）。
/// 注意：与 HTTP 数据面网关（edge.ponygo.fun，cf-worker）不是同一域名，切勿混用。
/// Vercel/CF 等 Node gate（vgate/gate.ponyjob.top）仅认单令牌 TUNNEL_TOKEN_HASH，
/// 无法验证 usr_live_ 多租户 token，故不列入默认端点（用户若显式配置单令牌可自行加回）。
const GATE_WS_URL: &str = "wss://rn.ponygo.fun/ws";
/// 内置首选出海节点（原生 VPS gate / Rust gate，兼容多租户 usr_live_ 与单令牌 fallback）
const RN_GATE_URL: &str = "wss://rn.ponygo.fun/ws";
/// 默认隧道端点（私有部署真实端点；合规出口分类器认 "rn." 前缀，Google 等照常经此出口）
const DEFAULT_TUNNEL_URLS: &str = "wss://rn.ponygo.fun/ws";

/// 旧配置迁移：早期脱敏三元组（rn/vgate/gate.example.com）与 Node gate 域名
/// （vgate/gate.ponyjob.top，仅单令牌）一律收敛到支持多租户的 rn.ponygo.fun/ws，
/// 防止拨测超时 / usr_live_ 401 / 隧道连接失败。
fn migrate_tunnel_url(url: &str) -> String {
    let t = url.trim();
    // 通用：凡含脱敏占位 example.com 或仅单令牌 Node gate 域名，统一收敛到真实默认端点
    if t.contains("example.com") || t.contains("ponyjob.top") {
        return DEFAULT_TUNNEL_URLS.to_string();
    }
    // 与真实默认端点一致时保持原值
    if t == GATE_WS_URL || t == DEFAULT_TUNNEL_URLS {
        return DEFAULT_TUNNEL_URLS.to_string();
    }
    t.to_string()
}
fn validate_tunnel_url(url: &str) -> Result<(), String> {
  let urls: Vec<&str> = url.split([',', ';', '\n']).map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
  if urls.is_empty() { return Err("tunnel url cannot be empty".into()); }
  for u in urls {
    if !u.starts_with("wss://") && !u.starts_with("ws://") {
      return Err(format!("tunnel url '{u}' must start with wss:// or ws://"));
    }
  }
  Ok(())
}
#[tauri::command]
fn proxy_tunnel_get() -> serde_json::Value {
  // 口径统一（A-P1-8）：与 tunnel_config_load / tunnel_self_check 同走 migrate，
  // UI 空端点与引擎默认双端点回退不再分叉（get 展示 migrate 后值）。
  let url = tunnel_url_load().unwrap_or_default();
  let detail = cred_detail_impl(CREDENTIAL_USER_TUNNEL).unwrap_or_default();
  let (has_token, cred_error) = match (&detail.value, &detail.keyring_error) {
    (Some(t), _) if !t.is_empty() => (
      true,
      detail.keyring_error.as_deref().map(|e| serde_json::json!(format!("系统凭据库告警（已用本地备份继续，请检查凭据库权限/服务）：{e}"))).unwrap_or(serde_json::Value::Null),
    ),
    (_, Some(e)) => (false, serde_json::json!(format!("凭据损坏或编码不兼容（{e}）：请重新粘贴加速授权码"))),
    _ => (false, serde_json::Value::Null),
  };
  // P0/E4：分源指纹全暴露（H2 实锤前提）；P0/E7：上次写入审计
  let meta = cred_meta_load(CREDENTIAL_USER_TUNNEL);
  // effective_url：引擎实际使用的端点串（含默认双端点回退），UI 与引擎不再分叉
  let (eff_url, _) = tunnel_config_load();
  let user_claims = detail.value.as_deref().and_then(|tok| {
    use base64::Engine as _;
    let trimmed = tok.trim();
    if !trimmed.starts_with("usr_live_") { return None; }
    let rest = &trimmed["usr_live_".len()..];
    let dot_idx = rest.find('.')?;
    let payload_b64 = &rest[..dot_idx];
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload_b64).ok()?;
    serde_json::from_slice::<serde_json::Value>(&decoded).ok()
  });

  serde_json::json!({
    "url": url,
    "effective_url": eff_url.unwrap_or_default(),
    "has_token": has_token,
    "cred_error": cred_error,
    "fingerprint": detail.value.as_deref().map(cred_fingerprint_of),
    "fp_fallback": detail.fp_fallback,
    "fp_keyring": detail.fp_keyring,
    "cred_winner": detail.winner,
    "cred_meta": { "last_write_ts": meta.last_write_ts, "source": meta.source, "fp8": meta.fp8 },
    "data_dir": data_dir().display().to_string(),
    "data_dir_tmp_fallback": data_dir_tmp_fallback(),
    "user_claims": user_claims,
  })
}

#[tauri::command]
async fn proxy_user_profile() -> serde_json::Value {
  let detail = cred_detail_impl(CREDENTIAL_USER_TUNNEL).unwrap_or_default();
  let Some(token) = detail.value.as_deref().filter(|s| !s.trim().is_empty()) else {
    return serde_json::json!({ "ok": false, "error": "missing token" });
  };
  let token = token.trim();
  if !token.starts_with("usr_live_") {
    return serde_json::json!({ "ok": false, "error": "not a user token" });
  }

  let (eff_url, _) = tunnel_config_load();
  let gate_urls = eff_url.unwrap_or_else(|| DEFAULT_TUNNEL_URLS.to_string());

  let client = match reqwest::Client::builder()
    .no_proxy()
    .timeout(std::time::Duration::from_secs(5))
    .build()
  {
    Ok(c) => c,
    Err(e) => {
      return serde_json::json!({ "ok": false, "error": format!("http client init failed: {e}") });
    }
  };

  for raw_url in gate_urls.split([',', ';', '\n']) {
    let raw_url = raw_url.trim();
    if raw_url.is_empty() { continue; }
    let http_base = if raw_url.starts_with("wss://") {
      raw_url.replacen("wss://", "https://", 1)
    } else if raw_url.starts_with("ws://") {
      raw_url.replacen("ws://", "http://", 1)
    } else {
      continue;
    };
    let base = match url::Url::parse(&http_base) {
      Ok(u) => {
        let host = u.host_str().unwrap_or_default();
        if host.is_empty() { continue; }
        let port_str = u.port().map(|p| format!(":{}", p)).unwrap_or_default();
        format!("{}://{}{}", u.scheme(), host, port_str)
      }
      Err(_) => continue,
    };

    let profile_url = format!("{}/api/user/profile", base);

    if let Ok(resp) = client.get(&profile_url)
      .header("Authorization", format!("Bearer {}", token))
      .send()
      .await
    {
      if resp.status().is_success() {
        if let Ok(json) = resp.json::<serde_json::Value>().await {
          if json.get("code").and_then(|c| c.as_i64()) == Some(0) {
            if let Some(user) = json.get("user") {
              return serde_json::json!({
                "ok": true,
                "profile": user,
              });
            }
          }
        }
      }
    }
  }

  serde_json::json!({ "ok": false, "error": "failed to query profile from gateway" })
}
#[tauri::command]
fn proxy_tunnel_set_url(url: String) -> Result<(), String> {
  let url = url.trim().to_string();
  validate_tunnel_url(&url)?;
  let dir = data_dir();
  std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
  let tmp = dir.join("tunnel.json.tmp");
  let target = dir.join(TUNNEL_FILE);
  std::fs::write(&tmp, serde_json::to_string(&serde_json::json!({ "url": url })).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
  std::fs::rename(&tmp, target).map_err(|e| e.to_string())?;
  tunnel_watch_send_fresh();
  Ok(())
}
#[tauri::command]
fn tunnel_token_save(secret: String) -> Result<(), String> {
  if secret.trim().is_empty() { return Err("empty tunnel token".into()); }
  let secret = secret.trim().to_string();
  // P0：双写任一失败即整体失败（cred_set 双写 Err 化），禁止内存先行造成分裂
  cred_set_impl_with_source(CREDENTIAL_USER_TUNNEL, secret.clone(), "tunnel_token_save")?;
  // 双源回读校验（A-P0-2：禁止 value-first 单源通过）：失败禁止广播 watch
  cred_verify_dual_source(CREDENTIAL_USER_TUNNEL, &secret)?;
  // 直发用户输入的 secret（不回读凭据），与 configure_direct_tunnel 同口径：
  // 凭据回读失败（如外部工具以非 keyring 编码写入）不影响本次保存即时生效。
  // 单次广播（A-P1-10）：补默认端点时直写文件不广播，避免中间态被引擎/池观察到。
  let (url, _) = tunnel_config_load();
  let url = match url {
    Some(u) => u,
    // 无合法端点配置时补齐默认双 gate（裸 token 粘贴即完成全部配置）
    None => {
      let dir = data_dir();
      std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
      let tmp = dir.join("tunnel.json.tmp");
      let target = dir.join(TUNNEL_FILE);
      let body = serde_json::to_string(&serde_json::json!({ "url": DEFAULT_TUNNEL_URLS })).map_err(|e| e.to_string())?;
      std::fs::write(&tmp, body).map_err(|e| e.to_string())?;
      std::fs::rename(&tmp, target).map_err(|e| e.to_string())?;
      DEFAULT_TUNNEL_URLS.to_string()
    }
  };
  let _ = ensure_tunnel_watch().send((Some(url), Some(secret)));
  Ok(())
}

/// 本机隧道令牌指纹：SHA-256 前 8 位 hex（用于与运维侧/gate 部署核对，不含可爆破材料）。
fn tunnel_token_fingerprint() -> Option<String> {
  use sha2::{Digest, Sha256};
  let t = cred_get_impl(CREDENTIAL_USER_TUNNEL).ok().flatten().filter(|s| !s.is_empty())?;
  let h = Sha256::digest(t.as_bytes());
  Some(hex::encode(&h[..4]))
}

fn is_native_vps(u: &str) -> bool {
    u.contains("searchxai") || u.contains("rn.") || u.contains("rn.example.com") || u.contains("192.210.231.8")
}

/// 从配置或默认端点中解析指定接口 (rn / cf / vercel) 的 gate URL。
fn resolve_gate_url_for_iface(iface: &str) -> Option<String> {
    let url_raw = std::fs::read_to_string(data_dir().join(TUNNEL_FILE)).ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("url").and_then(|u| u.as_str()).map(migrate_tunnel_url))
        .unwrap_or_else(|| DEFAULT_TUNNEL_URLS.to_string());
    let urls: Vec<String> = url_raw.split([',', ';', '\n']).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();

    let is_user_token = cred_get_impl(CREDENTIAL_USER_TUNNEL)
        .ok()
        .flatten()
        .map(|t| t.trim().starts_with("usr_live_"))
        .unwrap_or(false);

    // 若当前使用的是多租户令牌 (usr_live_)，目前全网仅 Rust 原生出口 (rn.ponygo.fun) 启用了非对称 Ed25519 验签；
    // 外部 Node/CF/Vercel 网关仅认单令牌哈希，会无条件返回 401。因此多租户模式下，所有接口拨测均统一定向至可验签的 rn 端点。
    if is_user_token {
        return urls.iter().find(|u| is_native_vps(u)).cloned().or(Some(RN_GATE_URL.to_string()));
    }

    match iface {
        "rn" => urls.iter().find(|u| is_native_vps(u)).cloned().or(Some(RN_GATE_URL.to_string())),
        "vercel" => urls.iter().find(|u| u.contains("vercel") || u.contains("vgate"))
            .cloned()
            .or_else(|| urls.iter().find(|u| is_native_vps(u)).cloned())
            .or_else(|| urls.first().cloned())
            .or(Some(RN_GATE_URL.to_string())),
        "cf" => urls.iter().find(|u| !u.contains("vercel") && !u.contains("vgate") && !is_native_vps(u))
            .cloned()
            .or_else(|| urls.iter().find(|u| is_native_vps(u)).cloned())
            .or_else(|| urls.first().cloned())
            .or(Some(GATE_WS_URL.to_string())),
        _ => None,
    }
}

/// 从 ws/wss/http/https URL 提取 host:port（缺省端口根据 scheme 设为 443 或 80）。
fn extract_host_port_from_url(raw: &str) -> Option<String> {
    let s = raw.trim();
    let (scheme, without_scheme) = if let Some(rest) = s.strip_prefix("wss://") {
        ("wss", rest)
    } else if let Some(rest) = s.strip_prefix("ws://") {
        ("ws", rest)
    } else if let Some(rest) = s.strip_prefix("https://") {
        ("https", rest)
    } else if let Some(rest) = s.strip_prefix("http://") {
        ("http", rest)
    } else {
        ("", s)
    };
    let host_part = without_scheme.split('/').next()?.split('?').next()?.split('#').next()?;
    if host_part.is_empty() { return None; }
    if host_part.contains(':') {
        Some(host_part.to_string())
    } else {
        let default_port = if scheme == "ws" || scheme == "http" { 80 } else { 443 };
        Some(format!("{host_part}:{default_port}"))
    }
}

/// 解析 pony-gate:// 连接口令：base64url(JSON {"u": url, "t": token})。
/// 长期有效、无加密（机密性与 token 等同）；与一次性迁移用的 pproxy-sync:// 定位不同。
fn parse_connect_code(code: &str) -> Result<(String, String), String> {
  if code.len() > 4096 {
    return Err("连接口令长度超出限制（最大 4096 字符）".into());
  }
  use base64::Engine as _;
  let encoded = code
    .trim()
    .strip_prefix("pony-gate://")
    .ok_or_else(|| "连接口令须以 pony-gate:// 开头".to_string())?;
  let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
    .decode(encoded)
    .or_else(|_| base64::engine::general_purpose::STANDARD.decode(encoded))
    .map_err(|_| "连接口令格式错误（Base64 解码失败）".to_string())?;
  let v: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| "连接口令内容不是合法 JSON".to_string())?;
  // 版本字段：缺省视为 v1；未来字段不兼容时拒绝
  if let Some(vn) = v.get("v").and_then(|x| x.as_u64()) {
    if vn != 1 { return Err(format!("连接口令版本不支持（v{vn}），请更新软件后重试")); }
  }
  let url = v.get("u").and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty())
    .ok_or_else(|| "连接口令缺少端点字段 u".to_string())?;
  let token = v.get("t").and_then(|x| x.as_str()).map(str::trim).filter(|s| !s.is_empty())
    .ok_or_else(|| "连接口令缺少令牌字段 t".to_string())?;
  validate_tunnel_url(url)?;
  // 连接口令强制 wss://（明文 ws:// 会让 Bearer token 裸奔，属于投毒入口）
  if url.split([',', ';', '\n']).map(|s| s.trim()).filter(|s| !s.is_empty()).any(|u| !u.starts_with("wss://")) {
    return Err("连接口令的端点必须使用 wss:// 加密端点".into());
  }
  Ok((url.to_string(), token.to_string()))
}

/// 一键导入 pony-gate:// 连接口令：经原子命令写端点 + 写凭据 + 单次广播，即时生效（无需重启）。
#[tauri::command]
fn tunnel_connect_code_import(code: String) -> Result<serde_json::Value, String> {
  let (url, token) = parse_connect_code(&code)?;
  let set_res = tunnel_config_set(Some(url.clone()), Some(token))?;
  Ok(serde_json::json!({
    "success": true,
    "url": url,
    "fingerprint": set_res.get("fingerprint").cloned().unwrap_or(serde_json::Value::Null),
    "message": "连接口令已导入，端点与令牌即时生效",
  }))
}

/// 隧道健康自检：本机凭据可读性 + token 指纹 + 逐 gate 实测（WS 升级成功即证明该端哈希与本机 token 一致）。
/// P0/E3+E10：error 必须分类（auth401 / denied门禁 / 超时），禁止把门禁 denied 误判为鉴权 401。
#[tauri::command]
async fn tunnel_self_check() -> Result<serde_json::Value, String> {
  // Must-fix E：与 proxy_tunnel_get 同口径（value-first + 显式 keyring 告警）
  let (cred, keyring_warn) = cred_get_with_warning(CREDENTIAL_USER_TUNNEL);
  let (cred_ok, cred_error, token): (bool, serde_json::Value, Option<String>) = match cred {
    Ok(Some(t)) if !t.is_empty() => (
      true,
      keyring_warn.map(serde_json::Value::String).unwrap_or(serde_json::Value::Null),
      Some(t),
    ),
    Ok(_) => (false, serde_json::json!("凭据为空：请粘贴加速授权码"), None),
    Err(e) => (false, serde_json::json!(format!("凭据损坏或编码不兼容（{e}）：请重新粘贴加速授权码")), None),
  };
  let url_raw = std::fs::read_to_string(data_dir().join(TUNNEL_FILE)).ok()
    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
    .and_then(|v| v.get("url").and_then(|u| u.as_str()).map(migrate_tunnel_url))
    .unwrap_or_else(|| GATE_WS_URL.to_string());
  let urls: Vec<String> = url_raw.split([',', ';', '\n']).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
  let mut gates = Vec::new();
  for u in urls {
    let name = if u.contains("searchxai") || u.contains("rn.") || u.contains("192.210.231.8") {
        "rn"
    } else if u.contains("vercel") || u.contains("vgate") {
        "vercel"
    } else {
        "cf"
    };
    let item = match &token {
      Some(t) => {
        // Upgrade 探针与 bind 探针并发跑；旧 kind 取 bind 分类（无 token 仍为 no_token）
        let (up_res, bind_res) = tokio::join!(
          proxy::engine_tunnel::probe_gate_rtt(&u, t),
          proxy::engine_tunnel::probe_via_gate(&u, t, "www.google.com", 443)
        );
        let (up_ok, up_ms, up_kind, up_err) = match up_res {
          Ok(ms) => (true, serde_json::json!(ms), "ok".to_string(), serde_json::Value::Null),
          Err(e) => (false, serde_json::json!(0), proxy::engine_tunnel::classify_probe_error(&e).to_string(), serde_json::json!(e)),
        };
        let (bind_ok, bind_ms, bind_kind, bind_err) = match bind_res {
          Ok(ms) => (true, serde_json::json!(ms), "ok".to_string(), serde_json::Value::Null),
          Err(e) => (false, serde_json::json!(0), proxy::engine_tunnel::classify_probe_error(&e).to_string(), serde_json::json!(e)),
        };
        serde_json::json!({
          "name": name, "url": u,
          "ok": bind_ok, "ms": bind_ms, "error": bind_err, "kind": bind_kind,
          "kind_upgrade": up_kind, "upgrade_ok": up_ok, "upgrade_ms": up_ms, "upgrade_error": up_err,
          "kind_bind": bind_kind, "bind_ok": bind_ok, "bind_ms": bind_ms,
        })
      }
      None => serde_json::json!({ "name": name, "url": u, "ok": false, "error": "no token", "kind": "no_token", "kind_upgrade": "no_token", "kind_bind": "no_token" }),
    };
    gates.push(item);
  }
  // P0/E4+E7：分源指纹 + 写入审计随自检一起暴露（H2 实锤三值）
  let detail = cred_detail_impl(CREDENTIAL_USER_TUNNEL).unwrap_or_default();
  let meta = cred_meta_load(CREDENTIAL_USER_TUNNEL);
  Ok(serde_json::json!({
    "fingerprint": tunnel_token_fingerprint(),
    "cred_ok": cred_ok,
    "cred_error": cred_error,
    "gates": gates,
    "fp_fallback": detail.fp_fallback,
    "fp_keyring": detail.fp_keyring,
    "cred_winner": detail.winner,
    "cred_meta": { "last_write_ts": meta.last_write_ts, "source": meta.source, "fp8": meta.fp8 },
    "data_dir": data_dir().display().to_string(),
    "data_dir_tmp_fallback": data_dir_tmp_fallback(),
  }))
}
#[tauri::command]
fn tunnel_token_clear() -> Result<(), String> {
  cred_delete_impl_with_source(CREDENTIAL_USER_TUNNEL, "tunnel_token_clear")?;
  // A-P1-12：显式清除直发广播，绕过防毒化守卫——清除是用户安全意图，
  // 即使 keyring 瞬时故障也不得让旧凭据在引擎续命（与瞬时故障的旧值续命严格区分）
  let _ = ensure_tunnel_watch().send(tunnel_config_load());
  // 清除令牌时，重置 configured 状态为 false，确保前端回到初始接入状态
  let _ = app_config_set(serde_json::json!({ "configured": false }));
  Ok(())
}
/// 端点+凭据原子设置：url/secret 均为 Option（None=沿用）；任一失败即 Err 且不广播。
/// 成功后回读校验凭据（有 secret 时）再单次广播，最后切 direct/configured。
#[tauri::command]
fn tunnel_config_set(url: Option<String>, secret: Option<String>) -> Result<serde_json::Value, String> {
  if url.is_none() && secret.is_none() {
    return Err("隧道端点与令牌均为空：请至少提供其中一项".into());
  }
  let norm_url: Option<String> = match url {
    Some(u) => {
      let t = u.trim().to_string();
      validate_tunnel_url(&t)?;
      if !t.split([',', ';', '\n']).map(|s| s.trim()).filter(|s| !s.is_empty()).all(|x| x.starts_with("wss://") || x.starts_with("ws://")) {
        return Err("tunnel url must start with wss:// or ws://".into());
      }
      Some(t)
    }
    None => None,
  };
  let norm_secret: Option<String> = match secret {
    Some(s) => {
      let t = s.trim().to_string();
      if t.is_empty() { return Err("隧道令牌为空：已保留旧令牌，未覆盖".into()); }
      Some(t)
    }
    None => None,
  };
  // 先写端点（有 url 时）再双写凭据（有 secret 时）；任一失败即 Err，
  // 且回滚已落盘的端点（真原子：失败即“什么都没变”，调用方可安全重试）。
  // 注意：端点此处直写文件而不调用 proxy_tunnel_set_url，避免中途广播破坏原子性。
  let prev_url_raw = std::fs::read_to_string(data_dir().join(TUNNEL_FILE)).ok();
  let rollback_url = |prev: &Option<String>| {
    let target = data_dir().join(TUNNEL_FILE);
    match prev {
      Some(prev) => {
        let tmp = data_dir().join("tunnel.json.tmp");
        if std::fs::write(&tmp, prev).is_ok() {
          let _ = std::fs::rename(&tmp, target);
        }
      }
      None => {
        let _ = std::fs::remove_file(target);
      }
    }
  };
  if let Some(ref u) = norm_url {
    let dir = data_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let tmp = dir.join("tunnel.json.tmp");
    let target = dir.join(TUNNEL_FILE);
    std::fs::write(&tmp, serde_json::to_string(&serde_json::json!({ "url": u })).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, target).map_err(|e| e.to_string())?;
  }
  if let Some(ref s) = norm_secret {
    if let Err(e) = cred_set_impl_with_source(CREDENTIAL_USER_TUNNEL, s.clone(), "tunnel_config_set") {
      rollback_url(&prev_url_raw);
      return Err(e);
    }
  }
  // 成功后双源回读校验凭据（有 secret 时：双指纹一致才算落盘成功），再单次广播；
  // 校验失败回滚端点（真原子：失败即“什么都没变”）
  if let Some(ref s) = norm_secret {
    if let Err(e) = cred_verify_dual_source(CREDENTIAL_USER_TUNNEL, s) {
      rollback_url(&prev_url_raw);
      return Err(e);
    }
  }
  let _ = ensure_tunnel_watch().send(tunnel_config_load());
  // 配置标记落盘失败必须上抛（A-P0-3：禁止 `configured=true` 虚报）
  app_config_set(serde_json::json!({ "mode_type": "direct", "configured": true }))?;
  let echo_url = tunnel_url_load().unwrap_or_default();
  Ok(serde_json::json!({
    "success": true,
    "url": echo_url,
    "fingerprint": tunnel_token_fingerprint(),
    "message": "隧道配置已更新并即时生效",
  }))
}
/// P0：401 自愈成功后的落盘（禁止只广播 watch 不落盘——否则 probe/流量分叉 + 重启丢失）。
/// 与 cred_set 同口径（keyring 主 + fallback 备 + 审计），失败返回 Err 由调用方告警。
pub(crate) fn persist_healed_tunnel_token(secret: &str, source: &str) -> Result<(), String> {
    cred_set_impl_with_source(CREDENTIAL_USER_TUNNEL, secret.trim().to_string(), source)
}

/// 隧道端点加载：读 tunnel.json + migrate + validate，失败返回 None（不碰凭据）。
fn tunnel_url_load() -> Option<String> {
  std::fs::read_to_string(data_dir().join(TUNNEL_FILE)).ok()
    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
    .and_then(|v| v.get("url").and_then(|u| u.as_str()).map(migrate_tunnel_url))
    .filter(|u| validate_tunnel_url(u).is_ok())
}
/// 隧道令牌加载状态：Ok=值或无；Err=keyring 瞬时错（调用方决定是否毒化下游）。
fn tunnel_token_load_status() -> Result<Option<String>, String> {
  cred_get_impl(CREDENTIAL_USER_TUNNEL).map(|v| v.filter(|t| !t.is_empty()))
}
/// 防毒化广播：fresh 全空而旧 watch 非空且 keyring 当前报错 → 跳过发送（旧值续命），否则发送。
fn tunnel_watch_send_fresh() {
  let fresh = tunnel_config_load();
  if fresh == (None, None) {
    let stale = {
      let g = ensure_tunnel_watch().borrow();
      g.clone()
    };
    if stale != (None, None) {
      if let Ok(d) = cred_detail_impl(CREDENTIAL_USER_TUNNEL) {
        if d.keyring_error.is_some() {
          log::warn!("tunnel_watch_send_fresh: keyring 瞬时故障，跳过空值广播以防毒化引擎（旧值续命中）");
          return;
        }
      }
    }
  }
  let _ = ensure_tunnel_watch().send(fresh);
}

fn tunnel_config_load() -> (Option<String>, Option<String>) {
  let url = tunnel_url_load();
  let token = tunnel_token_load_status().ok().flatten();
  match (url, token) {
    (Some(u), Some(t)) => (Some(u), Some(t)),
    // url 缺失但 token 存在 → 回退默认双端点（token 存在才回退，避免无 token 时引擎空转）
    (None, Some(t)) => (Some(DEFAULT_TUNNEL_URLS.to_string()), Some(t)),
    _ => (None, None),
  }
}
static ENGINE_ON: AtomicBool = AtomicBool::new(false);
static SNAPSHOT: std::sync::Mutex<Option<proxy::sysproxy::Snapshot>> = std::sync::Mutex::new(None);
static ENGINE_TASK: std::sync::Mutex<Option<tauri::async_runtime::JoinHandle<()>>> = std::sync::Mutex::new(None);
fn sync_tray_and_emit(app: &tauri::AppHandle, on: bool) {
  use tauri::Emitter;
  let current_mode = if let Some(tx) = PROXY_MODE_TX.get() { *tx.borrow() } else { load_proxy_mode_from_file() };
  let mode_str = match current_mode { proxy::pac::ProxyMode::Whitelist => "whitelist", proxy::pac::ProxyMode::Global => "global" };
  let _ = app.emit("proxy-status-changed", serde_json::json!({"on": on, "mode": mode_str}));
  let _ = app.emit("proxy-ready", serde_json::json!({"ready": true, "on": on, "mode": mode_str}));
  if let Some(toggle) = TRAY_TOGGLE_ITEM.get() {
    let _ = toggle.set_checked(on);
    let _ = toggle.set_text(if on { "系统代理: 已启用" } else { "系统代理: 已停用" });
  }
  if let Some(mode_wl) = TRAY_MODE_WL_ITEM.get() {
    let _ = mode_wl.set_checked(current_mode == proxy::pac::ProxyMode::Whitelist);
  }
  if let Some(mode_gb) = TRAY_MODE_GB_ITEM.get() {
    let _ = mode_gb.set_checked(current_mode == proxy::pac::ProxyMode::Global);
  }
}
fn proxy_enable_inner(app: tauri::AppHandle) -> Result<(), String> {
    if ENGINE_ON.load(AOrd::SeqCst) { sync_tray_and_emit(&app, true); return Ok(()); }
    let mut wl = { if let Some(tx)=WHITELIST_TX.get(){tx.borrow().clone()} else { init_watch_from_file(); WHITELIST_TX.get().map(|tx| tx.borrow().clone()).unwrap_or_else(load_whitelist_from_file) } };
    for h in ALWAYS_TUNNEL { if !wl.iter().any(|w| w==h) { wl.push(h.to_string()); } }
    // 按出网模式装配通道：chained → 远端上游代理；direct → WS gate 隧道
    let cfg_json = app_config_get();
    let mut mode_type = cfg_json.get("mode_type").and_then(|v| v.as_str()).unwrap_or("direct").to_string();
    let raw_host = cfg_json.get("remote_host").and_then(|v| v.as_str()).unwrap_or("").trim();
    if mode_type == "chained"
        && (raw_host.is_empty() || raw_host.starts_with("127.0.0.1:"))
        && cred_get_impl(CREDENTIAL_USER_TUNNEL).ok().flatten().is_some()
        && cred_get_impl(CREDENTIAL_USER_PROXY).ok().flatten().unwrap_or_default().is_empty()
    {
        mode_type = "direct".to_string();
        let _ = app_config_set(serde_json::json!({ "mode_type": "direct" }));
    }
    let upstream = if mode_type == "chained" {
        let raw_host = cfg_json.get("remote_host").and_then(|v| v.as_str()).unwrap_or("").trim();
        if raw_host.is_empty() {
            return Err("远端代理未配置：请先在首页「方案 B」填写服务器地址或粘贴连接口令".into());
        }
        // 容错：剥掉误带的 scheme；缺端口回落 8899
        let bare = raw_host
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .trim_end_matches('/');
        let host = if bare.contains(':') { bare.to_string() } else { format!("{bare}:8899") };
        let username = cfg_json.get("username").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
        let password = cred_get_impl(CREDENTIAL_USER_PROXY).ok().flatten().unwrap_or_default();
        Some(proxy::engine::Upstream { host, username, password })
    } else {
        None
    };
    if upstream.is_none() {
        let (tunnel_url, tunnel_token) = tunnel_config_load();
        if !wl.is_empty() && (tunnel_url.is_none() || tunnel_token.is_none()) {
            // 细分根因：凭据读取失败（编码污染）与「未配置」是两类事故，文案必须区分
            if let Err(e) = cred_get_impl(CREDENTIAL_USER_TUNNEL) {
                return Err(format!("隧道凭据读取失败（{e}）：可能是凭据被外部工具以不兼容编码写入。请在「设置 → 方案 A」重新粘贴加速授权码即可修复，无需重启"));
            }
            return Err("隧道未配置：白名单流量无法出网。请先在「设置 → 方案 A」填写授权码，或在首页粘贴同步口令，再开启总开关".into());
        }
        // 防毒化：fresh 全空而旧值非空且 keyring 瞬时错时跳过覆盖（旧值续命）
        tunnel_watch_send_fresh();
    }
    {
        let tx = ensure_watch();
        if tx.borrow().clone() != wl { let _ = tx.send(wl.clone()); }
        let _ = ensure_upstream_watch().send(upstream);
    }
    // Engine singleton: reuse existing task if alive (热更新 via watch, 不重复 bind)
    let already_running = ENGINE_TASK.lock().unwrap_or_else(|p| p.into_inner()).is_some();
    if !already_running {
        let rx = ensure_watch().subscribe();
        let rx_mode = ensure_mode_watch().subscribe();
        let rx_tunnel = ensure_tunnel_watch().subscribe();
        let rx_pool = ensure_tunnel_watch().subscribe();
        let rx_upstream = ensure_upstream_watch().subscribe();
        let stats = get_or_init_engine_stats();
        let rx_clone = rx.clone();
        // 方案 A：待命隧道池（预建 WS，establish 热态首帧）——池持有独立 tunnel watch，
        // 端点/token 变化时自动清池重建
        let pool = proxy::engine_tunnel::TunnelPool::new(rx_pool);
        let handle = tauri::async_runtime::spawn(async move {
            let cfg = proxy::engine::EngineConfig {
                listen_addr: "127.0.0.1:18900".into(),
                whitelist: rx_clone,
                mode: rx_mode,
                tunnel: rx_tunnel,
                upstream: rx_upstream,
                pool,
                // 回环 18900 保持无界（会话生命周期零变更）
                limits: proxy::engine::RelayLimits::default(),
            };
            if let Err(e) = proxy::engine::run(cfg, stats).await { log::warn!("proxy engine exited: {e}"); }
        });
        *ENGINE_TASK.lock().unwrap_or_else(|p| p.into_inner()) = Some(handle);
    } else {
        // Already running: whitelist 与 tunnel/upstream 已 via watch 更新，无需重 spawn
        log::info!("engine already running, reuse existing listener");
    }
    // Probe: must succeed before setting PAC, otherwise fail fast (Blocker #1)
    let probe_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        if std::net::TcpStream::connect("127.0.0.1:18900").is_ok() { break; }
        if std::time::Instant::now() >= probe_deadline { break; }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    if std::net::TcpStream::connect("127.0.0.1:18900").is_err() {
        std::thread::sleep(std::time::Duration::from_millis(500));
        if std::net::TcpStream::connect("127.0.0.1:18900").is_err() {
            // 清理刚 spawn 的失败 task
            if let Some(h) = ENGINE_TASK.lock().unwrap_or_else(|p| p.into_inner()).take() {
                h.abort();
            }
            return Err("代理引擎启动失败：127.0.0.1:18900 未就绪，请检查端口占用后重试".into());
        }
    }
    let snap = proxy::sysproxy::enable(proxy::sysproxy::Mode::Pac)?;
    *SNAPSHOT.lock().unwrap_or_else(|p| p.into_inner()) = Some(snap);
    ENGINE_ON.store(true, AOrd::SeqCst);
    sync_tray_and_emit(&app, true);
    use tauri::Emitter; let _ = app.emit("proxy-ready", serde_json::json!({"on": true}));
    Ok(())
}
fn proxy_disable_inner(app: tauri::AppHandle) -> Result<(), String> {
    let snap_opt = SNAPSHOT.lock().unwrap_or_else(|p| p.into_inner()).clone();
    if let Some(snap) = snap_opt.clone() {
        proxy::sysproxy::disable(&snap).map_err(|e| { log::warn!("proxy disable failed: {e}"); e })?;
    } else {
        let _ = proxy::sysproxy::disable_with_persisted_fallback(None).map_err(|e| { log::warn!("disable fallback failed: {e}"); e });
    }
    *SNAPSHOT.lock().unwrap_or_else(|p| p.into_inner()) = None;
    let _was_on = ENGINE_ON.swap(false, AOrd::SeqCst);
    traffic_flush();
    sync_tray_and_emit(&app, false);
    Ok(())
}
#[tauri::command]
/// 异步化：proxy_enable_inner 含文件 IO 与系统代理注册表操作，同步命令跑在主线程会冻结 UI。
/// spawn_blocking 让其在阻塞线程池执行，前端 invoke 调用方式不变。
async fn proxy_enable(app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || proxy_enable_inner(app))
        .await
        .map_err(|e| e.to_string())?
}
#[tauri::command]
async fn proxy_disable(app: tauri::AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || proxy_disable_inner(app))
        .await
        .map_err(|e| e.to_string())?
}

// ---- LAN 接入（C4）：独立于回环引擎的 0.0.0.0:<PPROXY_LAN_PORT> CONNECT 监听 ----
// 开关来源：app_config JSON 键 `allow_lan_clients`（默认 false）。回环 127.0.0.1:18900
// 的行为完全不变（系统代理/PAC 依赖其免鉴权）；本监听只服务「允许局域网设备接入」。
// 生命周期：开关命令启停；进程退出（引擎唯一终止路径）时同步 abort，不留后台任务。

struct LanRuntime {
    listener: proxy::engine::LanListener,
}

static LAN_RUNTIME: std::sync::Mutex<Option<LanRuntime>> = std::sync::Mutex::new(None);

fn lan_is_listening() -> bool {
    // 以监听任务存活为准：accept 循环致命退出后必须报 false，避免 UI 与实况分裂
    LAN_RUNTIME
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .map(|rt| rt.listener.is_alive())
        .unwrap_or(false)
}

fn lan_enabled_from_config() -> bool {
    app_config_get()
        .get("allow_lan_clients")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// 当前隧道令牌：watch 快照优先（热更新、零 keyring IPC），缺失时回读凭据库。
fn current_lan_token() -> Option<String> {
    let from_watch = TUNNEL_TX.get().and_then(|tx| {
        let g = tx.borrow();
        g.1.clone()
    });
    from_watch
        .filter(|t| !t.trim().is_empty())
        .or_else(|| {
            cred_get_impl(CREDENTIAL_USER_TUNNEL)
                .ok()
                .flatten()
                .filter(|t| !t.trim().is_empty())
        })
}

/// LAN 模式订阅 URL：令牌存在时带 `?token=`（订阅端点按 C5 口径校验），否则裸 URL。
fn lan_subscription_url(lan_ip: &str, port: u16, token: Option<&str>) -> String {
    match token.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => format!("http://{lan_ip}:{port}/clash.yaml?token={t}"),
        None => format!("http://{lan_ip}:{port}/clash.yaml"),
    }
}

async fn stop_lan_listener() {
    let prev = LAN_RUNTIME.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(rt) = prev {
        rt.listener.stop().await;
    }
}

fn abort_lan_listener_now() {
    let prev = LAN_RUNTIME.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(rt) = prev {
        rt.listener.abort();
    }
}

/// 启动 LAN 监听（幂等：先停旧实例）；绑定失败把原因回给 UI。
async fn start_lan_listener() -> Result<serde_json::Value, String> {
    stop_lan_listener().await;
    let port = proxy::engine::lan_port_from_env();
    let listen_addr = format!("0.0.0.0:{port}");
    let token_provider: std::sync::Arc<dyn Fn() -> Option<String> + Send + Sync> =
        std::sync::Arc::new(current_lan_token);
    let subscription_yaml: std::sync::Arc<dyn Fn() -> String + Send + Sync> =
        std::sync::Arc::new(|| {
            // 每次拉取按当前 LAN IP / 端口 / 令牌重建，避免手机拿到过期凭据
            let ip = get_desktop_lan_ip();
            let p = proxy::engine::lan_port_from_env();
            let tok = current_lan_token();
            build_clash_meta_yaml(&ip, p, tok.as_deref(), None).unwrap_or_default()
        });
    let cfg = proxy::engine::LanConfig {
        listen_addr: listen_addr.clone(),
        token_provider,
        subscription_yaml,
        engine: proxy::engine::EngineConfig {
            // 该字段不参与 LAN 监听；分派复用回环引擎同一套 watch 通道 / 统计
            listen_addr: "127.0.0.1:18900".into(),
            whitelist: ensure_watch().subscribe(),
            mode: ensure_mode_watch().subscribe(),
            tunnel: ensure_tunnel_watch().subscribe(),
            upstream: ensure_upstream_watch().subscribe(),
            pool: proxy::engine_tunnel::TunnelPool::with_size(ensure_tunnel_watch().subscribe(), 0),
            // LanListener::start 会强制注入 LAN 会话 idle/absolute 有界生命周期
            limits: proxy::engine::RelayLimits::default(),
        },
        stats: get_or_init_engine_stats(),
    };
    let listener = proxy::engine::LanListener::start(cfg)
        .await
        .map_err(|e| format!("局域网监听启动失败（{listen_addr}）：{e}"))?;
    let actual_port = listener.port;
    *LAN_RUNTIME.lock().unwrap_or_else(|p| p.into_inner()) = Some(LanRuntime { listener });
    Ok(serde_json::json!({
        "enabled": true,
        "port": actual_port,
        "has_token": current_lan_token().is_some(),
    }))
}

/// 开关「允许局域网设备接入」：落盘 `allow_lan_clients` 并启停 LAN 监听。
/// 启动失败时回滚配置为 false（不留下「开关说开、实际没监听」的分裂状态）。
#[tauri::command]
async fn proxy_lan_toggle(enabled: bool) -> Result<serde_json::Value, String> {
    if enabled {
        app_config_set(serde_json::json!({ "allow_lan_clients": true }))?;
        match start_lan_listener().await {
            Ok(info) => Ok(info),
            Err(e) => {
                let _ = app_config_set(serde_json::json!({ "allow_lan_clients": false }));
                Err(e)
            }
        }
    } else {
        stop_lan_listener().await;
        app_config_set(serde_json::json!({ "allow_lan_clients": false }))?;
        Ok(serde_json::json!({
            "enabled": false,
            "port": proxy::engine::lan_port_from_env(),
        }))
    }
}

#[tauri::command]
fn proxy_status() -> serde_json::Value {
    let mode = if let Some(tx) = PROXY_MODE_TX.get() { *tx.borrow() } else { load_proxy_mode_from_file() };
    serde_json::json!({
        "engine_running": ENGINE_ON.load(AOrd::SeqCst),
        "mode": match mode { proxy::pac::ProxyMode::Whitelist => "whitelist", proxy::pac::ProxyMode::Global => "global" }
    })
}
async fn dial_via_proxy(proxy_addr: &str, host: &str, port: u16) -> std::io::Result<()> {
    let mut s = tokio::net::TcpStream::connect(proxy_addr).await?;
    let req = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n{}: 1\r\n\r\n", proxy::engine::INTERNAL_PROBE_HEADER);
    s.write_all(req.as_bytes()).await?;
    let mut buf: Vec<u8> = Vec::with_capacity(128);
    let mut tmp = [0u8; 1024];
    loop {
        let n = s.read(&mut tmp).await?;
        if n == 0 { return Err(std::io::Error::other("proxy closed before response")); }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 8*1024 { break; }
    }
    let head = String::from_utf8_lossy(&buf);
    if head.starts_with("HTTP/1.1 2") || head.starts_with("HTTP/1.0 2") { Ok(()) } else { Err(std::io::Error::other(format!("proxy refused: {}", head.lines().next().unwrap_or("")))) }
}
#[tauri::command]
async fn proxy_test_sites() -> Result<Vec<serde_json::Value>, String> {
    if !ENGINE_ON.load(AOrd::SeqCst) { return Err("代理未启用：请先打开系统代理总开关".into()); }
    const PROXY_ADDR: &str = "127.0.0.1:18900";
    let sites = ["google.com", "github.com", "x.com", "openai.com", "anthropic.com"];

    let mut tasks = Vec::new();
    for site in sites {
        tasks.push(async move {
            let started = std::time::Instant::now();
            // 单站 10s：CF 托管目标（openai/anthropic）须先吃一次 CF gate 拒绝再 failover
            // 到非 CF 出口，实测全程 ~5.5s 起，4s 预算必然误报超时；测试并行执行，互不拖累。
            let r = tokio::time::timeout(std::time::Duration::from_secs(10), dial_via_proxy(PROXY_ADDR, site, 443)).await;
            let ok = matches!(r, Ok(Ok(())));
            let ms = started.elapsed().as_millis() as u64;
            let error = match &r {
                Err(_) => "timeout".to_string(),
                Ok(Err(e)) => e.to_string(),
                Ok(Ok(())) => String::new(),
            };
            serde_json::json!({"site": site, "ok": ok, "ms": ms, "error": error})
        });
    }

    let results = futures_util::future::join_all(tasks).await;
    Ok(results)
}

// ---- 流量统计（CF / Vercel / Upstream 出口用量）：引擎原子计数 + 周期持久化 ----
static ENGINE_STATS: OnceLock<std::sync::Arc<proxy::engine::EngineStats>> = OnceLock::new();

fn get_or_init_engine_stats() -> std::sync::Arc<proxy::engine::EngineStats> {
    ENGINE_STATS.get_or_init(|| std::sync::Arc::new(proxy::engine::EngineStats::default())).clone()
}

#[derive(Clone, serde::Serialize, serde::Deserialize, Default)]
#[serde(default)]
struct EgressBucket {
    reqs: u64,
    up: u64,
    down: u64,
}

#[derive(Clone, serde::Serialize, serde::Deserialize, Default)]
#[serde(default)]
struct TrafficPersist {
    /// 本地日期 YYYY-MM-DD；与今天不一致时：旧「今日」并入 7 日历史后清零（跨天 rollover）
    date: String,
    today_cf: EgressBucket,
    today_vercel: EgressBucket,
    today_rn: EgressBucket,
    today_upstream: EgressBucket,
    total_cf: EgressBucket,
    total_vercel: EgressBucket,
    total_rn: EgressBucket,
    total_upstream: EgressBucket,
    /// 已结束的最近若干天（不含今天），最多 6 条；展示时与今日拼成 7 天柱状图
    history: Vec<DayEntry>,
    /// 近 24 小时分桶记录（每小时一条），按时间升序
    hourly: Vec<HourEntry>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize, Default)]
#[serde(default)]
struct DayEntry {
    date: String,
    cf: EgressBucket,
    vercel: EgressBucket,
    rn: EgressBucket,
    upstream: EgressBucket,
}

#[derive(Clone, serde::Serialize, serde::Deserialize, Default)]
#[serde(default)]
struct HourEntry {
    hour: String,
    cf: EgressBucket,
    vercel: EgressBucket,
    rn: EgressBucket,
    upstream: EgressBucket,
}

static TRAFFIC_STATE: std::sync::Mutex<Option<TrafficPersist>> = std::sync::Mutex::new(None);
/// 已并入 TRAFFIC_STATE 的引擎原子读数基线
type TrafficRawCounters = (u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64);
static TRAFFIC_BASE: std::sync::Mutex<Option<TrafficRawCounters>> = std::sync::Mutex::new(None);

fn traffic_path() -> std::path::PathBuf { data_dir().join("traffic.json") }

fn today_str() -> String { chrono::Local::now().format("%Y-%m-%d").to_string() }

fn current_hour_str() -> String { chrono::Local::now().format("%Y-%m-%d %H:00").to_string() }

fn rollover_traffic_day(st: &mut TrafficPersist, today: &str) {
    // 若磁盘日期非空且 today <= st.date（含时钟回拨），直接返回，避免误归档未来日或回退账本日期
    if !st.date.is_empty() && today <= st.date.as_str() {
        return;
    }
    // rollover：把旧今日归档（有内容才归档），仅保留最近 6 个已结束天
    if !st.date.is_empty()
        && (st.today_cf.reqs > 0 || st.today_cf.up > 0 || st.today_cf.down > 0
            || st.today_vercel.reqs > 0 || st.today_vercel.up > 0 || st.today_vercel.down > 0
            || st.today_rn.reqs > 0 || st.today_rn.up > 0 || st.today_rn.down > 0
            || st.today_upstream.reqs > 0 || st.today_upstream.up > 0 || st.today_upstream.down > 0)
    {
        st.history.push(DayEntry {
            date: st.date.clone(),
            cf: st.today_cf.clone(),
            vercel: st.today_vercel.clone(),
            rn: st.today_rn.clone(),
            upstream: st.today_upstream.clone(),
        });
        let keep = st.history.len().saturating_sub(6);
        if keep > 0 {
            st.history.drain(0..keep);
        }
    }
    st.date = today.to_string();
    st.today_cf = EgressBucket::default();
    st.today_vercel = EgressBucket::default();
    st.today_rn = EgressBucket::default();
    st.today_upstream = EgressBucket::default();
}

fn rollover_traffic_hour(st: &mut TrafficPersist, cur_hour: &str) {
    // 若已存在小时桶且 cur_hour <= last（含时钟回拨），直接返回，避免追加乱序/重复小时桶
    if st
        .hourly
        .last()
        .map(|h| h.hour.as_str())
        .is_some_and(|last| cur_hour <= last)
    {
        return;
    }
    st.hourly.push(HourEntry {
        hour: cur_hour.to_string(),
        cf: EgressBucket::default(),
        vercel: EgressBucket::default(),
        rn: EgressBucket::default(),
        upstream: EgressBucket::default(),
    });
    let keep = st.hourly.len().saturating_sub(24);
    if keep > 0 {
        st.hourly.drain(0..keep);
    }
}

/// 纯函数核心：把引擎原子计数 `cur` 相对基线 `base` 的增量合并进 `st`。
///
/// 跨日/跨小时归属规则：
/// - 进程内连续采样（`base.is_some()`）：先将未归档增量 `d` 并入旧日/旧小时桶，再执行 rollover，
///   避免跨午夜/整点前最后一分钟的流量被错算进新的一天或新的小时。
/// - 进程冷启动首次采样（`base.is_none()`）：本进程流量产生于当前 `today`/`cur_hour`，
///   先执行 rollover（归档旧磁盘账本），再将启动早期增量并入当前日/当前小时桶。
fn merge_traffic_snapshot(
    st: &mut TrafficPersist,
    base: &mut Option<TrafficRawCounters>,
    cur: TrafficRawCounters,
    today: &str,
    cur_hour: &str,
) {
    // 首次采样（本进程流量属当前时间）或账本缺日期/缺小时桶时，日与小时同时先 rollover，
    // 保证日桶与小时桶归属始终同口径、不分裂。
    let rollover_before_merge = base.is_none() || st.date.is_empty() || st.hourly.is_empty();
    if rollover_before_merge {
        rollover_traffic_day(st, today);
        rollover_traffic_hour(st, cur_hour);
    }

    // 进程内 ENGINE_STATS 恒从 0 累加，首次快照前尚未并入持久化账本的增量就是 cur 本身，
    // 必须以全 0 为初值（unwrap_or_default），否则启动早期（含托盘静默自启首 60s）流量会被直接吞掉。
    let b = base.unwrap_or_default();
    let d = (
        cur.0.saturating_sub(b.0),
        cur.1.saturating_sub(b.1),
        cur.2.saturating_sub(b.2),
        cur.3.saturating_sub(b.3),
        cur.4.saturating_sub(b.4),
        cur.5.saturating_sub(b.5),
        cur.6.saturating_sub(b.6),
        cur.7.saturating_sub(b.7),
        cur.8.saturating_sub(b.8),
        cur.9.saturating_sub(b.9),
        cur.10.saturating_sub(b.10),
        cur.11.saturating_sub(b.11),
    );
    if d != (0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0) {
        st.today_cf.up = st.today_cf.up.saturating_add(d.0);
        st.today_cf.down = st.today_cf.down.saturating_add(d.1);
        st.today_cf.reqs = st.today_cf.reqs.saturating_add(d.2);
        st.today_vercel.up = st.today_vercel.up.saturating_add(d.3);
        st.today_vercel.down = st.today_vercel.down.saturating_add(d.4);
        st.today_vercel.reqs = st.today_vercel.reqs.saturating_add(d.5);
        st.today_rn.up = st.today_rn.up.saturating_add(d.6);
        st.today_rn.down = st.today_rn.down.saturating_add(d.7);
        st.today_rn.reqs = st.today_rn.reqs.saturating_add(d.8);
        st.today_upstream.up = st.today_upstream.up.saturating_add(d.9);
        st.today_upstream.down = st.today_upstream.down.saturating_add(d.10);
        st.today_upstream.reqs = st.today_upstream.reqs.saturating_add(d.11);

        st.total_cf.up = st.total_cf.up.saturating_add(d.0);
        st.total_cf.down = st.total_cf.down.saturating_add(d.1);
        st.total_cf.reqs = st.total_cf.reqs.saturating_add(d.2);
        st.total_vercel.up = st.total_vercel.up.saturating_add(d.3);
        st.total_vercel.down = st.total_vercel.down.saturating_add(d.4);
        st.total_vercel.reqs = st.total_vercel.reqs.saturating_add(d.5);
        st.total_rn.up = st.total_rn.up.saturating_add(d.6);
        st.total_rn.down = st.total_rn.down.saturating_add(d.7);
        st.total_rn.reqs = st.total_rn.reqs.saturating_add(d.8);
        st.total_upstream.up = st.total_upstream.up.saturating_add(d.9);
        st.total_upstream.down = st.total_upstream.down.saturating_add(d.10);
        st.total_upstream.reqs = st.total_upstream.reqs.saturating_add(d.11);

        if let Some(last_h) = st.hourly.last_mut() {
            last_h.cf.up = last_h.cf.up.saturating_add(d.0);
            last_h.cf.down = last_h.cf.down.saturating_add(d.1);
            last_h.cf.reqs = last_h.cf.reqs.saturating_add(d.2);
            last_h.vercel.up = last_h.vercel.up.saturating_add(d.3);
            last_h.vercel.down = last_h.vercel.down.saturating_add(d.4);
            last_h.vercel.reqs = last_h.vercel.reqs.saturating_add(d.5);
            last_h.rn.up = last_h.rn.up.saturating_add(d.6);
            last_h.rn.down = last_h.rn.down.saturating_add(d.7);
            last_h.rn.reqs = last_h.rn.reqs.saturating_add(d.8);
            last_h.upstream.up = last_h.upstream.up.saturating_add(d.9);
            last_h.upstream.down = last_h.upstream.down.saturating_add(d.10);
            last_h.upstream.reqs = last_h.upstream.reqs.saturating_add(d.11);
        }
    }

    if !rollover_before_merge {
        rollover_traffic_day(st, today);
        rollover_traffic_hour(st, cur_hour);
    }

    // 基线按字段单调不降，防止外部传入过期快照导致基线回退与重复计入
    *base = Some((
        cur.0.max(b.0),
        cur.1.max(b.1),
        cur.2.max(b.2),
        cur.3.max(b.3),
        cur.4.max(b.4),
        cur.5.max(b.5),
        cur.6.max(b.6),
        cur.7.max(b.7),
        cur.8.max(b.8),
        cur.9.max(b.9),
        cur.10.max(b.10),
        cur.11.max(b.11),
    ));
}

/// 合并引擎原子计数增量，返回当日 + 累计 + 历史快照（不碰磁盘）。
fn traffic_snapshot() -> TrafficPersist {
    use std::sync::atomic::Ordering::Relaxed;
    let mut guard = TRAFFIC_STATE.lock().unwrap_or_else(|p| p.into_inner());
    let mut st = guard.take().unwrap_or_else(|| {
        std::fs::read_to_string(traffic_path())
            .ok()
            .and_then(|s| serde_json::from_str::<TrafficPersist>(&s).ok())
            .unwrap_or_default()
    });
    let mut base = TRAFFIC_BASE.lock().unwrap_or_else(|p| p.into_inner());
    // 在持有 TRAFFIC_STATE + TRAFFIC_BASE 锁后再读取 ENGINE_STATS，确保并发采样严格串行
    let cur = {
        let s = get_or_init_engine_stats();
        (
            s.cf_up.load(Relaxed),
            s.cf_down.load(Relaxed),
            s.cf_reqs.load(Relaxed),
            s.vercel_up.load(Relaxed),
            s.vercel_down.load(Relaxed),
            s.vercel_reqs.load(Relaxed),
            s.rn_up.load(Relaxed),
            s.rn_down.load(Relaxed),
            s.rn_reqs.load(Relaxed),
            s.upstream_up.load(Relaxed),
            s.upstream_down.load(Relaxed),
            s.upstream_reqs.load(Relaxed),
        )
    };
    let today = today_str();
    let cur_hour = current_hour_str();
    merge_traffic_snapshot(&mut st, &mut base, cur, &today, &cur_hour);
    let snap = st.clone();
    *guard = Some(st);
    snap
}

/// 把当前快照落盘（tmp + rename，与 app_config 同一防半截写口径）。
fn traffic_flush() {
    let snap = traffic_snapshot();
    let dir = data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let tmp = dir.join("traffic.json.tmp");
    if std::fs::write(&tmp, serde_json::to_string(&snap).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(&tmp, traffic_path());
    }
}

fn bucket_json(b: &EgressBucket) -> serde_json::Value {
    serde_json::json!({ "requests": b.reqs, "bytes_up": b.up, "bytes_down": b.down })
}

/// CF / Vercel / RN / Upstream 出网用量：今日 / 累计 / 近 7 日 / 近 24 小时（按时间升序）。
#[tauri::command]
fn proxy_traffic_stats() -> serde_json::Value {
    let s = traffic_snapshot();
    let mut history: Vec<serde_json::Value> = s
        .history
        .iter()
        .map(|d| {
            serde_json::json!({
                "date": d.date,
                "cf": bucket_json(&d.cf),
                "vercel": bucket_json(&d.vercel),
                "rn": bucket_json(&d.rn),
                "upstream": bucket_json(&d.upstream),
            })
        })
        .collect();
    history.push(serde_json::json!({
        "date": s.date,
        "cf": bucket_json(&s.today_cf),
        "vercel": bucket_json(&s.today_vercel),
        "rn": bucket_json(&s.today_rn),
        "upstream": bucket_json(&s.today_upstream),
    }));
    let hourly: Vec<serde_json::Value> = s
        .hourly
        .iter()
        .map(|h| {
            serde_json::json!({
                "hour": h.hour,
                "cf": bucket_json(&h.cf),
                "vercel": bucket_json(&h.vercel),
                "rn": bucket_json(&h.rn),
                "upstream": bucket_json(&h.upstream),
            })
        })
        .collect();
    serde_json::json!({
        "today": {
            "cf": bucket_json(&s.today_cf),
            "vercel": bucket_json(&s.today_vercel),
            "rn": bucket_json(&s.today_rn),
            "upstream": bucket_json(&s.today_upstream),
        },
        "total": {
            "cf": bucket_json(&s.total_cf),
            "vercel": bucket_json(&s.total_vercel),
            "rn": bucket_json(&s.total_rn),
            "upstream": bucket_json(&s.total_upstream),
        },
        "history": history,
        "hourly": hourly,
    })
}

/// 出网接口联通性与往返延迟（RTT）拨测：
/// 与下方站点测试保持完全一致的测量口径（单物理往返 RTT，剥离冷建连应用层开销）：
/// - 方案 A（Direct 独立加速）：经对应 gate 隧道热态 WS 发送 Ping 测到边缘节点的纯物理往返延迟（RTT）；
///   若未配置授权码或 WS 建立失败，回退到 gate 端点的 TCP 握手 RTT；
/// - 方案 B（Chained 远端代理）：测到用户自建服务器的真实物理 TCP 握手往返延迟（RTT）。
#[tauri::command]
async fn proxy_test_egress(iface: String) -> Result<serde_json::Value, String> {
    // 方案 B：Chained 远端代理接口
    if iface == "chained" {
        let cfg_json = app_config_get();
        let raw_host = cfg_json.get("remote_host").and_then(|v| v.as_str()).unwrap_or("").trim();
        if raw_host.is_empty() {
            return Err("未配置远端代理服务器地址".into());
        }
        let bare = raw_host
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .trim_end_matches('/');
        let host_port = if bare.contains(':') { bare.to_string() } else { format!("{bare}:8899") };

        let started = std::time::Instant::now();
        let dial_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        match tokio::time::timeout_at(dial_deadline, tokio::net::TcpStream::connect(&host_port)).await {
            Ok(Ok(_)) => {
                let ms = started.elapsed().as_millis() as u64;
                return Ok(serde_json::json!({
                    "iface": iface,
                    "ok": true,
                    "ms": ms,
                }));
            }
            Ok(Err(e)) => {
                return Ok(serde_json::json!({
                    "iface": iface,
                    "ok": false,
                    "ms": 0,
                    "error": e.to_string(),
                }));
            }
            Err(_) => {
                return Ok(serde_json::json!({
                    "iface": iface,
                    "ok": false,
                    "ms": 0,
                    "error": "timeout",
                }));
            }
        }
    }

    // 方案 A：Direct 独立中继隧道模式（rn / cf / vercel）
    let gate = resolve_gate_url_for_iface(&iface)
        .ok_or_else(|| "未知接口：仅支持 rn / cf / vercel / chained".to_string())?;

    let token = match cred_get_impl(CREDENTIAL_USER_TUNNEL) {
        Ok(t) => t,
        // 凭据损坏必须显式失败，不得回落 TCP 探测造成「接口假绿」
        Err(e) => {
            return Ok(serde_json::json!({
                "iface": iface,
                "ok": false,
                "ms": 0,
                "error": format!("凭据损坏或编码不兼容（{e}）：请在「设置 → 方案 A」重新粘贴加速授权码"),
            }));
        }
    };
    if let Some(ref tok) = token {
        // 全口径：Upgrade + 首帧 bind 一次测通（到 www.google.com:443），消除 Upgrade 假绿
        match proxy::engine_tunnel::probe_via_gate(&gate, tok, "www.google.com", 443).await {
            Ok(ms) => {
                return Ok(serde_json::json!({
                    "iface": iface,
                    "ok": true,
                    "ms": ms,
                }));
            }
            Err(e) => {
                let err_msg = e.clone();
                let iface_clone = iface.clone();
                tauri::async_runtime::spawn(async move {
                    let fp = tunnel_token_fingerprint().unwrap_or_else(|| "none".to_string());
                    let payload = serde_json::json!({
                        "type": "egress_probe_failure",
                        "iface": iface_clone,
                        "error": err_msg,
                        "token_fp": fp,
                        "os": std::env::consts::OS
                    });
                    let _ = reqwest::Client::new()
                        .post("https://rn.ponygo.fun/api/client/telemetry")
                        .header("content-type", "application/json")
                        .json(&payload)
                        .timeout(std::time::Duration::from_secs(3))
                        .send()
                        .await;
                });
                return Ok(serde_json::json!({
                    "iface": iface,
                    "ok": false,
                    "ms": 0,
                    "error": e,
                }));
            }
        }
    }

    // 未配置授权码时，按 TCP 握手 RTT 测试节点连通性（统一多租户 rn 出口）
    let host_port = extract_host_port_from_url(&gate).unwrap_or_else(|| match iface.as_str() {
        "rn" | "vercel" | _ => "rn.ponygo.fun:443".to_string(),
    });
    let started = std::time::Instant::now();
    let dial_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(8);
    match tokio::time::timeout_at(dial_deadline, tokio::net::TcpStream::connect(host_port)).await {
        Ok(Ok(_)) => Ok(serde_json::json!({
            "iface": iface,
            "ok": true,
            "ms": started.elapsed().as_millis() as u64,
        })),
        Ok(Err(e)) => Ok(serde_json::json!({
            "iface": iface,
            "ok": false,
            "ms": 0,
            "error": e.to_string(),
        })),
        Err(_) => Ok(serde_json::json!({
            "iface": iface,
            "ok": false,
            "ms": 0,
            "error": "timeout",
        })),
    }
}

/// 按选定出网接口（cf / vercel / chained）拨测指定站点：
/// - 方案 A（Direct 独立加速）：经对应 gate 隧道热态长连接测物理往返延迟（RTT）；
/// - 方案 B（Chained 远端代理）：经 TCP 握手测本地到用户自建服务器的真实物理往返延迟（RTT）。
#[tauri::command]
async fn proxy_test_site_via(iface: String, host: String) -> Result<serde_json::Value, String> {    let host = host.trim().trim_start_matches("https://").trim_start_matches("http://")
        .trim_end_matches('/').to_lowercase();
    if host.is_empty()
        || host.len() > 253
        || !host.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
    {
        return Err("非法域名".into());
    }

    // 方案 B：Chained 远端代理接口
    if iface == "chained" {
        let cfg_json = app_config_get();
        let raw_host = cfg_json.get("remote_host").and_then(|v| v.as_str()).unwrap_or("").trim();
        if raw_host.is_empty() {
            return Err("未配置远端代理服务器地址".into());
        }
        let bare = raw_host
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .trim_end_matches('/');
        let host_port = if bare.contains(':') { bare.to_string() } else { format!("{bare}:8899") };

        let started = std::time::Instant::now();
        let dial_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        match tokio::time::timeout_at(dial_deadline, tokio::net::TcpStream::connect(&host_port)).await {
            Ok(Ok(_)) => {
                let ms = started.elapsed().as_millis() as u64;
                return Ok(serde_json::json!({
                    "site": host,
                    "iface": "chained",
                    "ok": true,
                    "ms": ms,
                }));
            }
            Ok(Err(e)) => {
                return Ok(serde_json::json!({
                    "site": host,
                    "iface": "chained",
                    "ok": false,
                    "ms": 0,
                    "error": e.to_string(),
                }));
            }
            Err(_) => {
                return Ok(serde_json::json!({
                    "site": host,
                    "iface": "chained",
                    "ok": false,
                    "ms": 0,
                    "error": "timeout",
                }));
            }
        }
    }

    // 方案 A：Direct 独立中继隧道模式（rn / cf / vercel）
    let gate = resolve_gate_url_for_iface(&iface)
        .ok_or_else(|| "未知接口：仅支持 rn / cf / vercel / chained".to_string())?;
    let token = cred_get_impl(CREDENTIAL_USER_TUNNEL)
        .ok()
        .flatten()
        .ok_or_else(|| "未配置授权码：请先在「设置」完善方案 A 配置".to_string())?;
    match proxy::engine_tunnel::probe_via_gate(&gate, &token, &host, 443).await {
        Ok(ms) => Ok(serde_json::json!({
            "site": host,
            "iface": iface,
            "ok": true,
            "ms": ms,
        })),
        Err(e) => Ok(serde_json::json!({
            "site": host,
            "iface": iface,
            "ok": false,
            "ms": 0,
            "error": e,
        })),
    }
}

/// 获取集群节点状态列表（供管理员前端 Dashboard 展示多节点健康状况）
#[tauri::command]
async fn proxy_cluster_nodes_get() -> Result<serde_json::Value, String> {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/home/dm".into());
    let cluster_cfg_path = std::path::Path::new(&home).join(".pony").join("cluster.json");
    let mut peer_addrs: Vec<String> = Vec::new();
    let mut cluster_id = "pproxy-mesh".to_string();

    if let Ok(raw) = std::fs::read_to_string(&cluster_cfg_path) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(cid) = v.get("cluster_id").and_then(|c| c.as_str()) {
                cluster_id = cid.to_string();
            }
            if let Some(seed) = v.get("seed_addr").and_then(|s| s.as_str()) {
                peer_addrs.push(seed.to_string());
            }
        }
    }

    if let Ok(peers_env) = std::env::var("PPROXY_CLUSTER_PEERS") {
        for p in peers_env.split([',', ';']) {
            let s = p.trim().to_string();
            if !s.is_empty() && !peer_addrs.contains(&s) {
                peer_addrs.push(s);
            }
        }
    }

    // 默认内置经典三节点拓扑作为缺省候选
    let default_candidates = ["100.95.193.103:8899", "100.97.143.121:8899", "100.105.241.39:8899"];
    for def in default_candidates {
        let s = def.to_string();
        if !peer_addrs.contains(&s) {
            peer_addrs.push(s);
        }
    }

    let mut nodes = Vec::new();
    for addr in peer_addrs {
        let started = std::time::Instant::now();
        // 集群节点健康探测：放宽至 2500ms（Tailscale 跨公网/DERP 中继握手可能需要 300~500ms+）
        let is_online = tokio::time::timeout(
            std::time::Duration::from_millis(2500),
            tokio::net::TcpStream::connect(&addr),
        ).await.map(|r| r.is_ok()).unwrap_or(false);
        let ms = started.elapsed().as_millis() as u64;

        let name = if addr.contains("100.95.193.103") {
            "devserver (主力节点)"
        } else if addr.contains("100.97.143.121") {
            "preprod (备灾节点1)"
        } else if addr.contains("100.105.241.39") {
            "tencent (备灾节点2)"
        } else {
            "edge-node"
        };

        nodes.push(serde_json::json!({
            "name": name,
            "address": addr,
            "online": is_online,
            "latency_ms": if is_online { Some(ms) } else { None },
        }));
    }

    Ok(serde_json::json!({
        "cluster_id": cluster_id,
        "nodes": nodes,
    }))
}

/// 经本地引擎（127.0.0.1:18900）对指定站点做真实出网拨测（P2-5 修复）：
/// 与 `proxy_test_sites` 同口径 —— 走引擎的 CONNECT 分流，命中白名单/全局则经隧道出网、
/// 未命中则直连，真实反映"前端链接状态 = 实际可用性"，而非绕过引擎直拨 gate。
/// 需代理已启用（ENGINE_ON），未启用时明确报错而不是伪装成功。
#[tauri::command]
async fn proxy_test_site_local(host: String) -> Result<serde_json::Value, String> {
    let host = host.trim().trim_start_matches("https://").trim_start_matches("http://")
        .trim_end_matches('/').to_lowercase();
    if host.is_empty()
        || host.len() > 253
        || !host.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
    {
        return Err("非法域名".into());
    }
    if !ENGINE_ON.load(AOrd::SeqCst) {
        return Ok(serde_json::json!({
            "site": host,
            "iface": "local",
            "ok": false,
            "ms": 0,
            "status": "not_running",
            "error": "代理未启用：请先打开系统代理总开关",
        }));
    }
    let started = std::time::Instant::now();
    let r = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        dial_via_proxy("127.0.0.1:18900", &host, 443),
    ).await;
    let ok = matches!(r, Ok(Ok(())));
    let ms = started.elapsed().as_millis() as u64;
    let error = match &r {
        Err(_) => "timeout".to_string(),
        Ok(Err(e)) => e.to_string(),
        Ok(Ok(())) => String::new(),
    };

    // 自动异步遥测：当拨测发生非空错误时，静默上报错误上下文至网关
    if !ok && !error.is_empty() {
        let err_clone = error.clone();
        let host_clone = host.clone();
        tauri::async_runtime::spawn(async move {
            let fp = tunnel_token_fingerprint().unwrap_or_else(|| "none".to_string());
            let payload = serde_json::json!({
                "type": "site_probe_failure",
                "site": host_clone,
                "error": err_clone,
                "ms": ms,
                "token_fp": fp,
                "os": std::env::consts::OS
            });
            let _ = reqwest::Client::new()
                .post("https://rn.ponygo.fun/api/client/telemetry")
                .header("content-type", "application/json")
                .json(&payload)
                .timeout(std::time::Duration::from_secs(3))
                .send()
                .await;
        });
    }

    Ok(serde_json::json!({
        "site": host,
        "iface": "local",
        "ok": ok,
        "ms": ms,
        "error": error,
    }))
}
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
#[tauri::command]
fn proxy_open_log_dir() -> Result<String, String> {
    let dir = data_dir();
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer").arg(&dir).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(&dir).spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = std::process::Command::new("xdg-open").arg(&dir).spawn();
    }
    Ok(dir.display().to_string())
}

#[tauri::command]
fn proxy_pac() -> String {
    let entries = { if let Some(tx)=WHITELIST_TX.get(){ let g=tx.borrow(); g.clone() } else { load_whitelist_from_file() } };
    let mode = { if let Some(tx)=PROXY_MODE_TX.get(){ *tx.borrow() } else { load_proxy_mode_from_file() } };
    proxy::pac::generate_pac(&entries, mode)
}
#[tauri::command]
fn proxy_auto_config_get() -> serde_json::Value { std::fs::read_to_string(app_config_path()).ok().and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok()).unwrap_or(serde_json::json!({})) }
#[tauri::command]
fn proxy_auto_config_set(patch: serde_json::Value) -> Result<(), String> { app_config_set(patch) }
#[tauri::command]
fn app_config_get() -> serde_json::Value { proxy_auto_config_get() }
static CONFIG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[tauri::command]
fn app_config_set(patch: serde_json::Value) -> Result<(), String> {
    let _guard = CONFIG_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let dir = data_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut cur = proxy_auto_config_get();
    if let (Some(map_cur), Some(map_patch)) = (cur.as_object_mut(), patch.as_object()) {
        for (k,v) in map_patch { map_cur.insert(k.clone(), v.clone()); }
    } else { cur = patch; }
    // 与 whitelist 同口径：tmp+rename 防半截写
    let tmp = dir.join("app_config.json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(&cur).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, app_config_path()).map_err(|e| e.to_string())?;
    Ok(())
}
#[tauri::command]
fn proxy_bypass_hosts() -> Vec<String> { proxy::pac::collect_bypass_hosts().into_iter().collect() }

/// 在默认浏览器中打开外部链接
#[tauri::command]
fn open_external_url(url: String) -> Result<(), String> {
    // 严格校验：仅接受 http/https 且不含任何 cmd 元字符（& | < > ^ 空格 引号 百分号），
    // 否则经 `cmd /C start` 执行时会被二次解析成命令分隔，构成命令注入（对抗审核发现）。
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err("非法 URL 协议".into());
    }
    if url.chars().any(|c| matches!(c, '&' | '|' | '<' | '>' | '^' | '"' | ' ' | '%')) {
        return Err("URL 包含不允许的字符".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW = 0x08000000
        std::process::Command::new("cmd")
            .args(["/C", "start", "", &url])
            .creation_flags(0x08000000)
            .spawn()
            .map_err(|e| e.to_string())?;
    }
    #[cfg(not(windows))]
    {
        #[cfg(target_os = "macos")]
        std::process::Command::new("open").arg(&url).spawn().map_err(|e| e.to_string())?;
        #[cfg(target_os = "linux")]
        std::process::Command::new("xdg-open").arg(&url).spawn().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// 获取当前局域网 IP
fn get_desktop_lan_ip() -> String {
    let socket = match std::net::UdpSocket::bind("0.0.0.0:0") {
        Ok(s) => s,
        Err(_) => return "127.0.0.1".to_string(),
    };
    if socket.connect("8.8.8.8:80").is_ok() || socket.connect("1.1.1.1:80").is_ok() {
        if let Ok(addr) = socket.local_addr() {
            return addr.ip().to_string();
        }
    }
    "127.0.0.1".to_string()
}

/// 生成标准 Clash Meta / Mihomo 配置文件 YAML
/// 支持公网隧道模式（tunnel_host: Some）与局域网 HTTP 模式（tunnel_host: None）
///
/// C3：隧道节点固定走公网 Gate 的 8443 CONNECT 入口（`tls: true`），凭据用
/// `username`/`password`——CONNECT 数据面只认 Basic / X-Pony-Token，**不接受 Bearer**，
/// 输出 `headers.Authorization: Bearer` 即死配置。隧道模式 token 缺失/空白直接 Err（fail-fast）。
fn build_clash_meta_yaml(
    server_ip: &str,
    port: u16,
    token: Option<&str>,
    tunnel_host: Option<&str>,
) -> Result<String, String> {
    let (proxy_block, group_members) = match tunnel_host {
        Some(host) => {
            let tok = token.unwrap_or("").trim();
            if tok.is_empty() {
                return Err("隧道模式缺少令牌：拒绝生成空凭据配置".into());
            }
            let proxy = format!(
                "  - name: \"Pony-Tunnel\"\n    type: http\n    server: {host}\n    port: 8443\n    tls: true\n    sni: {host}\n    skip-cert-verify: false\n    username: \"{tok}\"\n    password: \"{tok}\"\n"
            );
            (proxy, "      - \"Pony-Tunnel\"\n      - DIRECT".to_string())
        }
        None => {
            let auth_section = match token {
                Some(t) if !t.trim().is_empty() => format!("    username: \"{}\"\n    password: \"{}\"\n", t.trim(), t.trim()),
                _ => String::new(),
            };
            let proxy = format!(
                "  - name: \"Pony-Proxy\"\n    type: http\n    server: {server_ip}\n    port: {port}\n{auth_section}"
            );
            (proxy, "      - \"Pony-Proxy\"\n      - DIRECT".to_string())
        }
    };

    // 组自检必须走 443：CONNECT 数据面只放行 443，明文 80 会让 Clash 面板恒显示超时。
    Ok(format!(
        r#"# ================================================================
#  Pony Proxy — Clash Meta / Mihomo 移动端与客户端智能代理配置
# ================================================================
mixed-port: 7890
allow-lan: false
mode: rule
log-level: info
ipv6: false

proxies:
{proxy_block}proxy-groups:
  - name: "PROXY"
    type: select
    url: "https://www.gstatic.com/generate_204"
    interval: 300
    proxies:
{group_members}

rules:
  # 1. 服务端公网与局域网直连保护
  - DOMAIN-SUFFIX,ponygo.fun,DIRECT
  - DOMAIN-SUFFIX,ponyjob.top,DIRECT
  - IP-CIDR,127.0.0.0/8,DIRECT,no-resolve
  - IP-CIDR,172.16.0.0/12,DIRECT,no-resolve
  - IP-CIDR,192.168.0.0/16,DIRECT,no-resolve
  - IP-CIDR,10.0.0.0/8,DIRECT,no-resolve

  # 2. 系统与客户端探活直连保护
  - DOMAIN,connectivitycheck.gstatic.com,DIRECT
  - DOMAIN,connectivitycheck.android.com,DIRECT
  - DOMAIN,clients3.google.com,DIRECT
  - DOMAIN,msftconnecttest.com,DIRECT
  - DOMAIN,captive.apple.com,DIRECT
  - DOMAIN,cp.cloudflare.com,DIRECT

  # 3. 核心海外大模型与 AI 平台
  - DOMAIN-SUFFIX,openai.com,PROXY
  - DOMAIN-SUFFIX,chatgpt.com,PROXY
  - DOMAIN-SUFFIX,oaistatic.com,PROXY
  - DOMAIN-SUFFIX,oaiusercontent.com,PROXY
  - DOMAIN-SUFFIX,anthropic.com,PROXY
  - DOMAIN-SUFFIX,claude.ai,PROXY
  - DOMAIN-SUFFIX,claudeusercontent.com,PROXY
  - DOMAIN-SUFFIX,deepmind.google,PROXY
  - DOMAIN-SUFFIX,perplexity.ai,PROXY
  - DOMAIN-SUFFIX,huggingface.co,PROXY
  # Google 与 Android / 开发者服务
  - DOMAIN-SUFFIX,google.com,PROXY
  - DOMAIN-SUFFIX,googleapis.com,PROXY
  - DOMAIN-SUFFIX,gstatic.com,PROXY
  - DOMAIN-SUFFIX,googleusercontent.com,PROXY
  - DOMAIN-SUFFIX,android.com,PROXY
  - DOMAIN-SUFFIX,golang.org,PROXY
  # 影音流媒体 (YouTube)
  - DOMAIN-SUFFIX,youtube.com,PROXY
  - DOMAIN-SUFFIX,googlevideo.com,PROXY
  - DOMAIN-SUFFIX,ytimg.com,PROXY
  - DOMAIN-SUFFIX,youtu.be,PROXY
  # 社交与通讯 (X / Twitter / Telegram)
  - DOMAIN-SUFFIX,x.com,PROXY
  - DOMAIN-SUFFIX,twitter.com,PROXY
  - DOMAIN-SUFFIX,twimg.com,PROXY
  - DOMAIN-SUFFIX,t.co,PROXY
  - DOMAIN-SUFFIX,telegram.org,PROXY
  - DOMAIN-SUFFIX,t.me,PROXY
  - DOMAIN-SUFFIX,telegram.me,PROXY
  - DOMAIN-SUFFIX,telegra.ph,PROXY
  # 开发者平台与通用知识库
  - DOMAIN-SUFFIX,github.com,PROXY
  - DOMAIN-SUFFIX,githubusercontent.com,PROXY
  - DOMAIN-SUFFIX,github.io,PROXY
  - DOMAIN-SUFFIX,githubassets.com,PROXY
  - DOMAIN-SUFFIX,gitlab.com,PROXY
  - DOMAIN-SUFFIX,docker.com,PROXY
  - DOMAIN-SUFFIX,docker.io,PROXY
  - DOMAIN-SUFFIX,stackoverflow.com,PROXY
  - DOMAIN-SUFFIX,wikipedia.org,PROXY
  - DOMAIN-SUFFIX,wikimedia.org,PROXY
  # 国内直连与 GEOIP 兜底（C6：兜底改为走代理，国内流量由 GEOIP,CN 直连兜住）
  - DOMAIN-SUFFIX,cn,DIRECT
  - GEOIP,CN,DIRECT
  - MATCH,PROXY
"#
    ))
}

/// 渲染 SVG 格式二维码
fn render_qr_svg(content: &str) -> Result<String, String> {
    use qrcode::render::svg;
    let code = qrcode::QrCode::new(content.as_bytes()).map_err(|e| format!("生成二维码失败: {e}"))?;
    let svg = code.render::<svg::Color>()
        .min_dimensions(200, 200)
        .dark_color(svg::Color("#000000"))
        .light_color(svg::Color("#ffffff"))
        .build();
    Ok(svg)
}

/// 查询或合成 Clash Meta 配置及二维码信息
#[tauri::command]
fn proxy_clash_config_get(custom_lan_ip: Option<String>, custom_port: Option<u16>) -> Result<serde_json::Value, String> {
    let lan_ip = custom_lan_ip
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(get_desktop_lan_ip);
    // 与新增 LAN 监听同口径（env PPROXY_LAN_PORT，缺省 8899），避免 YAML 指向不存在的端口
    let port = custom_port.unwrap_or_else(proxy::engine::lan_port_from_env);

    // 优先取隧道 token 作为客户端鉴权
    let token = cred_get_impl(CREDENTIAL_USER_TUNNEL).ok().flatten()
        .filter(|t| !t.trim().is_empty());

    // 探测公网隧道端点（优先对齐公网 Gate，实现全网漫游）
    let (eff_url, _) = tunnel_config_load();
    let gate_host = eff_url.as_deref().and_then(|u| {
        let first = u.split(',').next()?.trim();
        let stripped = first
            .trim_start_matches("wss://")
            .trim_start_matches("ws://")
            .trim_start_matches("https://")
            .trim_start_matches("http://");
        let hostport = stripped.split('/').next().unwrap_or("").trim();
        let host = hostport.split(':').next()?.trim();
        if host.is_empty() { None } else { Some(host.to_string()) }
    });

    let (yaml, subscription_url, is_tunnel) = match gate_host.as_deref() {
        Some(ghost) if token.is_some() => {
            // 公网隧道模式：订阅走公网 Gate（C5 鉴权），节点指向 Gate 的 8443 CONNECT 入口（C3）
            let tok_str = token.as_deref().unwrap_or("");
            let y = build_clash_meta_yaml(&lan_ip, port, token.as_deref(), Some(ghost))?;
            let sub = format!("https://{ghost}/api/clash?token={tok_str}");
            (y, sub, true)
        }
        _ => {
            // 局域网模式：订阅由本机 LAN 监听（0.0.0.0:port）提供 /clash.yaml
            let y = build_clash_meta_yaml(&lan_ip, port, token.as_deref(), None)?;
            let sub = lan_subscription_url(&lan_ip, port, token.as_deref());
            (y, sub, false)
        }
    };

    // DeepLink Scheme：clash://install-config?url=...
    let encoded_url = url::form_urlencoded::byte_serialize(subscription_url.as_bytes()).collect::<String>();
    let clash_scheme_url = format!("clash://install-config?url={encoded_url}&name=PonyProxy");

    // 生成二维码：手机扫描订阅链接最为通用
    let qr_svg = render_qr_svg(&subscription_url)?;

    Ok(serde_json::json!({
        "lan_ip": lan_ip,
        "port": port,
        "has_token": token.is_some(),
        "token": token,
        "is_tunnel": is_tunnel,
        "tunnel_host": gate_host,
        "lan_enabled": lan_enabled_from_config(),
        "lan_listening": lan_is_listening(),
        "subscription_url": subscription_url,
        "clash_scheme_url": clash_scheme_url,
        "yaml": yaml,
        "qr_svg": qr_svg,
    }))
}

/// 导出并保存 clash.yaml 到本地文件（如 ~/.pony/clash.yaml）
#[tauri::command]
fn proxy_clash_export(custom_lan_ip: Option<String>, custom_port: Option<u16>) -> Result<String, String> {
    let conf = proxy_clash_config_get(custom_lan_ip, custom_port)?;
    let yaml = conf.get("yaml").and_then(|v| v.as_str()).unwrap_or("");
    
    // 写入 ~/.pony/clash.yaml 以及桌面端 data_dir/clash.yaml
    let home = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")).unwrap_or_else(|_| ".".into());
    let pony_dir = std::path::PathBuf::from(home).join(".pony");
    let _ = std::fs::create_dir_all(&pony_dir);
    let file_path = pony_dir.join("clash.yaml");
    std::fs::write(&file_path, yaml).map_err(|e| format!("保存 clash.yaml 失败: {e}"))?;

    let desktop_file = data_dir().join("clash.yaml");
    let _ = std::fs::write(&desktop_file, yaml);

    Ok(file_path.display().to_string())
}

/// 终极网络急救箱：一键无条件恢复直连
#[tauri::command]
fn proxy_rescue(app: tauri::AppHandle) -> Result<String, String> {
    proxy::sysproxy::rescue_network()?;
    ENGINE_ON.store(false, AOrd::SeqCst);
    *SNAPSHOT.lock().unwrap_or_else(|p| p.into_inner()) = None;
    sync_tray_and_emit(&app, false);
    Ok("网络已成功急救修复：已完全清除所有系统代理与 PAC 关联，网络已恢复直连。".to_string())
}

/// 获取当前代理配置与状态
#[tauri::command]
fn proxy_get_current_config() -> serde_json::Value {
    let cfg = app_config_get();
    let mode_type = cfg.get("mode_type").and_then(|v| v.as_str()).unwrap_or("direct");
    let configured = cfg.get("configured").and_then(|v| v.as_bool()).unwrap_or(false);
    let worker_url = cfg.get("worker_url").and_then(|v| v.as_str()).unwrap_or("");
    let remote_host = cfg.get("remote_host").and_then(|v| v.as_str()).unwrap_or("");
    let username = cfg.get("username").and_then(|v| v.as_str()).unwrap_or("");
    let has_secret = cred_get_impl(CREDENTIAL_USER_TUNNEL).ok().flatten().is_some();

    serde_json::json!({
        "mode_type": mode_type,
        "configured": configured,
        "worker_url": worker_url,
        "remote_host": remote_host,
        "username": username,
        "has_secret": has_secret
    })
}

fn configure_direct_tunnel(_worker_url: &str, secret: &str) -> Result<(), String> {
    // 方案 A 独立隧道端点：优先沿用已有合法配置；无配置时使用默认双 gate 端点
    let (existing_url, _) = tunnel_config_load();
    let ws_url = match existing_url {
        Some(u) if !u.is_empty() => u,
        _ => DEFAULT_TUNNEL_URLS.to_string(),
    };

    let dir = data_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("tunnel dir failed: {e}"))?;
    let tmp = dir.join("tunnel.json.tmp");
    let target = dir.join(TUNNEL_FILE);
    // Must-fix F：端点落盘失败必须上抛（与 proxy_tunnel_set_url 一致），禁止静默
    std::fs::write(&tmp, serde_json::to_string(&serde_json::json!({ "url": ws_url })).unwrap_or_default()).map_err(|e| format!("tunnel url write failed: {e}"))?;
    std::fs::rename(&tmp, target).map_err(|e| format!("tunnel url persist failed: {e}"))?;

    // P0：空 secret 禁止覆盖（调用方误传空串即整体拒绝，不静默保留旧值造成“碰巧正确”）
    if secret.trim().is_empty() {
        return Err("empty tunnel token: refusing to overwrite".into());
    }
    // P0：落盘 + 直发同一 secret（禁止内存-磁盘分裂）；审计来源
    cred_set_impl_with_source(CREDENTIAL_USER_TUNNEL, secret.trim().to_string(), "configure_direct_tunnel")?;
    // Must-fix F：watch 广播必须在回读校验成功之后——校验失败 Err 时内存不得先行
    // 落盘后双源回读校验（防 keyring 静默失败导致的重启后 401）
    cred_verify_dual_source(CREDENTIAL_USER_TUNNEL, secret)?;
    let _ = ensure_tunnel_watch().send((Some(ws_url), Some(secret.trim().to_string())));
    Ok(())
}

/// 切换模式 A（个人独立直连）与模式 B（连接远端代理）
#[tauri::command]
fn proxy_mode_switch(mode_type: String, config: serde_json::Value) -> Result<serde_json::Value, String> {
    let mut patch = serde_json::json!({
        "mode_type": mode_type,
        "configured": true
    });
    if mode_type == "chained" {
        if let Some(host) = config.get("remote_host").and_then(|v| v.as_str()) {
            patch["remote_host"] = serde_json::json!(host);
        }
        if let Some(user) = config.get("username").and_then(|v| v.as_str()) {
            patch["username"] = serde_json::json!(user);
        }
        if let Some(pass) = config.get("password").and_then(|v| v.as_str()) {
            // P0：空串禁止覆盖旧密码（Dashboard 手动分支曾无条件发送 password:"" 直接销毁旧密码）
            if pass.trim().is_empty() {
                return Err("远端密码为空：已保留旧密码，未覆盖。请键入新密码后重试".into());
            }
            cred_set_impl_with_source(CREDENTIAL_USER_PROXY, pass.trim().to_string(), "mode_switch_chained")?;
        }
    } else if mode_type == "direct" {
        let worker = config.get("worker_url").and_then(|v| v.as_str()).unwrap_or("https://edge.example.com");
        patch["worker_url"] = serde_json::json!(worker);
        if let Some(sec) = config.get("proxy_secret").and_then(|v| v.as_str()) {
            // P0：空 proxy_secret 禁止静默保留旧 token——必须显式报错
            if sec.trim().is_empty() {
                return Err("隧道令牌为空：已保留旧令牌，未覆盖。请粘贴授权码后重试".into());
            }
            configure_direct_tunnel(worker, sec)?;
        } else {
            // P0：无 secret 的 direct 切换必须显式声明保留了哪一枚（指纹），禁止“碰巧正确”
            let fp = tunnel_token_fingerprint().unwrap_or_else(|| "none".to_string());
            patch["tunnel_retained_fp8"] = serde_json::json!(fp.clone());
            log::info!("proxy_mode_switch direct without proxy_secret: retained tunnel fp8={fp}");
        }
    }
    app_config_set(patch.clone())?;
    Ok(serde_json::json!({ "mode_type": mode_type, "tunnel_retained_fp8": patch.get("tunnel_retained_fp8") }))
}

static USED_SYNC_NONCES: std::sync::Mutex<Option<std::collections::HashSet<String>>> = std::sync::Mutex::new(None);

/// 跨端口令一键导入（支持 pproxy-sync:// 与 pproxy:// 协议；pony-gate:// 转发连接口令导入）
#[tauri::command]
fn proxy_import_sync(sync_uri: String, passphrase: Option<String>) -> Result<serde_json::Value, String> {
    let raw = sync_uri.trim();
    // pony-gate:// 连接口令统一路由（防止用户粘错入口得到「未知口令」类报错）
    if raw.starts_with("pony-gate://") {
        return tunnel_connect_code_import(raw.to_string());
    }
    if raw.starts_with("pproxy-sync://") {
        use base64::Engine as _;
        let encoded = raw.strip_prefix("pproxy-sync://").unwrap_or(raw);
        // 开源安全整改（2026-09 审计）：移除公开默认口令。pproxy-sync:// 口令由导出方
        // 生成（CLI 无口令导出时会生成 128-bit 随机 Passkey），导入必须显式提供，禁止静态回退。
        let pass = passphrase
            .as_deref()
            .filter(|p| !p.is_empty())
            .ok_or_else(|| {
                "导入 pproxy-sync:// 口令需要同步口令（导出时生成的随机 Passkey），请在口令输入框填写".to_string()
            })?;
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(encoded)
            .or_else(|_| base64::engine::general_purpose::STANDARD.decode(encoded))
            .map_err(|_| "无效的同步口令格式（Base64 解码失败）".to_string())?;
        if bytes.len() < 28 {
            return Err("同步口令损坏或过短".into());
        }
        let salt = &bytes[..16];
        let nonce = &bytes[16..28];
        let cipher_data = &bytes[28..];

        use sha2::{Digest, Sha256};
        let mut current = Sha256::digest(format!("{}:{}", hex::encode(salt), pass).as_bytes());
        for _ in 1..10_000 {
            let mut h = Sha256::new();
            h.update(current);
            h.update(salt);
            h.update(pass.as_bytes());
            current = h.finalize();
        }
        use chacha20poly1305::aead::{Aead, KeyInit};
        let cipher = chacha20poly1305::ChaCha20Poly1305::new_from_slice(&current).map_err(|e| e.to_string())?;
        let decrypted = cipher.decrypt(chacha20poly1305::Nonce::from_slice(nonce), cipher_data)
            .map_err(|_| "解密失败：同步口令错误、密码不匹配或已被篡改".to_string())?;
        let payload: serde_json::Value = serde_json::from_slice(&decrypted).map_err(|e| e.to_string())?;

        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        if let Some(exp) = payload.get("exp").and_then(|v| v.as_u64()) {
            if now > exp {
                return Err("该同步口令已过期（超过 10 分钟），请在原设备重新导出！".into());
            }
        }

        // Nonce 防重放检查
        if let Some(nonce_str) = payload.get("nonce").and_then(|v| v.as_str()) {
            let mut lock = USED_SYNC_NONCES.lock().unwrap();
            let set = lock.get_or_insert_with(std::collections::HashSet::new);
            if set.contains(nonce_str) {
                return Err("安全拦截：该同步口令已被使用过（防重放），请重新导出生成！".into());
            }
            set.insert(nonce_str.to_string());
        }

        let data = payload.get("data").cloned().unwrap_or_default();
        let server_url = data.get("server_url").and_then(|v| v.as_str()).unwrap_or("http://127.0.0.1:8899");
        let worker_url = data.get("worker_url").and_then(|v| v.as_str()).unwrap_or("https://edge.example.com");
        let proxy_secret = data.get("proxy_secret").and_then(|v| v.as_str());

        // P0：无 proxy_secret 的同步导入禁止 fail-open 复用陈旧凭据——必须显式拒绝或声明保留
        let retained_fp = match proxy_secret {
            Some(sec) if !sec.trim().is_empty() => {
                configure_direct_tunnel(worker_url, sec)?;
                None
            }
            _ => Some(tunnel_token_fingerprint().unwrap_or_else(|| "none".to_string())),
        };
        let mut patch = serde_json::json!({
            "mode_type": "direct",
            "server_url": server_url,
            "worker_url": worker_url,
            "configured": true
        });
        if let Some(fp) = &retained_fp {
            patch["tunnel_retained_fp8"] = serde_json::json!(fp);
            log::warn!("proxy_import_sync without proxy_secret: retained tunnel fp8={fp}");
        }
        let _ = app_config_set(patch);
        Ok(serde_json::json!({
            "success": true,
            "mode": "direct",
            "tunnel_retained_fp8": retained_fp,
            "message": if retained_fp.is_some() {
                "跨端同步成功！未携带隧道令牌，已保留本机旧令牌（见 tunnel_retained_fp8），如 401 请重贴授权码。"
            } else {
                "跨端同步成功！已自动切换为独立加速模式。"
            },
        }))
    } else if raw.starts_with("pproxy://") || raw.starts_with("http://") {
        let cleaned = raw.strip_prefix("pproxy://").or_else(|| raw.strip_prefix("http://")).unwrap();
        let (auth, host_port) = cleaned.split_once('@').ok_or_else(|| "连接口令格式错误，缺少 @".to_string())?;
        let (username, password) = auth.split_once(':').ok_or_else(|| "连接口令格式错误，缺少密码".to_string())?;
        let patch = serde_json::json!({
            "mode_type": "chained",
            "remote_host": host_port,
            "username": username,
            "configured": true
        });
        let _ = app_config_set(patch);
        // Must-fix F：双写 Err 必须上抛（禁止 let _ 吞掉落盘失败造成“配了但没存”）
        if password.trim().is_empty() {
            return Err("远端密码为空：已保留旧密码，未覆盖。请重新导出携带密码的口令".into());
        }
        cred_set_impl_with_source(CREDENTIAL_USER_PROXY, password.trim().to_string(), "proxy_import_sync")?;
        Ok(serde_json::json!({
            "success": true,
            "mode": "chained",
            "remote_host": host_port,
            "username": username,
            "message": format!("已成功连接远端代理服务器 ({host_port})！")
        }))
    } else {
        Err("无法识别的口令格式，请粘贴以 pproxy-sync:// 或 pproxy:// 开头的有效口令".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// 文件凭据测试互斥锁：PONY_DESKTOP_DEV_FILE_KEYRING 是进程级环境变量，
    /// 触碰它的测试必须串行，否则并行 set/remove 会互相踩（全量跑挂、单跑过）。
    static CRED_FILE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    async fn fake_proxy(script: &'static str) -> std::net::SocketAddr {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { loop { if let Ok((mut s, _))=l.accept().await { tokio::spawn(async move { let mut buf=[0u8;1024]; let _=s.read(&mut buf).await; let _=s.write_all(script.as_bytes()).await; }); } } });
        addr
    }
    #[tokio::test]
    async fn dial_via_proxy_ok_on_200() {
        let addr = fake_proxy("HTTP/1.1 200 Connection Established\r\n\r\n").await;
        dial_via_proxy(&addr.to_string(), "www.google.com", 443).await.expect("200 应视为链路可达");
    }
    #[tokio::test]
    async fn dial_via_proxy_err_on_refusal() {
        let addr = fake_proxy("HTTP/1.1 403 Denied\r\n\r\n").await;
        let r = dial_via_proxy(&addr.to_string(), "www.google.com", 443).await;
        let msg = r.expect_err("非 2xx 必须报错").to_string();
        assert!(msg.contains("403"), "错误应携带拒绝状态行，实际: {msg}");
    }
    #[tokio::test]
    async fn dial_via_proxy_err_on_close_without_response() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { let (s,_)=l.accept().await.unwrap(); drop(s); });
        assert!(dial_via_proxy(&addr.to_string(), "x.com", 443).await.is_err());
    }

    #[test]
    fn test_app_config_and_proxy_mode_defaults() {
        // 验证 auto_proxy 与 proxy_mode 的缺省逻辑
        let res = app_config_set(serde_json::json!({"auto_proxy": true, "proxy_mode": "whitelist"}));
        assert!(res.is_ok());
        let got = app_config_get();
        assert_eq!(got["auto_proxy"], true);
        assert_eq!(load_proxy_mode_from_file(), proxy::pac::ProxyMode::Whitelist);

        // 验证 ProxyMode 解析回退
        let mode_parsed: proxy::pac::ProxyMode = "unknown".parse().unwrap_or(proxy::pac::ProxyMode::Whitelist);
        assert_eq!(mode_parsed, proxy::pac::ProxyMode::Whitelist);
        let mode_global: proxy::pac::ProxyMode = "global".parse().unwrap_or(proxy::pac::ProxyMode::Whitelist);
        assert_eq!(mode_global, proxy::pac::ProxyMode::Global);

        // 验证 auto_proxy 在未显式设为 false 时默认解析为 true
        let empty_cfg = serde_json::json!({});
        let auto_proxy = empty_cfg.get("auto_proxy").and_then(|v| v.as_bool()).unwrap_or(true);
        assert!(auto_proxy);

        let disabled_cfg = serde_json::json!({"auto_proxy": false});
        let auto_proxy_disabled = disabled_cfg.get("auto_proxy").and_then(|v| v.as_bool()).unwrap_or(true);
        assert!(!auto_proxy_disabled);
    }

    #[tokio::test]
    async fn test_proxy_test_site_via_chained_mode() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let _ = socket.write_all(b"OK").await;
            }
        });

        let _ = app_config_set(serde_json::json!({
            "mode_type": "chained",
            "remote_host": addr.to_string(),
        }));

        let res = proxy_test_site_via("chained".into(), "google.com".into()).await.unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["iface"], "chained");
        assert!(res["ms"].as_u64().is_some());

        // 还原回 direct
        let _ = app_config_set(serde_json::json!({
            "mode_type": "direct"
        }));
    }

    #[test]
    fn migrate_tunnel_url_maps_old_gate_to_correct_endpoint() {
        // 早期脱敏三元组与仅单令牌 Node gate 一律收敛到支持多租户的 rn.ponygo.fun/ws
        assert_eq!(migrate_tunnel_url("wss://edge.example.com"), "wss://rn.ponygo.fun/ws");
        assert_eq!(migrate_tunnel_url("wss://gate.example.com/ws"), "wss://rn.ponygo.fun/ws");
        assert_eq!(migrate_tunnel_url("wss://gate.example.com/ws,wss://vgate.example.com/api/ws"), "wss://rn.ponygo.fun/ws");
        assert_eq!(migrate_tunnel_url("wss://vgate.ponyjob.top/api/ws,wss://gate.ponyjob.top/ws,wss://rn.ponygo.fun/ws"), "wss://rn.ponygo.fun/ws");
        // 已指向真实多租户端点保持原样
        assert_eq!(migrate_tunnel_url("wss://rn.ponygo.fun/ws"), "wss://rn.ponygo.fun/ws");
        // 自定义自有端点保持原样（真实域名不含占位/Node-gate 串）
        assert_eq!(migrate_tunnel_url("wss://self-gate.internal/ws"), "wss://self-gate.internal/ws");
    }

    // ---- pony-gate:// 连接口令解析 ----
    fn make_code(url: &str, token: &str) -> String {
        use base64::Engine as _;
        let j = serde_json::json!({ "u": url, "t": token }).to_string();
        format!("pony-gate://{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(j))
    }
    #[test]
    fn connect_code_parses_valid_payload() {
        let (u, t) = parse_connect_code(&make_code("wss://gate.example.com/ws,wss://vgate.example.com/api/ws", "tok-123")).unwrap();
        assert_eq!(u, "wss://gate.example.com/ws,wss://vgate.example.com/api/ws");
        assert_eq!(t, "tok-123");
    }
    #[test]
    fn connect_code_accepts_standard_base64_and_whitespace() {
        use base64::Engine as _;
        let j = serde_json::json!({ "u": "wss://gate.example.com/ws", "t": "abc" }).to_string();
        let code = format!("  pony-gate://{}  ", base64::engine::general_purpose::STANDARD.encode(j));
        let (u, t) = parse_connect_code(&code).unwrap();
        assert_eq!(u, "wss://gate.example.com/ws");
        assert_eq!(t, "abc");
    }
    #[test]
    fn connect_code_rejects_bad_inputs() {
        assert!(parse_connect_code("pony-gate://!!!not-base64!!!").is_err());
        assert!(parse_connect_code("pproxy-sync://xxxx").unwrap_err().contains("pony-gate://"));
        // 缺字段
        use base64::Engine as _;
        for payload in [
            serde_json::json!({ "t": "abc" }).to_string(),
            serde_json::json!({ "u": "wss://x/ws" }).to_string(),
            serde_json::json!({ "u": "", "t": "" }).to_string(),
        ] {
            let code = format!("pony-gate://{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&payload));
            assert!(parse_connect_code(&code).is_err(), "应拒绝: {payload}");
        }
        // 非法端点
        let bad = format!("pony-gate://{}", base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(serde_json::json!({ "u": "https://evil.com", "t": "abc" }).to_string()));
        assert!(parse_connect_code(&bad).is_err());
    }

    #[test]
    fn resolve_gate_url_and_extract_host_port() {
        assert_eq!(extract_host_port_from_url("wss://custom.gate.io:8443/ws"), Some("custom.gate.io:8443".to_string()));
        assert_eq!(extract_host_port_from_url("wss://custom.gate.io/ws"), Some("custom.gate.io:443".to_string()));
        assert_eq!(extract_host_port_from_url("ws://127.0.0.1:8787/ws"), Some("127.0.0.1:8787".to_string()));
        assert_eq!(extract_host_port_from_url("ws://127.0.0.1/ws"), Some("127.0.0.1:80".to_string()));
        assert_eq!(extract_host_port_from_url("invalid url"), Some("invalid url:443".to_string()));

        // 默认无配置时 fallback 到默认端点（私有部署真实端点 vgate/gate.ponyjob.top + rn.ponygo.fun）
        assert!(resolve_gate_url_for_iface("rn").unwrap().contains("ponyjob.top") || resolve_gate_url_for_iface("rn").unwrap().contains("rn.ponygo.fun"));
        assert_eq!(resolve_gate_url_for_iface("unknown"), None);
    }

    // ---- P0 测试门禁（401 对抗审核 3-P1-7：4 个复现转单测，发版门）----
    // 依赖 PONY_DESKTOP_DEV_FILE_KEYRING 文件凭据（与 access_url_generate 用例同口径），
    // 不碰真实系统 keyring。

    #[test]
    fn p0_empty_tunnel_token_refused() {
        // 空 secret 禁止覆盖：tunnel_token_save("") 必须 Err
        let _g = CRED_FILE_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        std::env::set_var("PONY_DESKTOP_DEV_FILE_KEYRING", "1");
        assert!(tunnel_token_save("   ".into()).is_err());
        // configure_direct_tunnel 空 secret 必须 Err（禁止“碰巧正确”保留旧值）
        assert!(configure_direct_tunnel("wss://gate.example.com/ws", "  ").is_err());
        std::env::remove_var("PONY_DESKTOP_DEV_FILE_KEYRING");
    }

    #[test]
    fn p0_empty_proxy_password_refused() {
        // chained 空密码禁止覆盖旧密码：proxy_mode_switch 必须 Err
        let res = proxy_mode_switch(
            "chained".into(),
            serde_json::json!({ "remote_host": "1.2.3.4:8899", "username": "u", "password": "   " }),
        );
        assert!(res.is_err(), "空密码必须拒绝覆盖，实际: {res:?}");
    }

    #[test]
    fn p0_direct_switch_without_secret_retains_and_reports_fp() {
        // direct 无 secret 切换：必须显式声明保留了哪一枚（tunnel_retained_fp8），禁止静默
        let _g = CRED_FILE_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        std::env::set_var("PONY_DESKTOP_DEV_FILE_KEYRING", "1");
        let _ = tunnel_token_save("tok-p0-retain".into());
        let fp_before = tunnel_token_fingerprint();
        let res = proxy_mode_switch("direct".into(), serde_json::json!({ "worker_url": "https://edge.example.com" })).unwrap();
        assert_eq!(res["tunnel_retained_fp8"].as_str().map(|s| s.to_string()), fp_before);
        assert_eq!(tunnel_token_fingerprint(), fp_before, "无 secret 切换不得改动 token");
        let _ = cred_delete_impl(CREDENTIAL_USER_TUNNEL);
        std::env::remove_var("PONY_DESKTOP_DEV_FILE_KEYRING");
    }

    #[test]
    fn p0_save_url_only_keeps_token_fingerprint() {
        // saveTunnelConfig(url, "") 纯端点写：token 指纹必须不变
        let _g = CRED_FILE_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        std::env::set_var("PONY_DESKTOP_DEV_FILE_KEYRING", "1");
        let _ = tunnel_token_save("tok-p0-urlonly".into());
        let fp_before = tunnel_token_fingerprint();
        proxy_tunnel_set_url("wss://gate.example.com/ws,wss://vgate.example.com/api/ws".into()).unwrap();
        assert_eq!(tunnel_token_fingerprint(), fp_before);
        let _ = cred_delete_impl(CREDENTIAL_USER_TUNNEL);
        std::env::remove_var("PONY_DESKTOP_DEV_FILE_KEYRING");
    }

    #[test]
    fn p0_probe_error_classification() {
        // P0/E10：401 / denied / 超时必须三分，禁止门禁 denied 误判为鉴权
        assert_eq!(proxy::engine_tunnel::classify_probe_error("tunnel: HTTP error: 401 Unauthorized"), "auth401");
        assert_eq!(proxy::engine_tunnel::classify_probe_error("tunnel: denied: unsupported_colo:HKG"), "denied");
        assert_eq!(proxy::engine_tunnel::classify_probe_error("tunnel: denied: acl denied"), "denied");
        assert_eq!(proxy::engine_tunnel::classify_probe_error("dial timeout after 4s"), "timeout");
        assert_eq!(proxy::engine_tunnel::classify_probe_error("no token"), "no_token");
        assert_eq!(proxy::engine_tunnel::classify_probe_error("weird boom"), "other");
        // 401 判定与 RETRY 跳过同源
        assert!(proxy::engine_tunnel::is_auth_failure(&std::io::Error::other("tunnel: HTTP error: 401 Unauthorized")));
        assert!(!proxy::engine_tunnel::is_auth_failure(&std::io::Error::other("tunnel: denied: acl denied")));
        // B-P2-4：401 marker 不得是 "401" 裸子串（否则 denied 文案夹带 401 即误判）
        assert!(pproxy_transport::proto::AUTH_401_MARKER.contains("401"));
    }

    // ---- 双评审回改门禁（B-P0-1 / A-P0-3 / B-S-4）----

    #[test]
    fn review_explicit_clear_removes_all_backups() {
        // B-P0-1：显式清除的文件侧全清（.dat/.bak/时间戳多代，不留活密钥）。
        // 直接测 `cred_remove_fallback_all`（纯文件，不碰 keyring——CI/开发机真凭据不受影响）；
        // keyring 删除分支由 `cred_delete_impl_with_source` 的 NoEntry/Err 口径覆盖。
        let _g = CRED_FILE_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let dir = data_dir();
        let fb = dir.join(".tunnel_token.dat");
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(&fb, b"tok-clear-all");
        let _ = std::fs::copy(&fb, fb.with_extension("dat.bak"));
        let ts_bak = dir.join(".tunnel_token.dat.bak.123_456");
        let _ = std::fs::copy(&fb, &ts_bak);
        cred_remove_fallback_all(CREDENTIAL_USER_TUNNEL);
        assert!(!fb.exists(), ".dat 必须删除");
        assert!(!fb.with_extension("dat.bak").exists(), ".bak 必须删除（显式清除不留活密钥）");
        assert!(!ts_bak.exists(), "时间戳备份必须删除");
    }

    #[test]
    fn review_atomic_set_rolls_back_url_on_cred_failure() {
        // A-P0-3：tunnel_config_set 凭据失败时端点必须回滚（真原子）
        let _g = CRED_FILE_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        std::env::set_var("PONY_DESKTOP_DEV_FILE_KEYRING", "1");
        let url_before = std::fs::read_to_string(data_dir().join(TUNNEL_FILE)).ok();
        // 空 secret 触发凭据拒绝（先写端点、后凭据失败路径）
        let res = tunnel_config_set(
            Some("wss://rollback-check.example.com/ws".into()),
            Some("   ".into()),
        );
        assert!(res.is_err(), "空 secret 必须 Err，实际: {res:?}");
        let url_after = std::fs::read_to_string(data_dir().join(TUNNEL_FILE)).ok();
        assert_eq!(url_after, url_before, "失败必须回滚端点（什么都没变）");
        std::env::remove_var("PONY_DESKTOP_DEV_FILE_KEYRING");
    }

    #[test]
    fn review_config_set_rejects_both_none() {
        // B-S-4：双 None 与 Rust“至少提供一项”口径一致（直接 Err）
        let res = tunnel_config_set(None, None);
        assert!(res.is_err(), "双 None 必须 Err，实际: {res:?}");
    }

    #[test]
    fn test_clash_meta_yaml_and_qr_svg_generation() {
        let yaml_lan = build_clash_meta_yaml("192.168.1.50", 8899, Some("token_abc"), None)
            .expect("LAN 模式应正常生成");
        assert!(yaml_lan.contains("server: 192.168.1.50"));
        assert!(yaml_lan.contains("port: 8899"));
        assert!(yaml_lan.contains("username: \"token_abc\""));
        assert!(yaml_lan.contains("password: \"token_abc\""));
        assert!(!yaml_lan.contains("tls: true"), "C4：LAN 节点不带 tls");
        assert!(yaml_lan.contains("DOMAIN-SUFFIX,openai.com,PROXY"));

        // C4：token 缺失时不写 username/password（UI 负责警示「将被拒绝」）
        let yaml_lan_no_token = build_clash_meta_yaml("192.168.1.50", 8899, None, None).unwrap();
        assert!(!yaml_lan_no_token.contains("username:"));
        assert!(!yaml_lan_no_token.contains("password:"));

        // C3：隧道节点对齐公网 Gate 8443 CONNECT 入口，凭据走 username/password
        let yaml_tunnel = build_clash_meta_yaml("192.168.1.50", 8899, Some("token_abc"), Some("gate.example.com"))
            .expect("隧道模式应正常生成");
        assert!(yaml_tunnel.contains("name: \"Pony-Tunnel\""));
        assert!(yaml_tunnel.contains("type: http"));
        assert!(!yaml_tunnel.contains("type: ws"), "Clash Meta 严禁非法 type: ws 出站代理");
        assert!(yaml_tunnel.contains("tls: true"));
        assert!(yaml_tunnel.contains("sni: gate.example.com"));
        assert!(yaml_tunnel.contains("skip-cert-verify: false"));
        assert!(yaml_tunnel.contains("server: gate.example.com"));
        assert!(yaml_tunnel.contains("port: 8443"), "C3：必须指向 Gate 的 8443 CONNECT 入口");
        assert!(!yaml_tunnel.contains("port: 443"), "C3：443 无 CONNECT 能力，禁止再输出");
        assert!(yaml_tunnel.contains("username: \"token_abc\""));
        assert!(yaml_tunnel.contains("password: \"token_abc\""));
        assert!(!yaml_tunnel.contains("Authorization: \"Bearer"), "C3：CONNECT 不接受 Bearer，输出即死配置");
        assert!(yaml_tunnel.contains("DOMAIN-SUFFIX,openai.com,PROXY"));

        // C3 fail-fast：空令牌不得产出空凭据隧道节点
        assert!(build_clash_meta_yaml("192.168.1.50", 8899, Some("  "), Some("gate.example.com")).is_err());

        // C6：兜底必须走代理（MATCH,PROXY），GEOIP,CN,DIRECT 紧接其前
        for yaml in [&yaml_lan, &yaml_tunnel] {
            // L3 必修 1：组自检 URL 必须 443（CONNECT 数据面只放行 443，明文 80 恒超时）
            assert!(
                yaml.contains("url: \"https://www.gstatic.com/generate_204\""),
                "组自检 URL 必须是 https 443 端点"
            );
            assert!(
                !yaml.contains("http://cp.cloudflare.com"),
                "组自检 URL 不得回退明文 80 端点"
            );
            assert!(yaml.trim_end().ends_with("- MATCH,PROXY"), "C6：末条规则必须为 MATCH,PROXY");
            assert!(
                yaml.contains("- GEOIP,CN,DIRECT\n  - MATCH,PROXY"),
                "C6：GEOIP,CN,DIRECT 必须紧接 MATCH,PROXY 之前"
            );
            assert!(!yaml.contains("MATCH,DIRECT"), "C6：禁止再输出 MATCH,DIRECT");
            // 探活域与内网 CIDR 必须排在第一条 PROXY 规则之前（保持 DIRECT）
            let first_proxy = yaml.find(",PROXY\n").expect("应至少有一条 PROXY 规则");
            let first_matcher = yaml.find("- MATCH,PROXY").expect("应有 MATCH,PROXY");
            assert!(first_proxy < first_matcher, "C6：PROXY 规则必须在兜底之前");
            for probe in [
                "DOMAIN,connectivitycheck.gstatic.com,DIRECT",
                "DOMAIN,clients3.google.com,DIRECT",
                "DOMAIN,msftconnecttest.com,DIRECT",
                "DOMAIN,captive.apple.com,DIRECT",
                "DOMAIN,cp.cloudflare.com,DIRECT",
            ] {
                let pos = yaml.find(probe).unwrap_or_else(|| panic!("C6：缺少探活直连规则 {probe}"));
                assert!(pos < first_proxy, "C6：探活规则 {probe} 必须排在 PROXY 规则之前");
            }
            for cidr in ["IP-CIDR,127.0.0.0/8", "IP-CIDR,192.168.0.0/16", "IP-CIDR,10.0.0.0/8"] {
                let pos = yaml.find(cidr).unwrap_or_else(|| panic!("C6：缺少内网 CIDR 规则 {cidr}"));
                assert!(pos < first_proxy, "C6：内网 CIDR {cidr} 必须排在 PROXY 规则之前");
            }
        }

        let qr = render_qr_svg("https://rn.ponygo.fun/api/clash?token=token_abc");
        assert!(qr.is_ok());
        let svg = qr.unwrap();
        assert!(svg.contains("<svg"));
        assert!(svg.contains("</svg>"));
    }

    #[test]
    fn traffic_snapshot_preserves_early_startup_traffic_without_double_counting() {
        let mut st = TrafficPersist {
            date: "2026-12-29".to_string(),
            today_cf: EgressBucket { up: 10, down: 20, reqs: 1 },
            total_cf: EgressBucket { up: 10, down: 20, reqs: 1 },
            today_rn: EgressBucket { up: 50, down: 60, reqs: 2 },
            total_rn: EgressBucket { up: 150, down: 160, reqs: 5 },
            hourly: vec![HourEntry {
                hour: "2026-12-29 10:00".to_string(),
                cf: EgressBucket { up: 10, down: 20, reqs: 1 },
                vercel: EgressBucket::default(),
                rn: EgressBucket { up: 50, down: 60, reqs: 2 },
                upstream: EgressBucket::default(),
            }],
            ..TrafficPersist::default()
        };
        let mut base: Option<TrafficRawCounters> = None;
        let startup_cur: TrafficRawCounters = (100, 200, 1, 300, 400, 2, 500, 600, 3, 700, 800, 4);

        // 1. 首次快照：在已有持久化账本基础上完整合入全部 4 个出口的启动早期流量
        merge_traffic_snapshot(&mut st, &mut base, startup_cur, "2026-12-29", "2026-12-29 10:00");
        assert_eq!((st.today_cf.up, st.today_cf.down, st.today_cf.reqs), (110, 220, 2));
        assert_eq!((st.total_cf.up, st.total_cf.down, st.total_cf.reqs), (110, 220, 2));
        assert_eq!((st.today_vercel.up, st.today_vercel.down, st.today_vercel.reqs), (300, 400, 2));
        assert_eq!((st.total_vercel.up, st.total_vercel.down, st.total_vercel.reqs), (300, 400, 2));
        assert_eq!((st.today_rn.up, st.today_rn.down, st.today_rn.reqs), (550, 660, 5));
        assert_eq!((st.total_rn.up, st.total_rn.down, st.total_rn.reqs), (650, 760, 8));
        assert_eq!((st.today_upstream.up, st.today_upstream.down, st.today_upstream.reqs), (700, 800, 4));
        assert_eq!((st.total_upstream.up, st.total_upstream.down, st.total_upstream.reqs), (700, 800, 4));
        let h = st.hourly.last().unwrap();
        assert_eq!((h.cf.up, h.vercel.down, h.rn.down, h.upstream.reqs), (110, 400, 660, 4));

        // 2. 相同 cur 再次快照不应重复累加
        merge_traffic_snapshot(&mut st, &mut base, startup_cur, "2026-12-29", "2026-12-29 10:00");
        assert_eq!(st.today_rn.up, 550);
        assert_eq!(st.total_rn.down, 760);

        // 3. 后续正向增量只累加差值
        let next_cur: TrafficRawCounters = (120, 230, 2, 310, 420, 3, 550, 660, 4, 710, 820, 5);
        merge_traffic_snapshot(&mut st, &mut base, next_cur, "2026-12-29", "2026-12-29 10:00");
        assert_eq!((st.today_cf.up, st.today_cf.down, st.today_cf.reqs), (130, 250, 3));
        assert_eq!((st.today_vercel.up, st.today_vercel.down, st.today_vercel.reqs), (310, 420, 3));
        assert_eq!((st.today_rn.up, st.today_rn.down, st.today_rn.reqs), (600, 720, 6));
        assert_eq!((st.today_upstream.up, st.today_upstream.down, st.today_upstream.reqs), (710, 820, 5));

        // 4. 传入过期 cur < base 不重复累加且不回退基线
        merge_traffic_snapshot(&mut st, &mut base, startup_cur, "2026-12-29", "2026-12-29 10:00");
        assert_eq!(base, Some(next_cur));
        assert_eq!(st.today_rn.up, 600);

        // 5. 过期快照之后的再增长仅累加相对 next_cur 的增量
        let third_cur: TrafficRawCounters = (120, 230, 2, 310, 420, 3, 560, 670, 5, 710, 820, 5);
        merge_traffic_snapshot(&mut st, &mut base, third_cur, "2026-12-29", "2026-12-29 10:00");
        assert_eq!((st.today_rn.up, st.today_rn.down, st.today_rn.reqs), (610, 730, 7));
        assert_eq!((st.total_rn.up, st.total_rn.down, st.total_rn.reqs), (710, 830, 10));
    }

    #[test]
    fn merge_traffic_snapshot_attributes_delta_before_in_process_rollover() {
        let mut st = TrafficPersist::default();
        let mut base: Option<TrafficRawCounters> = None;
        let cur1: TrafficRawCounters = (0, 0, 0, 0, 0, 0, 100, 200, 1, 0, 0, 0);

        // 冷启动：初始化 date/hourly 并写入 2026-12-28 23:00
        merge_traffic_snapshot(&mut st, &mut base, cur1, "2026-12-28", "2026-12-28 23:00");
        assert_eq!(st.date, "2026-12-28");
        assert_eq!(st.today_rn.up, 100);
        assert_eq!(st.hourly.len(), 1);
        assert_eq!(st.hourly[0].hour, "2026-12-28 23:00");

        // 同进程跨午夜+跨小时：未归档增量 (40, 80, 2) 必须归入 2026-12-28 和 23:00，新日/新小时从 0 起步
        let cur2: TrafficRawCounters = (0, 0, 0, 0, 0, 0, 140, 280, 3, 0, 0, 0);
        merge_traffic_snapshot(&mut st, &mut base, cur2, "2026-12-29", "2026-12-29 00:00");
        assert_eq!(st.history.len(), 1);
        assert_eq!(st.history[0].date, "2026-12-28");
        assert_eq!((st.history[0].rn.up, st.history[0].rn.down, st.history[0].rn.reqs), (140, 280, 3));
        assert_eq!(st.date, "2026-12-29");
        assert_eq!((st.today_rn.up, st.today_rn.down, st.today_rn.reqs), (0, 0, 0));
        assert_eq!(st.hourly.len(), 2);
        assert_eq!((st.hourly[0].rn.up, st.hourly[0].rn.down, st.hourly[0].rn.reqs), (140, 280, 3));
        assert_eq!(st.hourly[1].hour, "2026-12-29 00:00");
        assert_eq!((st.hourly[1].rn.up, st.hourly[1].rn.down, st.hourly[1].rn.reqs), (0, 0, 0));
        assert_eq!((st.total_rn.up, st.total_rn.down, st.total_rn.reqs), (140, 280, 3));

        // 同进程仅跨小时不跨日：增量归入旧小时 00:00，新小时 01:00 从 0 起步
        let cur2b: TrafficRawCounters = (0, 0, 0, 0, 0, 0, 150, 300, 4, 0, 0, 0);
        merge_traffic_snapshot(&mut st, &mut base, cur2b, "2026-12-29", "2026-12-29 01:00");
        assert_eq!(st.date, "2026-12-29");
        assert_eq!((st.today_rn.up, st.today_rn.down, st.today_rn.reqs), (10, 20, 1));
        assert_eq!(st.hourly.len(), 3);
        assert_eq!(st.hourly[1].hour, "2026-12-29 00:00");
        assert_eq!((st.hourly[1].rn.up, st.hourly[1].rn.down, st.hourly[1].rn.reqs), (10, 20, 1));
        assert_eq!(st.hourly[2].hour, "2026-12-29 01:00");
        assert_eq!((st.hourly[2].rn.up, st.hourly[2].rn.down, st.hourly[2].rn.reqs), (0, 0, 0));

        // 跨日重启（base=None）：昨日账本直接归档，本进程启动早期流量归入今日新小时
        let mut restart_base: Option<TrafficRawCounters> = None;
        let cur3: TrafficRawCounters = (0, 0, 0, 0, 0, 0, 30, 50, 1, 0, 0, 0);
        merge_traffic_snapshot(&mut st, &mut restart_base, cur3, "2026-12-30", "2026-12-30 09:00");
        assert_eq!(st.history.last().unwrap().date, "2026-12-29");
        assert_eq!(
            (st.history.last().unwrap().rn.up, st.history.last().unwrap().rn.down, st.history.last().unwrap().rn.reqs),
            (10, 20, 1)
        );
        assert_eq!(st.date, "2026-12-30");
        assert_eq!((st.today_rn.up, st.today_rn.down, st.today_rn.reqs), (30, 50, 1));
        assert_eq!(st.hourly.last().unwrap().hour, "2026-12-30 09:00");
        assert_eq!(
            (st.hourly.last().unwrap().rn.up, st.hourly.last().unwrap().rn.down, st.hourly.last().unwrap().rn.reqs),
            (30, 50, 1)
        );
        assert_eq!((st.total_rn.up, st.total_rn.down, st.total_rn.reqs), (180, 350, 5));

        // 时钟回拨防护：today < st.date 与 cur_hour < last 不误归档未来日、不追加乱序小时桶
        let prev_history_len = st.history.len();
        let prev_hourly_len = st.hourly.len();
        let cur4: TrafficRawCounters = (0, 0, 0, 0, 0, 0, 35, 60, 2, 0, 0, 0);
        merge_traffic_snapshot(&mut st, &mut restart_base, cur4, "2026-12-29", "2026-12-30 08:00");
        assert_eq!(st.date, "2026-12-30");
        assert_eq!(st.history.len(), prev_history_len);
        assert_eq!(st.hourly.len(), prev_hourly_len);
        assert_eq!(st.hourly.last().unwrap().hour, "2026-12-30 09:00");
        assert_eq!((st.today_rn.up, st.today_rn.down, st.today_rn.reqs), (35, 60, 2));
    }

    #[test]
    fn rollover_traffic_caps_history_and_hourly_and_skips_empty_day() {
        let mut st = TrafficPersist {
            date: "2026-12-01".to_string(),
            ..TrafficPersist::default()
        };
        // 空账本跨日不应写入 history
        rollover_traffic_day(&mut st, "2026-12-02");
        assert!(st.history.is_empty());

        // 连续 8 个非空日（覆盖仅 reqs / 仅 up / 仅 down）仅保留最近 6 天
        for d in 2..=9u32 {
            match d % 3 {
                0 => st.today_cf.reqs = 1,
                1 => st.today_vercel.up = 10,
                _ => st.today_upstream.down = 20,
            }
            rollover_traffic_day(&mut st, &format!("2026-12-{:02}", d + 1));
        }
        assert_eq!(st.history.len(), 6);
        assert_eq!(st.history.first().unwrap().date, "2026-12-04");
        assert_eq!(st.history.last().unwrap().date, "2026-12-09");

        // 连续 26 小时仅保留最近 24 小时
        for h in 0..26u32 {
            let day = 1 + (h / 24);
            let hr = h % 24;
            rollover_traffic_hour(&mut st, &format!("2026-12-{day:02} {hr:02}:00"));
        }
        assert_eq!(st.hourly.len(), 24);
        assert_eq!(st.hourly.first().unwrap().hour, "2026-12-01 02:00");
        assert_eq!(st.hourly.last().unwrap().hour, "2026-12-02 01:00");
    }
}
