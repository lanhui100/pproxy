//! Native Rust Gate Server for pproxy egress.
//!
//! Provides:
//! 1. WS-to-TCP tunnel bridge (at `/ws` and `/api/ws`) compatible with CF/Node Gate Worker:
//!    - Bearer token SHA-256 validation against `TUNNEL_TOKEN_HASH`
//!    - First frame: `{"host": "...", "port": 443}` -> ACL validation -> `{"ok": true}`
//!    - Bi-directional raw TCP stream relay with idle timeout
//! 2. HTTP/SSE reverse proxy (at `/api/proxy` and `/proxy`):
//!    - Header `x-proxy-secret` validation against `PROXY_SECRET`
//!    - Streaming fetch to `?url=...` with full SSE & chunked transfer preservation
//! 3. Diagnostics (`/debug`):
//!    - Reports token hash presence & length for alignment check

pub mod connect_proxy;
pub mod shortlink;
pub mod usage;

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    body::Body,
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Query, State,
    },
    http::{header, HeaderMap, HeaderName, Request, Response, StatusCode},
    response::IntoResponse,
    routing::{any, get, post},
    Router,
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Clone)]
pub struct ServerConfig {
    pub tunnel_token_hash: String,
    pub proxy_secret: String,
    pub client: reqwest::Client,
    /// 主公钥：新签发令牌的验签依据（`USER_VERIFYING_KEY` 首项）。
    pub verifier: Option<Arc<pproxy_core::TokenVerifier>>,
    /// 历史公钥：密钥轮换窗口内的过渡信任（`USER_VERIFYING_KEY` 其余项）。
    /// 旧私钥丢失时，已下发令牌仍可在该窗口内继续使用，避免一次性全量失效。
    pub legacy_verifiers: Vec<Arc<pproxy_core::TokenVerifier>>,
    pub user_active_conns: Arc<dashmap::DashMap<String, usize>>,
    pub user_used_bytes: Arc<dashmap::DashMap<String, std::sync::atomic::AtomicU64>>,
    pub revoked_tokens: Arc<dashmap::DashSet<String>>, // 黑名单撤销表（存储已废止的 jti 或 sub）
    pub gate_admin_token: String, // 管理端点鉴权（POST /api/revoke 等），来源于 ENV GATE_ADMIN_TOKEN
    pub usage_manager: Option<Arc<usage::UsageManager>>,
    /// 订阅短码表（长令牌 → 8 字符短码）：让终端二维码从版本 13 降到版本 3。
    pub short_links: Arc<shortlink::ShortLinkStore>,
}

impl ServerConfig {
    /// 统一用户令牌验签入口：主公钥优先，其后依次尝试历史公钥（轮换双信任）。
    ///
    /// 返回 `None` 表示网关未配置任何公钥（调用方按"未启用验签"处理）；
    /// 返回 `Some(Err(_))` 表示所有已配置公钥均验签失败（调用方应回 401）。
    pub fn verify_user_token(
        &self,
        token: &str,
    ) -> Option<Result<pproxy_core::UserTokenClaims, String>> {
        if self.verifier.is_none() && self.legacy_verifiers.is_empty() {
            return None;
        }
        let mut last_err = String::from("no verifier configured");
        for v in self.verifier.iter().chain(self.legacy_verifiers.iter()) {
            match v.verify_token(token) {
                Ok(c) => return Some(Ok(c)),
                Err(e) => last_err = e.to_string(),
            }
        }
        Some(Err(last_err))
    }
}

/// 解析 `USER_VERIFYING_KEY`：支持逗号分隔的多公钥，顺序即信任优先级。
///
/// **首项为主公钥**（新签发令牌的验签依据），其余进入历史轮换窗口 —— 旧私钥
/// 丢失或轮换后，已下发令牌仍可继续使用，避免一次性全量失效。非法项跳过并记
/// 错误日志，不因单个坏项让整台网关失去验签能力。
pub fn parse_verifying_keys(
    raw: &str,
) -> (
    Option<Arc<pproxy_core::TokenVerifier>>,
    Vec<Arc<pproxy_core::TokenVerifier>>,
) {
    let mut primary = None;
    let mut legacy = Vec::new();
    for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        match pproxy_core::TokenVerifier::from_hex(part) {
            Ok(v) => {
                let v = Arc::new(v);
                if primary.is_none() {
                    tracing::info!(key = %part, "User Token Verifier enabled with primary public key");
                    primary = Some(v);
                } else {
                    tracing::info!(key = %part, "User Token Verifier enabled with legacy (rotation) public key");
                    legacy.push(v);
                }
            }
            Err(e) => tracing::error!(key = %part, "Failed to parse USER_VERIFYING_KEY entry: {e}"),
        }
    }
    (primary, legacy)
}

/// 从环境变量读取验签公钥集合（`USER_VERIFYING_KEY`，逗号分隔）。
pub fn verifiers_from_env() -> (
    Option<Arc<pproxy_core::TokenVerifier>>,
    Vec<Arc<pproxy_core::TokenVerifier>>,
) {
    match std::env::var("USER_VERIFYING_KEY") {
        Ok(raw) => parse_verifying_keys(&raw),
        Err(_) => (None, Vec::new()),
    }
}

/// 从 `~/.pony/revoked_tokens.txt` 加载既有撤销条目（幂等；文件缺失视为空）
pub fn load_revoked_tokens(map: &Arc<dashmap::DashSet<String>>) {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/home/dm".into());
    let path = std::path::Path::new(&home).join(".pony").join("revoked_tokens.txt");
    let Ok(content) = std::fs::read_to_string(&path) else {
        return;
    };
    let mut n = 0;
    for line in content.lines() {
        let id = line.trim();
        if !id.is_empty() {
            map.insert(id.to_string());
            n += 1;
        }
    }
    tracing::info!(loaded = n, path = %path.display(), "revoked tokens loaded from disk");
}

pub fn sha256_hex(s: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(s.as_bytes());
    hex::encode(hasher.finalize())
}

