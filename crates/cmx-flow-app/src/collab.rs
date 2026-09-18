//! 设计器协同 M1（感知 + 防冲突）+ M2（对象级属性合并）——R4.4 起支持多副本（技术债 008③）。
//!
//! 与 [`crate::events`]（生命周期 `FlowEvent` 闭合 enum）解耦：本模块自持一条独立的进程内
//! `tokio::broadcast` 通道 + 自由 JSON payload，只服务**设计态协同**（谁在线 / 谁选中哪个节点 /
//! 草稿被谁保存了 / 谁改了哪个节点的属性）。SSE 按 `(tenant, defKey)` 过滤——补上 events.rs 只按
//! tenant 过滤的缺口，使「只有同一草稿的编辑者互相收到对方的在场/选中/编辑」。
//!
//! - **M1 感知**：presence 会话 + **sweep-on-read**（构 roster 时剔除超 TTL 的会话，免后台任务）。
//!   远端选中高亮。
//! - **M1 防冲突**：草稿保存乐观锁（`updated_at` 当 etag，冲突走 `draft.saved` 通知 + 前端确认框）。
//! - **M2 对象级合并**：一端改节点属性即经 `/design/op` 广播 `op` 事件，服务端盖 per-(tenant,defKey)
//!   单调 seq；另一端就地 `updateProperties` 合并（对象级 LWW：同元素同属性只应用更大 seq）。结构级
//!   增删/移动留 M3。
//!
//! **多副本外置**（R4.4，2026-09-03；`[redis]` 配置后自动启用，未配置维持进程内现状）：
//! - **seq → Redis INCR**（`cmx:flow:collab:seq:{tenant}:{defKey}`，持久）——根治跨副本 seq 重复；
//!   Redis 瞬断降级进程内计数（warn，跨副本单调性窗口）。传输丢失仍 at-most-once（SSE 语义不变）。
//! - **presence → Redis HASH**（`cmx:flow:collab:presence:{tenant}:{defKey}`，field=sessionId，
//!   value=StoredPresence JSON；桶 EXPIRE 60s 兜底清理 + 读侧过滤超 TTL 会话 + 惰性 hdel）——
//!   任一副本上的 roster 是全集群视图。
//! - **广播收敛 [`publish`]**：本地 BUS 一份 + Redis 频道 `cmx:flow:collab:{tenant}:{defKey}`
//!   载荷 `{src, event}`；`psubscribe cmx:flow:collab:*` 桥 src 跳过自身 + inject——发布方本地
//!   订阅者只收一份（对齐 events.rs SSE 桥语义）。
//!
//! **切换语义声明**：启用/禁用 `[redis]` 是部署事件——切换瞬间 presence 两态不迁移（内存态/Redis
//! 态各一份，超 TTL 自然消亡）、seq 若 Redis 侧清零会与内存计数重叠（仅影响 M2 LWW 判据，建议无
//! 编辑会话期切换）。

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::Json;
use axum::extract::Query;
use axum::response::sse::{Event, KeepAlive, Sse};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::{Stream, StreamExt};

use crate::resp::{ApiResp, Result};
use crate::tenant::{current_tenant, current_user};

/// 事件总线容量（满则最老被丢，SSE 侧忽略 Lagged 继续）。
const BUS_CAPACITY: usize = 512;
/// presence 会话存活 TTL（秒）；心跳周期约 10s，故 25s 容两次丢失。
const PRESENCE_TTL_SECS: i64 = 25;
/// presence Redis HASH 桶兜底 TTL（秒）——比会话 TTL 宽松，防整桶泄漏（读侧过滤已保证不出 roster）。
const PRESENCE_BUCKET_TTL_SECS: u64 = 60;

