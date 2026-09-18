//! SSE 短期票据（jwt 鉴权模式下 EventSource 无法带 Authorization header 的解法）。
//!
//! 浏览器原生 `EventSource` 不能设请求头，故 jwt 模式下 collab/events 两条 SSE 会 401。
//! 方案：客户端先用带 header 的普通 POST（正常验签）换一张**短期** JWT 票据，再把票据
//! 作为查询参数拼进 SSE URL（`?ticket=xxx`）。auth 中间件在 `Authorization` 头缺失时，
//! 对 SSE 白名单路径接受 `?ticket=`：验签→未过期→用票据里的身份建租户 scope 放行。
//!
//! **R4.3 多副本化**（技术债 008②，2026-09-03）：票据从「进程内 HashMap 一次性表」改为
//! **域分隔派生密钥签发的自包含 JWT**——任意副本都能核销任意副本签的票（无共享状态）：
//!
//! - 派生密钥 `secret + ":sse-ticket"`（HS256）：与用户 JWT 的密钥**域分隔**——票据塞
//!   `Authorization` 调业务端点、用户 JWT 塞 `?ticket=` 连 SSE，均因密钥不同验签必败
//!   （防 token confusion 双向）。
//! - **三态签发**：off 模式返回占位票据 `"off"`（中间件 off 不消费票据，前端统一走
//!   「先铸票再连」一条路径）；jwt+HS256 正常签发；jwt 缺 secret / RS256 → 500 带指引
//!   （票据机制依赖对称密钥派生，RS256 部署需改 HS256 或前置网关）。
//! - TTL 短（默认 60s）。**放弃单次消费**（R4 方案审查拍板）：consume 是同步 fn 指针挂不进
//!   async GETDEL，且票据只授予只读 SSE 流——60s 重放窗口内同票重连可接受（低危；
//!   「用户 JWT 绝不进 URL / 访问日志」的约束不变，票据本身仍是随机 jti 的自包含串）。

use axum::Json;
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::resp::{ApiResp, FlowError, Result};
use crate::tenant::{TenantCtx, current_roles, current_tenant, current_user};

/// 票据存活 TTL（秒）——只够客户端拿到后立刻发起 SSE 连接。
const TICKET_TTL_SECS: i64 = 60;

/// off 模式占位票据（中间件 off 模式不消费票据，此值仅供前端拼 URL 统一路径）。
const OFF_TICKET: &str = "off";

/// 派生密钥域分隔后缀（与用户 JWT 密钥隔离，防 token confusion 双向）。
const TICKET_KEY_SUFFIX: &str = ":sse-ticket";