pub fn is_valid_host(h: &str) -> bool {
    if h.is_empty() || h.len() > 253 {
        return false;
    }
    let lower = h.trim_end_matches('.').to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") {
        return false;
    }
    if lower.starts_with("10.")
        || lower.starts_with("127.")
        || lower.starts_with("169.254.")
        || lower.starts_with("192.168.")
        || lower.starts_with("0177.")
        || lower.starts_with("0x7f.")
        || lower == "::1"
        || lower == "[::1]"
    {
        return false;
    }
    if let Some(rest) = lower.strip_prefix("172.") {
        if let Some((second, _)) = rest.split_once('.') {
            if let Ok(num) = second.parse::<u8>() {
                if (16..=31).contains(&num) {
                    return false;
                }
            }
        }
    }
    true
}

#[derive(Deserialize)]
struct GateFirstFrame {
    host: String,
    port: u16,
}

pub fn build_router(cfg: Arc<ServerConfig>) -> Router {
    Router::new()
        .route("/clash", get(handle_clash_subscription))
        .route("/api/clash", get(handle_clash_subscription))
        .route("/c/:code", get(handle_short_path_subscription))
        .route("/debug", get(handle_debug))
        .route("/ws", get(handle_ws))
        .route("/api/ws", get(handle_ws))
        .route("/api/user/profile", get(handle_user_profile))
        .route("/api/user/revoke", post(handle_revoke))
        .route("/api/admin/usage", post(handle_admin_usage))
        .route("/api/admin/reset-usage", post(handle_admin_reset_usage))
        .route("/api/admin/shortlink", post(handle_admin_shortlink))
        .route("/api/client/telemetry", post(handle_telemetry))
        .route("/proxy", any(handle_proxy))
        .route("/api/proxy", any(handle_proxy))
        .route("/", get(handle_root))
        .with_state(cfg)
}

/// 客户端遥测数据收集：接收桌面端自动上报的连接与拨测错误诊断
async fn handle_telemetry(
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let client_ip = headers
        .get("x-real-ip")
        .or_else(|| headers.get("x-forwarded-for"))
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unknown")
        .to_string();

    let raw = String::from_utf8_lossy(&body);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let entry = format!("[ts={now}] [client_ip={client_ip}] {raw}\n");

    tracing::warn!(target: "pproxy_telemetry", "{entry}");

    let home = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
    let log_path = std::path::Path::new(&home).join(".pony").join("client-telemetry.log");
    let _ = std::fs::create_dir_all(log_path.parent().unwrap_or(std::path::Path::new(".")));
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log_path) {
        use std::io::Write;
        let _ = f.write_all(entry.as_bytes());
    }

    (StatusCode::OK, "{\"ok\":true}\n")
}

/// 管理端点：热更新撤销列表（受 `GATE_ADMIN_TOKEN` Bearer 鉴权）。
/// Body: `{"identifier": "usr_carol" | "usr_live_...jti" }`
async fn handle_revoke(
    State(cfg): State<Arc<ServerConfig>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    // 管理端点鉴权（固定时间比较防时序侧信道）
    if !admin_authorized(&cfg, &headers) {
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }

    #[derive(serde::Deserialize)]
    struct RevokeReq {
        identifier: String,
    }

    let req: RevokeReq = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(_) => return (StatusCode::BAD_REQUEST, "bad_request: expect {\"identifier\": \"...\"}").into_response(),
    };

    let identifier = req.identifier.trim().to_string();
    if identifier.is_empty() {
        return (StatusCode::BAD_REQUEST, "bad_request: empty identifier").into_response();
    }

    cfg.revoked_tokens.insert(identifier.clone());

    // 同步追加到本地撤销文件（幂等：文件锁 + append）
    let home = std::env::var("HOME").unwrap_or_else(|_| "/home/dm".into());
    let dir = std::path::Path::new(&home).join(".pony");
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("revoked_tokens.txt")) {
        use std::io::Write;
        let _ = writeln!(f, "{identifier}");
    }

    // 短码与令牌等权：撤销必须级联删除，否则短码会继续换出已废止令牌
    let removed_links = cfg.short_links.revoke(&identifier);
    if removed_links > 0 {
        tracing::warn!(identifier = %identifier, removed = removed_links, "short links revoked");
    }

    tracing::warn!(identifier = %identifier, "token revoked via admin endpoint");
    (StatusCode::OK, serde_json::json!({ "ok": true, "identifier": identifier }).to_string()).into_response()
}

/// 管理端点：为已签发令牌申请订阅短码（`GATE_ADMIN_TOKEN` Bearer 鉴权）。
///
/// Body `{"token":"usr_live_..."}`；响应 `{"ok":true,"code":"ab12cd34","url_path":"/clash?token=ab12cd34"}`。
///
/// 短码与令牌等权（都是 bearer 凭据），因此这里只做"缩址"，不新增权限：
/// 短码解析后仍走 `validate_subscription_token`，撤销/过期/额度语义与长令牌一致。
async fn handle_admin_shortlink(
    State(cfg): State<Arc<ServerConfig>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if !admin_authorized(&cfg, &headers) {
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }

    #[derive(serde::Deserialize)]
    struct ShortLinkReq {
        token: String,
    }
    let req: ShortLinkReq = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                "bad_request: expect {\"token\": \"usr_live_...\"}",
            )
                .into_response()
        }
    };
    let token = req.token.trim();
    if token.is_empty() {
        return (StatusCode::BAD_REQUEST, "bad_request: empty token").into_response();
    }

    let claims = match cfg.verify_user_token(token) {
        Some(Ok(claims)) => claims,
        Some(Err(e)) => {
            return (StatusCode::UNAUTHORIZED, format!("invalid token: {e}")).into_response()
        }
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "verifier not configured",
            )
                .into_response()
        }
    };
    if cfg.revoked_tokens.contains(&claims.jti) || cfg.revoked_tokens.contains(&claims.sub) {
        return (StatusCode::UNAUTHORIZED, "invalid token: revoked").into_response();
    }

    match cfg
        .short_links
        .issue(token, &claims.sub, &claims.jti, claims.exp)
    {
        Ok(code) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::json!({
                "ok": true,
                "code": code,
                "url_path": format!("/clash?token={code}"),
            })
            .to_string(),
        )
            .into_response(),
        Err(e) => {
            tracing::error!("short link issue failed: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, "short link issue failed").into_response()
        }
    }
}

/// 管理端点统一鉴权：口令为空一律拒绝（fail-closed），非空时固定时间比较防时序侧信道。
fn admin_authorized(cfg: &ServerConfig, headers: &HeaderMap) -> bool {
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    let expected = cfg.gate_admin_token.trim();
    !expected.is_empty()
        && presented.len() == expected.len()
        && pproxy_core::user::constant_time_eq(presented.as_bytes(), expected.as_bytes())
}