/// 协同跨副本频道前缀（per-草稿频道 `cmx:flow:collab:{tenant}:{defKey}`；桥 psubscribe 该 pattern）。
pub const COLLAB_CHANNEL_PREFIX: &str = "cmx:flow:collab:";
/// 协同频道 psubscribe pattern（注意不能与 seq/presence key 撞前缀——频道与 key 空间独立，天然不撞）。
pub const COLLAB_CHANNEL_PATTERN: &str = "cmx:flow:collab:*";

/// 协同事件（自由 payload；SSE 按 tenant+defKey 过滤）。
///
/// `Deserialize`：跨副本桥订阅侧需从 Redis 载荷还原（R4.4）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollabEvent {
    /// 事件名：`presence`（roster 快照）| `draft.saved`（草稿被保存）| `op`（M2 属性合并）。
    pub kind: String,
    pub tenant: String,
    pub def_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    /// presence: `{roster:[…]}`；draft.saved: `{updatedAt}`；op: `{seq,origin,op,elementId,props}`。
    pub payload: Value,
    /// 事件时间 RFC3339。
    pub at: String,
}

/// 桥载荷：事件 + 发出节点（订阅方跳过自己发的——发布方本地已 send 过，防重复/回环）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CollabBridgeMsg {
    src: String,
    event: CollabEvent,
}

static BUS: OnceLock<broadcast::Sender<CollabEvent>> = OnceLock::new();
fn bus() -> &'static broadcast::Sender<CollabEvent> {
    BUS.get_or_init(|| broadcast::channel(BUS_CAPACITY).0)
}

/// Redis 缓存句柄（未启用 [redis] → None = 单副本内存模式）。
fn cache() -> Option<&'static Arc<cmx_buffer::CacheManager>> {
    cmx_buffer::GlobalCacheManager::try_get()
}

/// 广播一条协同事件（无订阅者则静默丢）。供本模块及 handler（draft.saved）调用。
///
/// 多副本收敛入口（R4.4）：本地 BUS 一份 + Redis 启用时发 `{src, event}` 到 per-草稿频道——
/// 远端副本经 psubscribe 桥注入；发布方自己收到回环被 src 去重拦下（本地订阅者只收一份）。
pub fn publish(ev: CollabEvent) {
    // 本地优先：Redis 挂了本地订阅者仍可收到（降级为单副本行为）。
    let _ = bus().send(ev.clone());
    if let Some(cm) = cache() {
        let channel = format!("{COLLAB_CHANNEL_PREFIX}{}:{}", ev.tenant, ev.def_key);
        let msg = CollabBridgeMsg {
            src: crate::def_invalidate::node_id().to_string(),
            event: ev,
        };
        tokio::spawn(async move {
            if let Err(e) = cm.pubsub().publish_json(&channel, &msg).await {
                tracing::warn!(error = %e, "协同事件跨节点转发失败（本节点订阅者不受影响）");
            }
        });
    }
}

/// 注入一条远端协同事件到本地总线（psubscribe 桥回调用）。
fn inject(ev: CollabEvent) {
    let _ = bus().send(ev);
}

/// 订阅协同总线（SSE handler 与集成测试共用）。
pub fn subscribe() -> broadcast::Receiver<CollabEvent> {
    bus().subscribe()
}

/// 便捷构造 + 广播 draft.saved（handler 保存成功后调）。
pub fn publish_draft_saved(def_key: &str, user: Option<String>, updated_at: &str) {
    publish(CollabEvent {
        kind: "draft.saved".into(),
        tenant: current_tenant(),
        def_key: def_key.to_string(),
        user,
        payload: json!({ "updatedAt": updated_at }),
        at: now_rfc3339(),
    });
}

// ───────────────────────── op-log 序列（M2 对象级合并） ─────────────────────────
//
// M2 = 对象级实时合并：一端改节点属性（bpmn-js updateProperties）即广播一条 `op`，另一端在
// 画布上就地 applyProperties（echo-guard 防回声）。为让多端「同键后写覆盖先写」有稳定判据，
// 每条 op 由服务端盖一个 **per-(tenant,defKey) 单调递增 seq**——接收端只应用 seq 更大的同元素同属性
// 变更（对象级 LWW，对齐报表 B 档 op_log 的 last-writer 语义）。R4.4 起 Redis 启用时 seq 走
// Redis INCR（跨副本全局单调）；未启用维持进程内计数器（单副本）。结构级增删/移动留 M3。