/// 票据 claim 壳（绑定签发时的身份；核销时还原 TenantCtx）。
#[derive(Debug, Serialize, Deserialize)]
struct TicketClaims {
    /// 票据 id（uuid v4；随机不透明，仅观测定位用，不参与校验语义）。
    jti: String,
    /// 租户。
    tenant: String,
    /// 用户（可空——服务调用等无用户身份）。
    #[serde(default)]
    user: Option<String>,
    /// 角色。
    #[serde(default)]
    roles: Vec<String>,
    /// 过期时刻（epoch 秒）。
    exp: i64,
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

/// 派生票据密钥（与用户 JWT 的签名密钥域分隔）。
fn derive_ticket_secret(secret: &str) -> String {
    format!("{secret}{TICKET_KEY_SUFFIX}")
}

/// 铸/核销票据所需的鉴权配置态（`[auth]` 段三态判定，键名对齐 engine-kit `JwtAuthConfig::load`）。
enum TicketKey {
    /// off 模式（含 ConfigManager 未初始化的单测/工具形态，对齐中间件口径）。
    Off,
    /// jwt + HS256 + 有 secret：可签发/核销。
    Hs256(String),
    /// jwt 但不可签（缺 secret / RS256）：铸票 500（原因进错误信息）。
    Unavailable(String),
}

fn ticket_key() -> TicketKey {
    let get = |key: &str| {
        cmx_utils::ConfigManager::try_global()
            .and_then(|cm| cm.get_string(key).ok())
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let is_jwt = get("auth.mode")
        .map(|m| m.eq_ignore_ascii_case("jwt"))
        .unwrap_or(false);
    if !is_jwt {
        return TicketKey::Off;
    }
    if let Some(alg) = get("auth.jwt_alg")
        && !alg.eq_ignore_ascii_case("HS256")
    {
        return TicketKey::Unavailable(format!(
            "auth.jwt_alg={alg}：SSE 票据仅支持 HS256（域分隔派生对称密钥），\
             RS256 部署请改配 HS256 或经前置网关终结 EventSource 鉴权"
        ));
    }
    match get("auth.jwt_secret") {
        Some(secret) => TicketKey::Hs256(secret),
        None => TicketKey::Unavailable(
            "auth.mode=jwt 但缺 auth.jwt_secret——SSE 票据无法签发，请补配该密钥".into(),
        ),
    }
}

/// 用派生密钥签一张票据 JWT（核心纯函数，测试直调）。
fn mint_ticket_jwt(secret: &str, tenant: &str, user: Option<&str>, roles: &[String]) -> String {
    let claims = TicketClaims {
        jti: uuid::Uuid::new_v4().to_string(),
        tenant: tenant.to_string(),
        user: user.map(str::to_string),
        roles: roles.to_vec(),
        exp: now_secs() + TICKET_TTL_SECS,
    };
    encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(derive_ticket_secret(secret).as_bytes()),
    )
    .expect("HS256 编码不会失败（claims 全简单类型）")
}

/// 用派生密钥核销一张票据 JWT → 身份上下文（验签 / exp 校验失败 → None）。
fn take_ticket_jwt(secret: &str, jwt: &str) -> Option<TenantCtx> {
    // Validation::new(HS256) 默认锁定 alg=HS256（拒 none/RS256）+ validate_exp（leeway 60s）。
    let data = decode::<TicketClaims>(
        jwt,
        &DecodingKey::from_secret(derive_ticket_secret(secret).as_bytes()),
        &Validation::new(Algorithm::HS256),
    )
    .ok()?;
    let c = data.claims;
    Some(
        TenantCtx::new(c.tenant)
            .with_user(c.user)
            .with_roles(c.roles),
    )
}

/// `POST /flow/v1/sse/ticket`：走 auth 层（带 header 正常验签），铸一张绑定当前身份的短期票据。
///
/// 返回 `{ ticket, ttlMs }`。客户端应立刻用它拼进 SSE URL。off 模式下返回占位票据
/// （中间件不消费），使前端无需探测鉴权模式——统一走「先铸票再连 SSE」一条路径。
#[utoipa::path(
    post,
    path = "/api/flow/v1/sse/ticket",
    tag = "实时",
    summary = "SSE 一次性票据（EventSource 无法带 header 的解法）",
    request_body(content = Value, description = "无请求体（可省略 body）"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn issue_ticket() -> Result<Json<ApiResp<serde_json::Value>>> {
    let ticket = match ticket_key() {
        TicketKey::Off => OFF_TICKET.to_string(),
        TicketKey::Unavailable(reason) => return Err(FlowError::internal_error(reason)),
        TicketKey::Hs256(secret) => {
            mint_ticket_jwt(&secret, &current_tenant(), current_user().as_deref(), &current_roles())
        }
    };
    Ok(Json(ApiResp::ok(serde_json::json!({
        "ticket": ticket,
        "ttlMs": TICKET_TTL_SECS * 1000,
    }))))
}

/// 消费一张票据 → 身份上下文（auth 中间件在 header 缺失、路径为 SSE 白名单、query 带 ticket 时调）。
///
/// 自包含 JWT 核销：任意副本可核销任意副本签的票（多副本无共享状态）。验签 / 过期失败
/// → `None`（中间件维持 401）。**不做单次消费**——60s TTL 内同票可重连（见模块头声明）。
pub fn consume_ticket(ticket: &str) -> Option<TenantCtx> {
    match ticket_key() {
        TicketKey::Hs256(secret) => take_ticket_jwt(&secret, ticket),
        _ => None, // off 模式中间件不走票据分支；配置不可用时无从核销。
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 手搓一张用户 JWT（用户密钥直接签，模拟真实登录令牌）——用于域分隔反证。
    fn user_jwt(secret: &str) -> String {
        encode(
            &Header::new(Algorithm::HS256),
            &serde_json::json!({"sub": "u_x", "tenant": "tenantX", "exp": now_secs() + 600}),
            &EncodingKey::from_secret(secret.as_bytes()),
        )
        .unwrap()
    }

    #[test]
    fn mint_take_roundtrip() {
        let secret = "s3-roundtrip";
        let jwt = mint_ticket_jwt(secret, "tenantX", Some("u_x"), &["r1".into()]);
        let ctx = take_ticket_jwt(secret, &jwt).expect("同密钥核销应成功");
        assert_eq!(ctx.tenant, "tenantX");
        assert_eq!(ctx.user.as_deref(), Some("u_x"));
        assert_eq!(ctx.roles, vec!["r1".to_string()]);
    }

    #[test]
    fn domain_separation_rejects_user_jwt_as_ticket() {
        // 用户 JWT（用户密钥签）塞进 ?ticket= → 派生密钥验签必败（防 token confusion 正向）。
        let secret = "s3-domain";
        assert!(
            take_ticket_jwt(secret, &user_jwt(secret)).is_none(),
            "用户 JWT 不应能当票据消费"
        );
    }

    #[test]
    fn ticket_not_acceptable_as_user_jwt() {
        // 反向域分隔：用「恰好等于派生密钥」之外的任意密钥（含等于派生串的异常配置）
        // 核销票据都必败；等价论证「票据塞 Authorization 调业务端点」时业务侧用用户
        // 密钥验签同样失败。
        let secret = "s3-domain-rev";
        let jwt = mint_ticket_jwt(secret, "t", None, &[]);
        assert!(
            take_ticket_jwt(&format!("{secret}{TICKET_KEY_SUFFIX}"), &jwt).is_none(),
            "票据被「派生串本身当用户密钥」的配置二次派生后应验签失败（双向域分隔）"
        );
        assert!(take_ticket_jwt("wrong-secret", &jwt).is_none());
    }

    #[test]
    fn replay_within_ttl_is_allowed() {
        // 行为锁定：放弃单次消费——60s TTL 内同票可重连（多副本重连/重试语义）。
        let secret = "s3-replay";
        let jwt = mint_ticket_jwt(secret, "tenantX", None, &[]);
        assert!(take_ticket_jwt(secret, &jwt).is_some(), "首次核销应成功");
        assert!(
            take_ticket_jwt(secret, &jwt).is_some(),
            "TTL 内二次核销也应成功（重放窗口声明）"
        );
    }

    #[test]
    fn expired_ticket_rejected() {
        // 手搓一张已过期票（exp 超出默认 leeway 60s）→ 核销失败。
        let secret = "s3-expired";
        let claims = TicketClaims {
            jti: "j-exp".into(),
            tenant: "t".into(),
            user: None,
            roles: vec![],
            exp: now_secs() - 120,
        };
        let jwt = encode(
            &Header::new(Algorithm::HS256),
            &claims,
            &EncodingKey::from_secret(derive_ticket_secret(secret).as_bytes()),
        )
        .unwrap();
        assert!(take_ticket_jwt(secret, &jwt).is_none(), "过期票应拒绝");
    }

    #[test]
    fn wrong_secret_rejected() {
        let jwt = mint_ticket_jwt("secret-a", "t", None, &[]);
        assert!(
            take_ticket_jwt("secret-b", &jwt).is_none(),
            "不同部署密钥的票据不应互通"
        );
    }
}