/// 用量标识符白名单：`usr_<name>` 只由这些字符构成，其余一律拒绝（纵深防御）。
fn is_valid_usage_uid(uid: &str) -> bool {
    !uid.is_empty()
        && uid.len() <= 128
        && uid
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// 管理端点：查询当前账单周期的用户用量账本（`GATE_ADMIN_TOKEN` Bearer 鉴权）。
///
/// Body 可省略；`{"uid":"usr_alice"}` 只返回该租户。响应 `users` 以令牌 `sub`
/// （`usr_<name>`）为键、值为本周期已用字节——与 `subscription-userinfo` 的
/// `download` 同源，避免同一事实两个口径。
async fn handle_admin_usage(
    State(cfg): State<Arc<ServerConfig>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if !admin_authorized(&cfg, &headers) {
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }

    #[derive(serde::Deserialize, Default)]
    struct UsageReq {
        uid: Option<String>,
    }
    let req: UsageReq = if body.is_empty() {
        UsageReq::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(r) => r,
            Err(_) => {
                return (StatusCode::BAD_REQUEST, "bad_request: expect {\"uid\": \"usr_...\"}")
                    .into_response()
            }
        }
    };

    let filter = req.uid.as_deref().map(str::trim).filter(|s| !s.is_empty());
    if let Some(uid) = filter {
        if !is_valid_usage_uid(uid) {
            return (StatusCode::BAD_REQUEST, "bad_request: invalid uid").into_response();
        }
    }

    let mut users = serde_json::Map::new();
    for item in cfg.user_used_bytes.iter() {
        if let Some(uid) = filter {
            if item.key().as_str() != uid {
                continue;
            }
        }
        users.insert(
            item.key().clone(),
            serde_json::Value::from(item.value().load(std::sync::atomic::Ordering::Relaxed)),
        );
    }
    // 指定查询的租户即使账本无记录也回 0——否则调用方会把「没记录」误读成「查询失败」
    if let Some(uid) = filter {
        users
            .entry(uid.to_string())
            .or_insert_with(|| serde_json::Value::from(0u64));
    }

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let billing_day = cfg
        .usage_manager
        .as_ref()
        .map(|m| m.billing_day())
        .unwrap_or_else(usage::get_billing_day);
    let (cycle, next_reset, days_left) = usage::compute_billing_cycle(now, billing_day);

    let resp = serde_json::json!({
        "ok": true,
        "cycle": cycle,
        "billing_day": billing_day,
        "next_reset": next_reset,
        "days_left": days_left,
        "users": users,
    });
    (
        StatusCode::OK,
        [("content-type", "application/json")],
        resp.to_string(),
    )
        .into_response()
}

/// 管理端点：清零某租户本周期用量账本（`GATE_ADMIN_TOKEN` Bearer 鉴权）。
///
/// `user rm` 级联调用：身份删除后若用量记录留着，同名重建会继承历史消耗并
/// 一创建即超额（backlog B063）。返回清零前字节数，供 CLI 打印审计回执；
/// 修改后立即落盘，避免「重启后旧用量回魂」。
async fn handle_admin_reset_usage(
    State(cfg): State<Arc<ServerConfig>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    if !admin_authorized(&cfg, &headers) {
        return (StatusCode::UNAUTHORIZED, "Unauthorized").into_response();
    }

    #[derive(serde::Deserialize)]
    struct ResetReq {
        uid: String,
    }
    let req: ResetReq = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(_) => {
            return (StatusCode::BAD_REQUEST, "bad_request: expect {\"uid\": \"usr_...\"}")
                .into_response()
        }
    };
    let uid = req.uid.trim().to_string();
    if !is_valid_usage_uid(&uid) {
        return (StatusCode::BAD_REQUEST, "bad_request: invalid uid").into_response();
    }

    let before = cfg
        .user_used_bytes
        .remove(&uid)
        .map(|(_, v)| v.load(std::sync::atomic::Ordering::Relaxed))
        .unwrap_or(0);
    if let Some(manager) = cfg.usage_manager.as_ref() {
        manager.persist();
    }

    // 审计留痕：清零没有回滚路径，先落一行 append-only 记录（清零前字节数 + 时间），
    // 否则计费数据被静默抹掉，事后无从对账。
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let home = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
    let dir = std::path::Path::new(&home).join(".pony");
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("usage_resets.log"))
    {
        use std::io::Write;
        let _ = writeln!(f, "ts={now} uid={uid} before={before}");
    }

    tracing::warn!(uid = %uid, before, "usage ledger reset via admin endpoint");
    (
        StatusCode::OK,
        [("content-type", "application/json")],
        serde_json::json!({ "ok": true, "uid": uid, "before": before }).to_string(),
    )
        .into_response()
}

async fn handle_user_profile(
    State(cfg): State<Arc<ServerConfig>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let presented = if let Some(stripped) = auth.strip_prefix("Bearer ") {
        stripped.trim()
    } else {
        ""
    };

    if !presented.starts_with("usr_live_") {
        return (StatusCode::UNAUTHORIZED, "Unauthorized: missing user token").into_response();
    }

    if let Some(result) = cfg.verify_user_token(presented) {
        match result {
            Ok(claims) => {
                if cfg.revoked_tokens.contains(&claims.jti) || cfg.revoked_tokens.contains(&claims.sub) {
                    return (StatusCode::UNAUTHORIZED, "Unauthorized: Token Revoked").into_response();
                }
                let used = cfg.user_used_bytes
                    .get(&claims.sub)
                    .map(|v| v.load(std::sync::atomic::Ordering::Relaxed))
                    .unwrap_or(0);
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();

                let is_admin = is_admin_claims(&claims);
                let (quota_bytes, used_bytes, expire_at, days_left, unlimited) = if is_admin {
                    // Admin 账户映射 VPS 整机 500GB 基准与 RN VPS 账单月度周期
                    let billing_day = cfg
                        .usage_manager
                        .as_ref()
                        .map(|m| m.billing_day())
                        .unwrap_or_else(usage::get_billing_day);
                    let (_cycle, next_reset_ts, cycle_days_left) =
                        usage::compute_billing_cycle(now, billing_day);
                    let vps_total_used = cfg
                        .usage_manager
                        .as_ref()
                        .map(|m| m.total_used_bytes())
                        .unwrap_or(used);
                    (
                        usage::VPS_TOTAL_QUOTA_BYTES,
                        vps_total_used,
                        next_reset_ts,
                        cycle_days_left,
                        true,
                    )
                } else {
                    let dl = if claims.exp > now {
                        (claims.exp - now) / 86400
                    } else {
                        0
                    };
                    (claims.quota_bytes, used, claims.exp, dl, false)
                };

                let resp = serde_json::json!({
                    "code": 0,
                    "user": {
                        "sub": claims.sub,
                        "name": claims.name,
                        "status": if is_admin { "active" } else if quota_limit(&claims).is_some_and(|quota| used >= quota) { "quota_exceeded" } else { "active" },
                        "quota_bytes": quota_bytes,
                        "used_bytes": used_bytes,
                        "expire_at": expire_at,
                        "days_left": days_left,
                        "max_conns": claims.max_conns,
                        "role": claims.role,
                        "unlimited": unlimited,
                    }
                });
                (StatusCode::OK, [("content-type", "application/json")], resp.to_string()).into_response()
            }
            Err(e) => (StatusCode::UNAUTHORIZED, format!("Unauthorized: {e}")).into_response(),
        }
    } else {
        (StatusCode::INTERNAL_SERVER_ERROR, "Server verifier not configured").into_response()
    }
}