/// (tenant, defKey) → 下一个 op seq（单副本内存形态；Redis 分支见 [`next_seq`]）。
type SeqMap = HashMap<(String, String), u64>;
static OP_SEQ: OnceLock<Mutex<SeqMap>> = OnceLock::new();
fn op_seq() -> &'static Mutex<SeqMap> {
    OP_SEQ.get_or_init(|| Mutex::new(HashMap::new()))
}

/// seq 的 Redis key（**不带 `cmx:` 前缀**——cmx-buffer ops 层自动加统一前缀，实际 key 为
/// `cmx:flow:collab:seq:{tenant}:{defKey}`，与协同频道名视觉一致）。
fn seq_key(tenant: &str, def_key: &str) -> String {
    format!("flow:collab:seq:{tenant}:{def_key}")
}

/// 取下一个 op seq：Redis INCR（多副本全局单调）优先，未启用/瞬断降级进程内计数。
/// pub 供 Redis 门控测试直调。
pub async fn next_seq(tenant: &str, def_key: &str) -> u64 {
    if let Some(cm) = cache() {
        match cm.ops().incr(&seq_key(tenant, def_key), 1).await {
            Ok(n) if n > 0 => return n as u64,
            Ok(_) => {} // INCR 不返回 0；防御性落到内存分支。
            Err(e) => tracing::warn!(
                error = %e, tenant, def_key,
                "collab seq Redis INCR 失败，降级进程内计数（跨副本单调性窗口）"
            ),
        }
    }
    let mut m = op_seq().lock().unwrap();
    let e = m.entry((tenant.to_string(), def_key.to_string())).or_insert(0);
    *e += 1;
    *e
}

// ───────────────────────── presence 注册表（内存形态 + Redis HASH 形态） ─────────────────────────

/// 一个编辑会话的在场信息（内存形态；`last_seen` 序列化省略——仅服务端 sweep 用）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Presence {
    session_id: String,
    user: String,
    color: String,
    /// 当前选中的元素 bpmn id（远端高亮用）。
    #[serde(skip_serializing_if = "Option::is_none")]
    selection: Option<String>,
    /// 最近心跳（epoch 秒）。
    #[serde(skip)]
    last_seen: i64,
}

/// presence 的可序列化存储形态（Redis HASH field 值；F11——内存形态 last_seen 是 `#[serde(skip)]`
/// 不可反序列化，外置存储单拆一份全字段形态）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredPresence {
    pub session_id: String,
    pub user: String,
    pub color: String,
    #[serde(default)]
    pub selection: Option<String>,
    pub last_seen: i64,
}

impl From<&Presence> for StoredPresence {
    fn from(p: &Presence) -> Self {
        Self {
            session_id: p.session_id.clone(),
            user: p.user.clone(),
            color: p.color.clone(),
            selection: p.selection.clone(),
            last_seen: p.last_seen,
        }
    }
}

impl StoredPresence {
    /// 还原内存形态。
    fn to_presence(&self) -> Presence {
        Presence {
            session_id: self.session_id.clone(),
            user: self.user.clone(),
            color: self.color.clone(),
            selection: self.selection.clone(),
            last_seen: self.last_seen,
        }
    }
}