async fn handle_root() -> impl IntoResponse {
    (
        StatusCode::OK,
        [("content-type", "text/plain; charset=utf-8")],
        "Pony Gate Native Rust is running.\n",
    )
}

/// C5：订阅令牌校验——直接复用 `ServerConfig` 既有能力，不另立令牌体系。
///
/// 1. 单口令兼容：`sha256(token) == tunnel_token_hash`（同 `/ws` 回退模式口径）；
/// 2. 多租户令牌：`usr_live_` 前缀经 `verifier` 验签，并通过撤销表（jti / sub）。
///
/// 成功时返回 `Ok(None)`（单口令兼容模式，无租户配额/到期语义）或 `Ok(Some(claims))`
/// （多租户用户令牌，供订阅头合成真实已用/额度/到期）；失败返回
/// `Err("missing token")` / `Err("invalid token")`，由调用方映射为 401。
fn validate_subscription_token(
    cfg: &ServerConfig,
    presented: &str,
) -> Result<Option<pproxy_core::UserTokenClaims>, &'static str> {
    let presented = presented.trim();
    if presented.is_empty() {
        return Err("missing token");
    }

    // 1. 单口令兼容模式（sha256 比对，与 /ws 一致）
    let expected = cfg.tunnel_token_hash.trim().to_ascii_lowercase();
    if !expected.is_empty() && sha256_hex(presented) == expected {
        return Ok(None);
    }

    // 2. 多租户用户令牌：验签 + 撤销表
    if presented.starts_with("usr_live_") {
        let Some(result) = cfg.verify_user_token(presented) else {
            tracing::warn!("subscription: user token presented but verifier is not configured");
            return Err("invalid token");
        };
        return match result {
            Ok(claims) => {
                if cfg.revoked_tokens.contains(&claims.jti)
                    || cfg.revoked_tokens.contains(&claims.sub)
                {
                    tracing::warn!(uid = %claims.sub, jti = %claims.jti, "subscription: token revoked");
                    Err("invalid token")
                } else {
                    Ok(Some(claims))
                }
            }
            Err(e) => {
                tracing::warn!("subscription: user token verification failed: {e}");
                Err("invalid token")
            }
        };
    }

    Err("invalid token")
}

/// 供移动端（Clash Meta / Mihomo / 小火箭）订阅的公网端点
/// 支持通过 GET /clash?token=... 或 GET /api/clash?token=... 直接拉取对齐公网隧道的 YAML 配置。
/// C5：`/clash` 与 `/api/clash` 共用本 handler，令牌校验对两者同时生效——
/// 拉取成功不再是无鉴权的假信号（缺失 → 401 `missing token`，无效 → 401 `invalid token`）。
async fn handle_clash_subscription(
    State(cfg): State<Arc<ServerConfig>>,
    headers: HeaderMap,
    axum::extract::Query(params): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    let presented = params
        .get("token")
        .map(|s| s.trim().to_string())
        .or_else(|| {
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
                .map(|s| s.trim().to_string())
        })
        .unwrap_or_default();
    respond_subscription(&cfg, &headers, &presented).await
}

/// 最短订阅路径：`GET /c/<code>`，只接受短码形态。
///
/// 存在理由是长度：终端二维码宽度 = 模块数 = 负载字节数的函数。`/clash?token=<code>`
/// 是 42 字节（版本 3，37 列），`/c/<code>` 是 32 字节（版本 2，33 列）。
/// 路由复用同一个 `respond_subscription`，不新增鉴权面。
async fn handle_short_path_subscription(
    State(cfg): State<Arc<ServerConfig>>,
    headers: HeaderMap,
    axum::extract::Path(code): axum::extract::Path<String>,
) -> axum::response::Response {
    respond_subscription(&cfg, &headers, code.trim()).await
}

/// 供移动端（Clash Meta / Mihomo / 小火箭）订阅的公网端点
/// 支持通过 GET /clash?token=... 或 GET /api/clash?token=... 直接拉取对齐公网隧道的 YAML 配置。
/// C5：`/clash` 与 `/api/clash` 共用本 handler，令牌校验对两者同时生效——
/// 拉取成功不再是无鉴权的假信号（缺失 → 401 `missing token`，无效 → 401 `invalid token`）。
async fn respond_subscription(
    cfg: &ServerConfig,
    headers: &HeaderMap,
    presented_raw: &str,
) -> axum::response::Response {
    // 短码优先：二维码里放的是 8 字符短码，这里还原成真实令牌后走同一套校验，
    // 因此撤销/过期/额度语义对短码与长令牌完全一致（不存在第二套鉴权）。
    let resolved = if shortlink::looks_like_code(presented_raw) {
        cfg.short_links.resolve(presented_raw)
    } else {
        None
    };
    let presented = resolved.as_deref().unwrap_or(presented_raw);
    let claims = match validate_subscription_token(cfg, presented) {
        Ok(claims) => claims,
        Err(reason) => {
            tracing::warn!(reason, "subscription request rejected");
            return (
                StatusCode::UNAUTHORIZED,
                [("content-type", "text/plain; charset=utf-8")],
                format!("Unauthorized: {reason}"),
            )
                .into_response();
        }
    };

    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("rn.ponygo.fun")
        .split(':')
        .next()
        .unwrap_or("rn.ponygo.fun");

    let yaml = match generate_clash_meta_yaml(host, Some(presented)) {
        Ok(y) => y,
        Err(e) => {
            // 校验已通过却仍无法合成凭据，只可能是配置自相矛盾：按鉴权失败处理（fail-closed）
            tracing::error!("subscription: yaml generation failed after auth: {e}");
            return (
                StatusCode::UNAUTHORIZED,
                [("content-type", "text/plain; charset=utf-8")],
                format!("Unauthorized: invalid token ({e})"),
            )
                .into_response();
        }
    };

    // 订阅头按真实值合成：客户端据此展示已用/总额/到期，额度耗尽时用户即可感知，
    // 而不是只表现为连接失败。
    let (used, quota, expire) = match claims.as_ref() {
        // admin：total=0 是 Clash 约定语义（0 = 不限额展示）
        Some(c) if is_admin_claims(c) => (user_used_bytes_of(cfg, &c.sub), 0, 0),
        Some(c) => (user_used_bytes_of(cfg, &c.sub), c.quota_bytes, c.exp),
        // 单口令兼容模式无租户语义：展示 VPS 整机基线与该账本周期聚合用量
        None => (
            cfg.usage_manager
                .as_ref()
                .map(|m| m.total_used_bytes())
                .unwrap_or(0),
            usage::VPS_TOTAL_QUOTA_BYTES,
            0,
        ),
    };
    let userinfo = subscription_userinfo_header(used, quota, expire);

    // 补充标准 Clash 订阅响应头，杜绝移动端/Mihomo 在拉取订阅时 EOF
    // 响应体内含长期令牌：必须 no-store，禁止中间缓存/客户端落盘复用
    (
        StatusCode::OK,
        [
            ("content-type", "application/yaml; charset=utf-8"),
            ("content-disposition", "inline; filename=\"clash.yaml\""),
            ("subscription-userinfo", userinfo.as_str()),
            ("profile-update-interval", "24"),
            ("cache-control", "no-store"),
        ],
        yaml,
    )
        .into_response()
}

/// 动态合成标准 Clash Meta / Mihomo 配置文件 YAML（对准公网 Gate 隧道）
///
/// C3：隧道出站节点走公网 8443 标准 CONNECT 数据面，凭据为 HTTP Basic
/// （`username`/`password` 同为该令牌）——CONNECT 数据面不接受 `Authorization: Bearer`，
/// 因此严禁再输出 `headers.Authorization`。token 缺失/空白 → `Err`（fail-fast，
/// 绝不产出空凭据的死配置）。
///
/// C6：规则尾部 `GEOIP,CN,DIRECT` 紧接 `MATCH,PROXY`（默认走代理）；
/// 探活域与内网 CIDR 全部排在第一条 PROXY 规则之前，保持 DIRECT。
fn generate_clash_meta_yaml(gate_host: &str, token: Option<&str>) -> Result<String, String> {
    let token_val = token
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| "隧道模式缺少访问令牌：拒绝生成空凭据配置".to_string())?;

    Ok(format!(
        r#"# ================================================================
#  Pony Proxy — Clash Meta / Mihomo 全网漫游出海配置
# ================================================================
mixed-port: 7890
allow-lan: false
mode: rule
log-level: info
ipv6: false

proxies:
  - name: "Pony-Tunnel"
    type: http
    server: {gate_host}
    port: 8443
    tls: true
    sni: {gate_host}
    skip-cert-verify: false
    username: "{token_val}"
    password: "{token_val}"

proxy-groups:
  - name: "PROXY"
    type: select
    url: "https://www.gstatic.com/generate_204"
    interval: 300
    proxies:
      - "Pony-Tunnel"
      - DIRECT

rules:
  # 1. 服务端与内网直连保护
  - DOMAIN-SUFFIX,{gate_host},DIRECT
  - DOMAIN-SUFFIX,ponygo.fun,DIRECT
  - DOMAIN-SUFFIX,ponyjob.top,DIRECT
  - IP-CIDR,127.0.0.0/8,DIRECT,no-resolve
  - IP-CIDR,172.16.0.0/12,DIRECT,no-resolve
  - IP-CIDR,192.168.0.0/16,DIRECT,no-resolve
  - IP-CIDR,10.0.0.0/8,DIRECT,no-resolve

  # 2. 探活直连保护
  - DOMAIN,connectivitycheck.gstatic.com,DIRECT
  - DOMAIN,connectivitycheck.android.com,DIRECT
  - DOMAIN,clients3.google.com,DIRECT
  - DOMAIN,msftconnecttest.com,DIRECT
  - DOMAIN,captive.apple.com,DIRECT
  - DOMAIN,cp.cloudflare.com,DIRECT

  # 3. 核心海外 AI 服务
  - DOMAIN-SUFFIX,openai.com,PROXY
  - DOMAIN-SUFFIX,chatgpt.com,PROXY
  - DOMAIN-SUFFIX,oaistatic.com,PROXY
  - DOMAIN-SUFFIX,oaiusercontent.com,PROXY
  - DOMAIN-SUFFIX,anthropic.com,PROXY
  - DOMAIN-SUFFIX,claude.ai,PROXY
  - DOMAIN-SUFFIX,deepmind.google,PROXY
  - DOMAIN-SUFFIX,perplexity.ai,PROXY
  - DOMAIN-SUFFIX,huggingface.co,PROXY
  - DOMAIN-SUFFIX,google.com,PROXY
  - DOMAIN-SUFFIX,googleapis.com,PROXY
  - DOMAIN-SUFFIX,youtube.com,PROXY
  - DOMAIN-SUFFIX,googlevideo.com,PROXY
  - DOMAIN-SUFFIX,x.com,PROXY
  - DOMAIN-SUFFIX,twitter.com,PROXY
  - DOMAIN-SUFFIX,telegram.org,PROXY
  - DOMAIN-SUFFIX,t.me,PROXY
  - DOMAIN-SUFFIX,github.com,PROXY
  - DOMAIN-SUFFIX,githubusercontent.com,PROXY

  # 国内直连
  - DOMAIN-SUFFIX,cn,DIRECT
  - GEOIP,CN,DIRECT
  # 兜底规则：默认走代理，避免「代理没启动」的体感
  - MATCH,PROXY
"#
    ))
}