/// (tenant, defKey) → sessionId → Presence（单副本内存形态）。
type Registry = HashMap<(String, String), HashMap<String, Presence>>;
static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
fn registry() -> &'static Mutex<Registry> {
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// presence HASH 的 Redis key（同 [`seq_key`]——ops 层自动加 `cmx:` 前缀）。
fn presence_key(tenant: &str, def_key: &str) -> String {
    format!("flow:collab:presence:{tenant}:{def_key}")
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}
fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// 由 user 派生稳定色（CVD-safe 调色板，hash 取模；同人同色跨会话一致）。
fn color_for(user: &str) -> String {
    const PALETTE: &[&str] = &[
        "#2a78d6", "#eb6834", "#1baf7a", "#eda100", "#e87ba4", "#4a3aa7", "#008300", "#e34948",
    ];
    let h = user.bytes().fold(0u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
    PALETTE[(h as usize) % PALETTE.len()].to_string()
}

/// roster 排序（user → sessionId，稳定展示）。
fn sort_roster(mut v: Vec<Presence>) -> Vec<Presence> {
    v.sort_by(|a, b| a.user.cmp(&b.user).then(a.session_id.cmp(&b.session_id)));
    v
}

/// 构 roster（**内存形态**：sweep-on-build 剔除超 TTL 会话；空桶移除）。返回排序快照。
fn build_roster(tenant: &str, def_key: &str) -> Vec<Presence> {
    let mut reg = registry().lock().unwrap();
    let key = (tenant.to_string(), def_key.to_string());
    let cutoff = now_secs() - PRESENCE_TTL_SECS;
    let mut out = Vec::new();
    if let Some(bucket) = reg.get_mut(&key) {
        bucket.retain(|_, p| p.last_seen >= cutoff);
        out = bucket.values().cloned().collect();
        if bucket.is_empty() {
            reg.remove(&key);
        }
    }
    sort_roster(out)
}

/// 扫 Redis HASH：返回（存活会话, 待清理 field）——读侧过滤超 TTL + 惰性清理脏/过期 field。
/// pub 供 Redis 门控测试直调；Redis 未启用返回空。
pub async fn redis_scan(tenant: &str, def_key: &str) -> (Vec<StoredPresence>, Vec<String>) {
    let Some(cm) = cache() else {
        return (Vec::new(), Vec::new());
    };
    let cutoff = now_secs() - PRESENCE_TTL_SECS;
    let mut alive = Vec::new();
    let mut expired = Vec::new();
    match cm.hash().hgetall(&presence_key(tenant, def_key)).await {
        Ok(fields) => {
            for (sid, raw) in fields {
                match serde_json::from_str::<StoredPresence>(&raw) {
                    Ok(sp) if sp.last_seen >= cutoff => alive.push(sp),
                    _ => expired.push(sid), // 过期 / 脏数据：读侧过滤 + 记惰性清理
                }
            }
        }
        Err(e) => tracing::warn!(error = %e, tenant, def_key, "collab presence HGETALL 失败"),
    }
    if !expired.is_empty() {
        let fields: Vec<&str> = expired.iter().map(String::as_str).collect();
        if let Err(e) = cm.hash().hdel(&presence_key(tenant, def_key), &fields).await {
            tracing::warn!(error = %e, "collab presence 惰性清理失败（残留至桶 EXPIRE）");
        }
    }
    (alive, expired)
}

/// 读 roster 的**全集群视图**（Redis 形态：HASH 扫描 + 过滤 + 排序；未启用返回空——调用方分支）。
async fn redis_roster(tenant: &str, def_key: &str) -> Vec<Presence> {
    let (alive, _) = redis_scan(tenant, def_key).await;
    sort_roster(alive.iter().map(|sp| sp.to_presence()).collect())
}

/// Redis 形态 upsert 一个会话 + 桶续期（EXPIRE 兜底清理整桶）。pub 供 Redis 门控测试直调。
pub async fn redis_upsert(tenant: &str, def_key: &str, sp: &StoredPresence) {
    let Some(cm) = cache() else { return };
    let key = presence_key(tenant, def_key);
    let Ok(json) = serde_json::to_string(sp) else { return };
    if let Err(e) = cm.hash().hset(&key, &sp.session_id, &json).await {
        tracing::warn!(error = %e, "collab presence HSET 失败");
        return;
    }
    let _ = cm
        .ttl()
        .expire(&key, Duration::from_secs(PRESENCE_BUCKET_TTL_SECS))
        .await;
}

/// Redis 形态移除一个会话。
async fn redis_remove(tenant: &str, def_key: &str, session_id: &str) {
    let Some(cm) = cache() else { return };
    if let Err(e) = cm.hash().hdel(&presence_key(tenant, def_key), &[session_id]).await {
        tracing::warn!(error = %e, "collab presence HDEL 失败");
    }
}

/// 构 roster 后广播 presence 事件（join/select/leave/心跳掉人时调）。
/// Redis 启用时 roster 是全集群视图（任一副本发起，全部订阅者看到同一份 roster）。
async fn broadcast_roster(tenant: &str, def_key: &str) {
    let roster = if cache().is_some() {
        redis_roster(tenant, def_key).await
    } else {
        build_roster(tenant, def_key)
    };
    publish(CollabEvent {
        kind: "presence".into(),
        tenant: tenant.to_string(),
        def_key: def_key.to_string(),
        user: None,
        payload: json!({ "roster": roster }),
        at: now_rfc3339(),
    });
}

// ───────────────────────── SSE 订阅端点 ─────────────────────────

#[derive(Debug, Deserialize)]
pub struct CollabQuery {
    /// 只推该草稿的协同事件（必填；缺省空串=不匹配任何真实草稿）。
    #[serde(default, rename = "defKey")]
    def_key: String,
}

/// `GET /flow/v1/design/collab?defKey=K` —— 设计态协同 SSE，按 (tenant, defKey) 过滤。
///
/// tenant 取自认证 scope（off 模式 EventSource 无 header → default），非 query，防越权。
/// 远端副本的协同事件经 psubscribe 桥注入同一条 BUS——订阅侧零改动。
/// 设计器协同 SSE（GET 例外：EventSource 限制）。
#[utoipa::path(
    get,
    path = "/api/flow/v1/design/collab",
    tag = "实时",
    summary = "设计器协同 SSE（GET 例外：EventSource 限制）",
    params(
        ("defKey" = String, Query, description = "目标草稿定义 key（必填；缺省空串 = 不匹配任何真实草稿；tenant 由认证上下文定，防越权）"),
    ),
    responses(
        (status = 200, content_type = "text/event-stream", description = "协同事件流（presence/op 广播）"),
    )
)]
pub async fn collab_sse(
    Query(q): Query<CollabQuery>,
) -> Sse<impl Stream<Item = std::result::Result<Event, Infallible>>> {
    let tenant = current_tenant();
    let def_key = q.def_key;

    let stream = BroadcastStream::new(bus().subscribe())
        .filter_map(|res| res.ok())
        .filter(move |ev: &CollabEvent| ev.tenant == tenant && ev.def_key == def_key)
        .map(|ev: CollabEvent| {
            let name = ev.kind.clone();
            Ok(Event::default()
                .event(name)
                .json_data(&ev)
                .unwrap_or_else(|_| Event::default().comment("serialize error")))
        });

    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keep-alive"),
    )
}