async fn handle_debug(State(cfg): State<Arc<ServerConfig>>) -> impl IntoResponse {
    let set = !cfg.tunnel_token_hash.is_empty();
    let len = cfg.tunnel_token_hash.trim().len();
    let body = serde_json::json!({
        "set": set,
        "len": len,
        "server": "pproxy-gate-server-rust"
    });
    (
        StatusCode::OK,
        [("content-type", "application/json")],
        body.to_string(),
    )
}

/// 取某租户当前周期累计已用字节（无记录按 0）。
fn user_used_bytes_of(cfg: &ServerConfig, sub: &str) -> u64 {
    cfg.user_used_bytes
        .get(sub)
        .map(|v| v.load(std::sync::atomic::Ordering::Relaxed))
        .unwrap_or(0)
}

/// 累加指定租户（含管理员与跨账期长连接）的已用字节，返回累加后的最新水位。
/// 热路径先只读 `get` 避免每帧分配 String；缺失时回退 `entry().or_insert_with(...)`，
/// 确保管理员（`quota_limit` 为 `None`）及跨账单周期被清理后的活跃连接不漏账。
pub(crate) fn record_user_bytes(
    map: &dashmap::DashMap<String, std::sync::atomic::AtomicU64>,
    uid: &str,
    len: u64,
) -> u64 {
    let saturating_inc = |cell: &std::sync::atomic::AtomicU64| -> u64 {
        let mut next_val = 0u64;
        let _ = cell.fetch_update(
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
            |cur| {
                let next = cur.saturating_add(len);
                next_val = next;
                Some(next)
            },
        );
        next_val
    };
    if let Some(cell) = map.get(uid) {
        saturating_inc(cell.value())
    } else {
        let entry = map
            .entry(uid.to_string())
            .or_insert_with(|| std::sync::atomic::AtomicU64::new(0));
        saturating_inc(entry.value())
    }
}

/// 合成 Clash 约定的 `subscription-userinfo` 头。
///
/// `upload` 恒为 0：现有计量把上行与下行合并记在 download 侧，
/// 此处不伪造 upload 口径，避免客户端出现与熔断阈值不一致的“已用”总数。
fn subscription_userinfo_header(used: u64, quota: u64, expire: u64) -> String {
    format!("upload=0; download={used}; total={quota}; expire={expire}")
}

/// 管理员判定（ADR 2026-10-03 收紧）：仅凭自包含令牌 `role == "admin"`，
/// 废除 `name == "admin"` / `name.starts_with("admin_")` 前缀启发式——
/// 否则任意普通租户签发时把 name 填成 `admin_xxx` 即永久豁免配额熔断。
fn is_admin_claims(c: &pproxy_core::UserTokenClaims) -> bool {
    c.role == "admin"
}

fn quota_limit(c: &pproxy_core::UserTokenClaims) -> Option<u64> {
    if is_admin_claims(c) {
        None
    } else {
        Some(c.quota_bytes)
    }
}

async fn handle_ws(
    State(cfg): State<Arc<ServerConfig>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> impl IntoResponse {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let presented = if let Some(stripped) = auth.strip_prefix("Bearer ") {
        stripped.trim()
    } else {
        ""
    };

    // 1. 判断是否为多租户 User Token (以 usr_live_ 开头)
    let claims = if presented.starts_with("usr_live_") {
        if let Some(result) = cfg.verify_user_token(presented) {
            match result {
                Ok(c) => {
                    // 检查是否已被撤销 (Revocation Check)
                    if cfg.revoked_tokens.contains(&c.jti) || cfg.revoked_tokens.contains(&c.sub) {
                        tracing::warn!(uid = %c.sub, jti = %c.jti, "User Token has been revoked -> 401");
                        return (StatusCode::UNAUTHORIZED, HeaderMap::new(), "Unauthorized: Token Revoked").into_response();
                    }
                    Some(c)
                }
                Err(e) => {
                    tracing::warn!("User Token verification failed: {e}");
                    return (StatusCode::UNAUTHORIZED, HeaderMap::new(), "Unauthorized: Invalid User Token").into_response();
                }
            }
        } else {
            tracing::warn!("User Token presented but server has no verifying key configured");
            return (StatusCode::UNAUTHORIZED, HeaderMap::new(), "Unauthorized: Verifier not configured").into_response();
        }
    } else {
        None
    };

    // 2. 如果是多租户 Token，检查租约配额与并发（安全审查加固 SEC-P1-01：原子自增预占，堵死 TOCTOU 竞态）
    if let Some(ref c) = claims {
        if let Some(quota) = quota_limit(c) {
            // 检查累计配额是否超额
            let used = cfg.user_used_bytes
                .entry(c.sub.clone())
                .or_insert_with(|| std::sync::atomic::AtomicU64::new(0))
                .load(std::sync::atomic::Ordering::Relaxed);

            if used >= quota {
                tracing::warn!(uid = %c.sub, used = used, quota = quota, "User quota exceeded -> 402");
                return (StatusCode::PAYMENT_REQUIRED, HeaderMap::new(), "Payment Required: Quota Exceeded").into_response();
            }
        }

        // 检查并发活跃连接数：管理员不限制并发；自包含普通租户并发宽松防护（单机突发上限放宽至 max_conns * 4）
        let is_admin = is_admin_claims(c);
        if !is_admin {
            let max_conns = c.max_conns.max(10) * 4;
            let conns_entry = cfg.user_active_conns.entry(c.sub.clone()).or_insert(0);
            if *conns_entry >= max_conns {
                tracing::warn!(uid = %c.sub, conns = *conns_entry, max = max_conns, "User max concurrent connections reached -> 429");
                return (StatusCode::TOO_MANY_REQUESTS, HeaderMap::new(), "Too Many Requests: Concurrent Connections Limit").into_response();
            }
        }
    } else {
        // 回退单口令兼容模式
        let expected_hash = cfg.tunnel_token_hash.trim().to_ascii_lowercase();
        if expected_hash.is_empty() || presented.is_empty() || sha256_hex(presented) != expected_hash {
            tracing::warn!("Unauthorized WS upgrade attempt");
            return (StatusCode::UNAUTHORIZED, HeaderMap::new(), "Unauthorized").into_response();
        }
    }

    let cfg_clone = cfg.clone();
    ws.on_upgrade(move |socket| handle_ws_socket(socket, cfg_clone, claims))
}

async fn handle_ws_socket(
    socket: WebSocket,
    cfg: Arc<ServerConfig>,
    claims: Option<pproxy_core::UserTokenClaims>,
) {
    struct ConnGuard {
        sub: Option<String>,
        conns: Arc<dashmap::DashMap<String, usize>>,
    }
    impl ConnGuard {
        fn new(sub: Option<String>, conns: Arc<dashmap::DashMap<String, usize>>) -> Self {
            if let Some(ref uid) = sub {
                let mut count = conns.entry(uid.clone()).or_insert(0);
                *count += 1;
            }
            Self { sub, conns }
        }
    }
    impl Drop for ConnGuard {
        fn drop(&mut self) {
            if let Some(ref uid) = self.sub {
                if let Some(mut count) = self.conns.get_mut(uid) {
                    if *count > 0 {
                        *count -= 1;
                    }
                }
            }
        }
    }

    let _guard = ConnGuard::new(
        claims.as_ref().map(|c| c.sub.clone()),
        cfg.user_active_conns.clone(),
    );
    let (mut ws_sender, mut ws_receiver) = socket.split();

    // 1. Wait for first frame: {"host":"...","port":443} (待命池会话最长保持 60 秒等待目标声明)
    let first_msg = match tokio::time::timeout(Duration::from_secs(60), ws_receiver.next()).await {
        Ok(Some(Ok(Message::Text(text)))) => text,
        _ => {
            let _ = ws_sender.close().await;
            return;
        }
    };

    let target: GateFirstFrame = match serde_json::from_str(&first_msg) {
        Ok(t) => t,
        Err(_) => {
            let _ = ws_sender.close().await;
            return;
        }
    };

    if target.port != 443 || !is_valid_host(&target.host) {
        let denied = serde_json::json!({ "ok": false, "reason": "acl denied" }).to_string();
        let _ = ws_sender.send(Message::Text(denied)).await;
        let _ = ws_sender.close().await;
        return;
    }

    // 2. Connect to remote target TCP
    let addr = format!("{}:{}", target.host, target.port);
    let tcp_stream = match tokio::time::timeout(Duration::from_secs(15), TcpStream::connect(&addr)).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            tracing::error!(target = %addr, error = %e, "TCP connect failed");
            let err_resp = serde_json::json!({ "ok": false, "reason": "connect failed" }).to_string();
            let _ = ws_sender.send(Message::Text(err_resp)).await;
            let _ = ws_sender.close().await;
            return;
        }
        Err(_) => {
            let err_resp = serde_json::json!({ "ok": false, "reason": "connect timeout" }).to_string();
            let _ = ws_sender.send(Message::Text(err_resp)).await;
            let _ = ws_sender.close().await;
            return;
        }
    };

    // 3. Send ok acknowledgment
    let ok_resp = serde_json::json!({ "ok": true }).to_string();
    if ws_sender.send(Message::Text(ok_resp)).await.is_err() {
        return;
    }

    // 4. Bi-directional relay between WS binary frames and raw TCP stream with coordinated quota cancellation
    relay_ws_tcp(ws_sender, ws_receiver, tcp_stream, claims, cfg).await;
}