// ───────────────────────── presence POST 端点 ─────────────────────────

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PresenceReq {
    def_key: String,
    session_id: String,
    #[serde(default)]
    selection: Option<String>,
    /// 可选显式 user（current_user() 缺省时兜底；off 模式一般由 X-User 定）。
    #[serde(default)]
    user: Option<String>,
}

/// 解析 actor：认证上下文优先，其次 body.user，最后 anon。
fn actor(req_user: &Option<String>) -> String {
    current_user()
        .or_else(|| req_user.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "anon".into())
}

/// `POST /flow/v1/design/presence/join` —— 加入草稿编辑会话 + 广播 roster。
#[utoipa::path(
    post,
    path = "/api/flow/v1/design/presence/join",
    tag = "实时",
    summary = "协同加入（presence 感知）",
    request_body(content = PresenceReq, description = "{defKey, user}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn presence_join(Json(req): Json<PresenceReq>) -> Result<Json<ApiResp<Value>>> {
    let tenant = current_tenant();
    let user = actor(&req.user);
    let p = Presence {
        session_id: req.session_id.clone(),
        color: color_for(&user),
        user,
        selection: req.selection.clone(),
        last_seen: now_secs(),
    };
    if cache().is_some() {
        redis_upsert(&tenant, &req.def_key, &StoredPresence::from(&p)).await;
    } else {
        let mut reg = registry().lock().unwrap();
        reg.entry((tenant.clone(), req.def_key.clone()))
            .or_default()
            .insert(req.session_id.clone(), p);
    }
    broadcast_roster(&tenant, &req.def_key).await;
    Ok(Json(ApiResp::ok(json!({ "ok": true }))))
}