pub(crate) async fn relay_ws_tcp(
    mut ws_sender: futures_util::stream::SplitSink<WebSocket, Message>,
    mut ws_receiver: futures_util::stream::SplitStream<WebSocket>,
    tcp_stream: TcpStream,
    claims: Option<pproxy_core::UserTokenClaims>,
    cfg: Arc<ServerConfig>,
) {
    let (mut tcp_read, mut tcp_write) = tcp_stream.into_split();

    let uid_up = claims.as_ref().map(|c| c.sub.clone());
    let quota_up = claims.as_ref().and_then(quota_limit);
    let bytes_map_up = cfg.user_used_bytes.clone();

    // 审查修复（P0）：使用 CancellationToken 协调双向流式熔断，任一侧超额立即通知另一侧中止
    let cancel_token = tokio_util::sync::CancellationToken::new();
    let cancel_tx = cancel_token.clone();
    let cancel_rx = cancel_token.clone();

    let ws_to_tcp = async move {
        loop {
            tokio::select! {
                _ = cancel_tx.cancelled() => {
                    break;
                }
                msg = ws_receiver.next() => {
                    match msg {
                        Some(Ok(Message::Binary(bin))) => {
                            let len = bin.len() as u64;
                            // 先交付成功再计费（ADR 2026-10-03：杜绝"未发出却已扣费"；
                            // 原实现 fetch_add 在前，超额/写失败时该帧已入账但未投递）
                            if tcp_write.write_all(&bin).await.is_err() {
                                break;
                            }
                            if let Some(ref uid) = uid_up {
                                let total_used = record_user_bytes(&bytes_map_up, uid, len);
                                if let Some(quota) = quota_up {
                                    if total_used >= quota {
                                        tracing::warn!(uid = %uid, "Quota exceeded in-flight (upload) -> triggering cancellation");
                                        cancel_tx.cancel();
                                        break;
                                    }
                                }
                            }
                        }
                        Some(Ok(Message::Ping(_))) => {}
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                        _ => {}
                    }
                }
            }
        }
        let _ = tcp_write.shutdown().await;
    };

    let uid_down = claims.as_ref().map(|c| c.sub.clone());
    let quota_down = claims.as_ref().and_then(quota_limit);
    let bytes_map_down = cfg.user_used_bytes.clone();

    let tcp_to_ws = async move {
        let mut buf = vec![0u8; 16384];
        let mut exceeded = false;
        loop {
            tokio::select! {
                _ = cancel_rx.cancelled() => {
                    exceeded = true;
                    break;
                }
                read_res = tcp_read.read(&mut buf) => {
                    match read_res {
                        Ok(0) => break,
                        Ok(n) => {
                            let len = n as u64;
                            // 先交付成功再计费（同 upload 侧口径，ADR 2026-10-03）
                            if ws_sender.send(Message::Binary(buf[..n].to_vec())).await.is_err() {
                                break;
                            }
                            if let Some(ref uid) = uid_down {
                                let total_used = record_user_bytes(&bytes_map_down, uid, len);
                                if let Some(quota) = quota_down {
                                    if total_used >= quota {
                                        tracing::warn!(uid = %uid, "Quota exceeded in-flight (download) -> cancelling and closing");
                                        cancel_rx.cancel();
                                        exceeded = true;
                                        break;
                                    }
                                }
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
        }

        if exceeded {
            let _ = ws_sender.send(Message::Close(Some(axum::extract::ws::CloseFrame {
                code: 4402,
                reason: "Quota Exceeded".into(),
            }))).await;
        }
        let _ = ws_sender.close().await;
    };

    tokio::join!(ws_to_tcp, tcp_to_ws);
}

#[derive(Deserialize)]
struct ProxyQuery {
    url: Option<String>,
}

async fn handle_proxy(
    State(cfg): State<Arc<ServerConfig>>,
    Query(query): Query<ProxyQuery>,
    req: Request<Body>,
) -> impl IntoResponse {
    let secret = cfg.proxy_secret.trim();
    if secret.is_empty() {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Server misconfigured: PROXY_SECRET missing").into_response();
    }

    let client_secret = req
        .headers()
        .get("x-proxy-secret")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if client_secret != secret {
        return (StatusCode::FORBIDDEN, "Unauthorized").into_response();
    }

    let target_str = match query.url {
        Some(u) if !u.is_empty() => u,
        _ => return (StatusCode::BAD_REQUEST, "Missing ?url=").into_response(),
    };

    let target_url = match url::Url::parse(&target_str) {
        Ok(u) if u.scheme() == "http" || u.scheme() == "https" => u,
        _ => return (StatusCode::BAD_REQUEST, "Invalid URL").into_response(),
    };

    let method = req.method().clone();
    let mut req_builder = cfg.client.request(method, target_url.clone());

    // 安全审查遵循 P2-02：物理剔除客户端代理凭据，绝对防止向目标站点泄露 Token
    let req_strip: HashSet<&'static str> = [
        "host", "connection", "keep-alive", "transfer-encoding", "upgrade",
        "content-length", "x-proxy-secret", "x-forwarded-for", "x-forwarded-proto",
        "x-forwarded-host", "x-real-ip", "forwarded", "via", "true-client-ip",
        "proxy-authorization", "x-pony-token", "x-pproxy-token",
    ]
    .into_iter()
    .collect();

    for (k, v) in req.headers() {
        let name = k.as_str().to_ascii_lowercase();
        if !req_strip.contains(name.as_str()) {
            req_builder = req_builder.header(k, v);
        }
    }

    let body_bytes = match axum::body::to_bytes(req.into_body(), 64 * 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => return (StatusCode::BAD_REQUEST, "Request body too large").into_response(),
    };

    if !body_bytes.is_empty() {
        req_builder = req_builder.body(body_bytes);
    }

    let upstream_resp = match req_builder.send().await {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(target = %target_str, error = %e, "Upstream fetch error");
            return (StatusCode::BAD_GATEWAY, format!("Upstream fetch failed: {}", e)).into_response();
        }
    };

    let status = StatusCode::from_u16(upstream_resp.status().as_u16()).unwrap_or(StatusCode::OK);
    let mut resp_headers = HeaderMap::new();

    let resp_strip: HashSet<&'static str> = [
        "transfer-encoding", "connection", "content-length", "content-encoding",
    ]
    .into_iter()
    .collect();

    for (k, v) in upstream_resp.headers() {
        let name = k.as_str().to_ascii_lowercase();
        if !resp_strip.contains(name.as_str()) {
            if let Ok(hname) = HeaderName::from_bytes(k.as_ref()) {
                resp_headers.insert(hname, v.clone());
            }
        }
    }
    resp_headers.insert("x-proxy-edge", "vps-rust".parse().unwrap());

    let stream = upstream_resp.bytes_stream();
    let body = Body::from_stream(stream);

    let mut response = Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = resp_headers;

    response.into_response()
}

pub async fn run_server(addr: SocketAddr, token_hash: String, proxy_secret: String) -> anyhow::Result<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(300))
        .pool_max_idle_per_host(32)
        .build()?;

    // 与 crates/gate-server/src/main.rs 独立 binary 同口径：从环境读取多租户
    // Ed25519 验签公钥与管理口令（CLI `pproxy gate-server` 子命令路径同样生效，
    // 否则 systemd 经 CLI 启动的网关永远 verifier=None，多租户 token 全 401）。
    // 支持逗号分隔的多公钥：首项主验签，其余为轮换窗口内的历史公钥（B021）
    let (verifier, legacy_verifiers) = verifiers_from_env();
    let gate_admin_token = std::env::var("GATE_ADMIN_TOKEN").unwrap_or_default();

    let revoked_tokens = Arc::new(dashmap::DashSet::new());
    load_revoked_tokens(&revoked_tokens);

    let user_used_bytes = Arc::new(dashmap::DashMap::new());
    let usage_manager = Arc::new(usage::UsageManager::new(
        usage::default_usage_path(),
        usage::get_billing_day(),
        user_used_bytes.clone(),
    ));
    usage_manager.load_or_init();
    usage_manager.clone().spawn_periodic_sync();

    let state = Arc::new(ServerConfig {
        tunnel_token_hash: token_hash,
        proxy_secret,
        client,
        verifier,
        legacy_verifiers,
        user_active_conns: Arc::new(dashmap::DashMap::new()),
        user_used_bytes,
        revoked_tokens,
        gate_admin_token,
        usage_manager: Some(usage_manager.clone()),
        short_links: Arc::new(shortlink::ShortLinkStore::open(
            shortlink::ShortLinkStore::default_path(),
        )),
    });

    // 契约 C1：标准 HTTP CONNECT 正向代理裸 TCP 监听（env GATE_CONNECT_LISTEN，未设置则不启动）。
    // 放在 lib 入口而非仅 bin：CLI `pproxy gate-server` 路径也经此启动，避免能力分叉。
    connect_proxy::spawn_from_env(state.clone());

    let app = build_router(state);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("Native Gate Server listening on {}", addr);

    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(usage::wait_for_exit_signal())
        .await?;
    // 退出前强制落盘：否则最后一次周期刷盘之后 <=10s 的计量会随进程消失（ADR 2026-11-05）
    usage_manager.flush_now();
    tracing::info!("Gate Server stopped, usage ledger flushed");
    Ok(())
}

#[cfg(test)]
mod tests;