/// `POST /flow/v1/design/presence/heartbeat` —— 刷新存活 + 选中；roster 变化（选中变/sweep 掉人）则广播。
#[utoipa::path(
    post,
    path = "/api/flow/v1/design/presence/heartbeat",
    tag = "实时",
    summary = "协同心跳续期",
    request_body(content = PresenceReq, description = "{defKey, user}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn presence_heartbeat(Json(req): Json<PresenceReq>) -> Result<Json<ApiResp<Value>>> {
    let tenant = current_tenant();
    let mut changed;
    if cache().is_some() {
        // Redis 形态：scan（读侧顺带惰性清理掉线会话）判变化 + upsert 自己。
        let (alive, expired) = redis_scan(&tenant, &req.def_key).await;
        let old = alive.iter().find(|sp| sp.session_id == req.session_id);
        changed = !expired.is_empty() // 有掉人被清理 → roster 变化传播
            || old.is_none() // 会话已过期/未 join → 自愈重加
            || old.map(|sp| sp.selection != req.selection).unwrap_or(true);
        let user = actor(&req.user);
        let sp = StoredPresence {
            session_id: req.session_id.clone(),
            color: color_for(&user),
            user,
            selection: req.selection.clone(),
            last_seen: now_secs(),
        };
        redis_upsert(&tenant, &req.def_key, &sp).await;
    } else {
        let mut reg = registry().lock().unwrap();
        let cutoff = now_secs() - PRESENCE_TTL_SECS;
        let key = (tenant.clone(), req.def_key.clone());
        let bucket = reg.entry(key).or_default();
        // sweep：本次心跳顺带剔掉其它掉线会话（有剔除即 roster 变化 → 广播传播掉人）。
        let before = bucket.len();
        bucket.retain(|sid, p| *sid == req.session_id || p.last_seen >= cutoff);
        changed = bucket.len() != before;
        match bucket.get_mut(&req.session_id) {
            Some(p) => {
                p.last_seen = now_secs();
                if p.selection != req.selection {
                    p.selection = req.selection.clone();
                    changed = true;
                }
            }
            None => {
                // 会话已过期/未 join（如 SSE 重连后）→ 自愈重加。
                let user = actor(&req.user);
                bucket.insert(
                    req.session_id.clone(),
                    Presence {
                        session_id: req.session_id.clone(),
                        color: color_for(&user),
                        user,
                        selection: req.selection.clone(),
                        last_seen: now_secs(),
                    },
                );
                changed = true;
            }
        }
    }
    if changed {
        broadcast_roster(&tenant, &req.def_key).await;
    }
    Ok(Json(ApiResp::ok(json!({ "ok": true }))))
}

/// `POST /flow/v1/design/presence/select` —— 更新选中并广播（远端画布高亮）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/design/presence/select",
    tag = "实时",
    summary = "协同选中上报（他人视角高亮）",
    request_body(content = PresenceReq, description = "{defKey, user, nodeIds?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn presence_select(Json(req): Json<PresenceReq>) -> Result<Json<ApiResp<Value>>> {
    let tenant = current_tenant();
    if cache().is_some() {
        // Redis 形态：读旧值改 selection 后回写（会话不存在则 no-op，对齐内存语义）。
        let (alive, _) = redis_scan(&tenant, &req.def_key).await;
        if let Some(sp) = alive.iter().find(|sp| sp.session_id == req.session_id) {
            let mut next = sp.clone();
            next.selection = req.selection.clone();
            next.last_seen = now_secs();
            redis_upsert(&tenant, &req.def_key, &next).await;
        }
    } else {
        let mut reg = registry().lock().unwrap();
        if let Some(p) = reg
            .get_mut(&(tenant.clone(), req.def_key.clone()))
            .and_then(|b| b.get_mut(&req.session_id))
        {
            p.selection = req.selection.clone();
            p.last_seen = now_secs();
        }
    }
    broadcast_roster(&tenant, &req.def_key).await;
    Ok(Json(ApiResp::ok(json!({ "ok": true }))))
}

/// `POST /flow/v1/design/presence/leave` —— 离开会话并广播。
#[utoipa::path(
    post,
    path = "/api/flow/v1/design/presence/leave",
    tag = "实时",
    summary = "协同离开",
    request_body(content = PresenceReq, description = "{defKey, user}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn presence_leave(Json(req): Json<PresenceReq>) -> Result<Json<ApiResp<Value>>> {
    let tenant = current_tenant();
    if cache().is_some() {
        redis_remove(&tenant, &req.def_key, &req.session_id).await;
    } else {
        let mut reg = registry().lock().unwrap();
        if let Some(b) = reg.get_mut(&(tenant.clone(), req.def_key.clone())) {
            b.remove(&req.session_id);
            if b.is_empty() {
                reg.remove(&(tenant.clone(), req.def_key.clone()));
            }
        }
    }
    broadcast_roster(&tenant, &req.def_key).await;
    Ok(Json(ApiResp::ok(json!({ "ok": true }))))
}

// ───────────────────────── op 中继端点（M2 对象级合并） ─────────────────────────

#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct OpReq {
    def_key: String,
    session_id: String,
    /// op 类型：`updateProperties`（M2 对象级属性合并）| `createShape`/`createConnection`/
    /// `removeElements`/`moveShape`（M3 结构级增删移动）。服务端只中继+盖 seq，不解释语义。
    op: String,
    /// 目标元素 bpmn id。
    element_id: String,
    /// 属性增量 { propName: value|null }（null=删除该属性）。自由 JSON，前端 bpmn-js 直接 apply。
    #[serde(default)]
    props: Value,
    #[serde(default)]
    user: Option<String>,
}

/// `POST /flow/v1/design/op` —— 中继一条对象级编辑操作（M2）。
///
/// 服务端盖 per-(tenant,defKey) 单调 seq 后广播（kind=`op`）；同 defKey 的其它编辑者据 seq 做
/// 对象级 LWW 合并（只应用更新的 seq）。origin sessionId 随事件下发，发起端据此忽略自己的回声。
#[utoipa::path(
    post,
    path = "/api/flow/v1/design/op",
    tag = "实时",
    summary = "协同操作广播（op 序列化传播）",
    request_body(content = OpReq, description = "{defKey, user, op…}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn presence_op(Json(req): Json<OpReq>) -> Result<Json<ApiResp<Value>>> {
    let tenant = current_tenant();
    let seq = next_seq(&tenant, &req.def_key).await;
    let user = actor(&req.user);
    publish(CollabEvent {
        kind: "op".into(),
        tenant: tenant.clone(),
        def_key: req.def_key.clone(),
        user: Some(user),
        payload: json!({
            "seq": seq,
            "origin": req.session_id,
            "op": req.op,
            "elementId": req.element_id,
            "props": req.props,
        }),
        at: now_rfc3339(),
    });
    Ok(Json(ApiResp::ok(json!({ "ok": true, "seq": seq }))))
}

// ───────────────────────── 跨副本桥（psubscribe） ─────────────────────────

/// psubscribe 桥 handler：收到远端协同频道消息 → src 去重 → inject 进本地总线。
struct CollabBridge;

#[async_trait::async_trait]
impl cmx_buffer::ChannelHandler for CollabBridge {
    async fn handle(&self, _channel: &str, payload: &str) {
        let Ok(msg) = serde_json::from_str::<CollabBridgeMsg>(payload) else {
            return;
        };
        if msg.src != crate::def_invalidate::node_id() {
            inject(msg.event);
        }
    }
}

/// 订阅协同跨副本频道 pattern（[`crate::def_invalidate::init_flow_cache`] 在 Redis 启用时调用）。
/// 注册失败仅 warn（跨节点转发不可用，本节点协同正常）。
pub async fn register_collab_bridge() {
    if !cmx_buffer::GlobalSubscriberManager::is_initialized() {
        return;
    }
    let sub = cmx_buffer::GlobalSubscriberManager::get().clone();
    if let Err(e) = sub
        .register_pattern(COLLAB_CHANNEL_PATTERN, Arc::new(CollabBridge))
        .await
    {
        tracing::warn!(error = %e, "协同桥 pattern 订阅注册失败（跨节点协同转发不可用，本节点正常）");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_presence_roundtrip() {
        // 存储形态全字段往返（含 last_seen——外置存储的契约）。
        let sp = StoredPresence {
            session_id: "s1".into(),
            user: "u1".into(),
            color: "#2a78d6".into(),
            selection: Some("node-9".into()),
            last_seen: 1700000000,
        };
        let json = serde_json::to_string(&sp).unwrap();
        let back: StoredPresence = serde_json::from_str(&json).unwrap();
        assert_eq!(back.session_id, "s1");
        assert_eq!(back.last_seen, 1700000000);
        assert_eq!(back.selection.as_deref(), Some("node-9"));
    }

    #[test]
    fn bridge_payload_roundtrip() {
        let ev = CollabEvent {
            kind: "op".into(),
            tenant: "t1".into(),
            def_key: "k1".into(),
            user: Some("u1".into()),
            payload: json!({ "seq": 3, "origin": "s1" }),
            at: "2026-09-03T00:00:00Z".into(),
        };
        let msg = CollabBridgeMsg { src: "node-a".into(), event: ev };
        let json = serde_json::to_string(&msg).unwrap();
        let back: CollabBridgeMsg = serde_json::from_str(&json).unwrap();
        assert_eq!(back.src, "node-a");
        assert_eq!(back.event.kind, "op");
        assert_eq!(back.event.def_key, "k1");
        assert_eq!(back.event.payload["seq"], 3);
    }

    #[tokio::test]
    async fn memory_seq_monotonic_without_redis() {
        // 内存分支（本测试进程未初始化全局缓存）：seq 单调递增。
        let a = next_seq("t-mem", "k-mem").await;
        let b = next_seq("t-mem", "k-mem").await;
        assert_eq!((a, b), (1, 2), "进程内 seq 应从 1 起单调递增");
    }

    #[tokio::test]
    async fn memory_join_leave_roster() {
        // 内存分支：join → roster 含会话；leave → 空 roster（build_roster 直调）。
        let reg_entry = |tenant: &str, k: &str, sid: &str| {
            registry().lock().unwrap().entry((tenant.into(), k.into())).or_default().insert(
                sid.into(),
                Presence {
                    session_id: sid.into(),
                    user: "u_x".into(),
                    color: color_for("u_x"),
                    selection: None,
                    last_seen: now_secs(),
                },
            );
        };
        reg_entry("t-r", "k-r", "s1");
        let roster = build_roster("t-r", "k-r");
        assert_eq!(roster.len(), 1);
        assert_eq!(roster[0].session_id, "s1");
        registry().lock().unwrap().get_mut(&("t-r".into(), "k-r".into())).unwrap().remove("s1");
        assert!(build_roster("t-r", "k-r").is_empty());
    }
}
