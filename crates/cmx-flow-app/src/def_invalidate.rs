//! R4.2 定义/决策跨节点失效 + 轮询兜底（技术债 008①，2026-09-03）。
//!
//! 三层收敛（L1 即时 / L2 兜底 / L3 重启）：
//! - **L1 pubsub 即时失效**：发布/激活/决策注册/决策删除落库后 `PUBLISH cmx:flow:cache:invalidate`
//!   （载荷含 `tenant`/`src`——db-per-tenant 下接收方按租户定位 FlowRuntime；pubsub 会回环给
//!   发布者，`src` 跳过自身）。pubsub 是 fire-and-forget，丢消息不纠错——只做加速。
//! - **L2 轮询指纹对账（正确性兜底，独立于 Redis）**：周期算五元组指纹对比，变化才全量重载。
//!   **仅重载全部成功才提交 last-seen 指纹**——失败保留旧指纹，下轮自动重试自愈（不照抄
//!   event_store 路由缓存「失败也入缓存」的既有坑）。指纹含主表 (key, active_version) 全量
//!   聚合哈希（activate 交换必变）+ 版本表计数/最新发布时间 + 决策表计数/最新更新时间，
//!   **不含主表 updated_at**（存草稿高频刷它，避免设计期 reload 风暴）。
//! - **L3 重启全量装载**：build_for 既有行为。
//!
//! 模式开关（方案 D1）：`[redis]` 段未配置 → 单副本模式（不初始化、不订阅、不发布）；
//! 已配置 → 多副本模式，init **有界重试**（`redis.retry_secs`/`redis.max_retries`，默认 5s×12
//! ≈ 1 分钟；重试穷尽退出启动——配了就是想要多副本，静默降级会造成正确性错觉）。
//! 轮询 `flow.def_cache_ttl_secs`：**显式配置优先**（允许无 Redis 纯轮询模式）；未配置时
//! Redis 启用 = 30s / 未启用 = 0（关，单副本零行为变化）。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::OnceLock;

use cmx_core::model::cell::DataValue;
use cmx_database_pg::{SqlParams, query_sql_with_params};
use serde::{Deserialize, Serialize};

use crate::engine::{FlowRuntime, all_runtimes, flow_for_tenant};

/// 失效频道全名（手写 `cmx:` 前缀，对齐插件集群同步先例——不依赖 key_prefix 隐式前缀）。
pub const INVALIDATE_CHANNEL: &str = "cmx:flow:cache:invalidate";

/// 失效消息载荷。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InvalidateMsg {
    /// 目标租户（db-per-tenant 定位 FlowRuntime 的依据）。
    pub tenant: String,
    /// `definition` | `decision`。
    pub kind: String,
    /// `upsert` | `delete`。
    pub action: String,
    /// 定义/决策 key。
    pub key: String,
    /// 定义版本（decision 恒 None）。
    pub version: Option<i32>,
    /// 发出时刻（unix 秒；仅观测用，接收方按 DB 现值装载，免疫乱序/过期消息）。
    pub ts: i64,
    /// 发出节点标识（接收方跳过自己——本进程写侧已热装载，再装一次纯浪费）。
    pub src: String,
}

/// 本节点标识。
pub fn node_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        let host = std::fs::read_to_string("/etc/hostname")
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| "localhost".into());
        format!("{host}-{}", std::process::id())
    })
}

/// Redis 缓存是否已初始化（多副本模式判定；未初始化返回 false，不 panic）。
pub fn cache_enabled() -> bool {
    cmx_buffer::GlobalCacheManager::is_initialized()
}

/// 发布一条失效消息（未启用 Redis 静默跳过；发布失败仅 warn——L2 轮询兜底）。
/// 调用方：publish / activate / decisions register / decisions delete 落库成功之后。
pub async fn notify_invalidate(kind: &str, action: &str, key: &str, version: Option<i32>) {
    let Some(cm) = cmx_buffer::GlobalCacheManager::try_get() else {
        return; // 单副本模式：本进程 hot_load 已即时生效，无需通知。
    };
    let msg = InvalidateMsg {
        tenant: crate::tenant::current_tenant(),
        kind: kind.to_string(),
        action: action.to_string(),
        key: key.to_string(),
        version,
        ts: chrono::Utc::now().timestamp(),
        src: node_id().to_string(),
    };
    if let Err(e) = cm.pubsub().publish_json(INVALIDATE_CHANNEL, &msg).await {
        tracing::warn!(error = %e, key, "失效广播发布失败（轮询兜底将收敛）");
    }
}

/// 处理一条失效消息（订阅回调入口；pub 供 Redis 门控测试直调）。
///
/// 按 DB **现值**装载（def 主表 active_version / decision 整表），消息只是触发器——
/// 天然免疫乱序与过期消息。装载失败仅 warn：不提交指纹的事留给 L2（指纹轮询发现差异
/// 会重试），此处不引入独立重试队列。
pub async fn handle_invalidate(msg: &InvalidateMsg) {
    if msg.src == node_id() {
        return; // 自己发的：本进程写侧已热装载。
    }
    let rt = match flow_for_tenant(&msg.tenant).await {
        Ok(rt) => rt,
        Err(e) => {
            tracing::warn!(tenant = %msg.tenant, error = ?e, "失效消息定位租户运行时失败");
            return;
        }
    };
    match (msg.kind.as_str(), msg.action.as_str()) {
        ("definition", _) => reload_definition(&rt, &msg.key).await,
        ("decision", "upsert") => match rt.decision_store.get(&msg.key).await {
            Ok(Some(table)) => {
                rt.engine.register_decision(table);
                tracing::info!(tenant = %msg.tenant, key = %msg.key, "决策表已按失效消息重装载");
            }
            Ok(None) => tracing::warn!(key = %msg.key, "失效消息指向不存在的决策表"),
            Err(e) => tracing::warn!(key = %msg.key, error = %e, "按失效消息读决策表失败"),
        },
        ("decision", "delete") => {
            rt.engine.unregister_decision(&msg.key);
            tracing::info!(tenant = %msg.tenant, key = %msg.key, "决策表已按失效消息注销");
        }
        _ => tracing::warn!(kind = %msg.kind, action = %msg.action, "未知失效消息类型，忽略"),
    }
}

/// 按 DB 现值重装载单个定义（active 版本 hot_load；复用 handlers 装载路径保证双槽一致）。
async fn reload_definition(rt: &Arc<FlowRuntime>, key: &str) {
    let active = match rt.def_svc.get(key).await {
        Ok(Some(rec)) => match rec.active_version {
            Some(v) => v,
            None => {
                tracing::info!(key, "定义无 active 版本（DRAFT/未发布），无需重装载");
                return;
            }
        },
        Ok(None) => {
            tracing::warn!(key, "失效消息指向不存在的定义（已删？），忽略");
            return;
        }
        Err(e) => {
            tracing::warn!(key, error = %e, "按失效消息读定义失败");
            return;
        }
    };
    if crate::handlers::hot_load_version(rt, key, active).await {
        tracing::info!(tenant = %rt.tenant, key, version = active, "定义已按失效消息热装载");
    }
}

// ————————————————————— L2 轮询指纹兜底 —————————————————————

/// 租户库定义/决策五元组指纹（变化 ⇒ 需要全量重载）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefFingerprint {
    /// 主表 (key, active_version) 全量聚合哈希——任何发布/激活（含 activate 互换）必变；
    /// 不含主表 updated_at（存草稿高频刷它，避免设计期 reload 风暴）。
    pub def_map: String,
    /// 版本表行数（删/增版本行必变）。
    pub ver_count: i64,
    /// 版本表最新发布时间（新增版本必变）。
    pub ver_max: String,
    /// 决策表行数。
    pub dec_count: i64,
    /// 决策表最新更新时间。
    pub dec_max: String,
}

/// 计算某租户库的五元组指纹（pub 供测试直调）。
///
/// 表未建（首装顺序 def 表后建）/ DB 瞬断 → None：本轮跳过，下轮再试——**不以残缺指纹
/// 入缓存**（防「半成功指纹」把真实变更标记成无变化）。
pub async fn def_fingerprint(db_id: &str) -> Option<DefFingerprint> {
    const SQL: &str = "SELECT \
        (SELECT md5(COALESCE(string_agg(key || ':' || COALESCE(active_version::text,'N'), ',' ORDER BY key),'')) FROM cmx_flow_definition) AS def_map, \
        (SELECT COUNT(*) FROM cmx_flow_definition_version) AS ver_count, \
        (SELECT COALESCE(MAX(published_at)::text,'N') FROM cmx_flow_definition_version) AS ver_max, \
        (SELECT COUNT(*) FROM cmx_flow_decision) AS dec_count, \
        (SELECT COALESCE(MAX(updated_at)::text,'N') FROM cmx_flow_decision) AS dec_max";
    let ds = query_sql_with_params(db_id, None, SQL, SqlParams::DataValues(vec![]), "flow_def_fingerprint")
        .await
        .map_err(|e| {
            tracing::warn!(error = %e, "定义/决策指纹计算失败（表未建或 DB 瞬断），本轮跳过");
            e
        })
        .ok()?;
    let schema = ds.schema.as_ref();
    let row = ds.iter().next()?;
    let s = |c: &str| {
        row.get_by_name(schema, c).map(|v| match v {
            DataValue::String(s) | DataValue::Json(s) => s.clone(),
            DataValue::ShortStr(v) | DataValue::LongStr(v) => v.to_string(),
            _ => String::new(),
        })
    };
    let i = |c: &str| row.get_by_name(schema, c).and_then(|v| match v {
        DataValue::Int(n) => Some(*n),
        _ => None,
    });
    Some(DefFingerprint {
        def_map: s("def_map").unwrap_or_default(),
        ver_count: i("ver_count").unwrap_or(-1),
        ver_max: s("ver_max").unwrap_or_default(),
        dec_count: i("dec_count").unwrap_or(-1),
        dec_max: s("dec_max").unwrap_or_default(),
    })
}

/// 全量重载某租户的定义与决策（幂等覆盖；**pinned 槽不动**——在跑实例 pin 的历史版本
/// 与本流程无关，全量重载只刷新 active 语义面）。任一步失败返回 Err（调用方不提交指纹）。
pub async fn reload_tenant(rt: &Arc<FlowRuntime>) -> Result<(), String> {
    // 定义：load_published（service 层已回填 def.version）→ deploy_versioned(promote) +
    // rt.definitions (key,version) 精确刷新（miss 才 push）。
    let (loaded, errors) = rt
        .def_svc
        .load_published_definitions()
        .await
        .map_err(|e| format!("读已发布定义失败: {e}"))?;
    for (k, e) in &errors {
        tracing::warn!(def = %k, error = %e, "重载：已发布定义编译失败，跳过");
    }
    for def in loaded {
        let key = def.key.clone();
        let version = def.version;
        rt.engine
            .deploy_versioned(def.clone(), true)
            .map_err(|e| format!("装载定义 {key} 失败: {e}"))?;
        let mut defs = rt.definitions.write().await;
        match defs.iter_mut().find(|d| d.key == key && d.version == version) {
            Some(slot) => *slot = def,
            None => defs.push(def),
        }
    }
    // 决策：整表重读回注册表。
    let (tables, errors) = rt.decision_store.load_all().await.map_err(|e| format!("读决策表失败: {e}"))?;
    for (k, e) in &errors {
        tracing::warn!(decision = %k, error = %e, "重载：决策表解析失败，跳过");
    }
    for t in tables {
        rt.engine.register_decision(t);
    }
    Ok(())
}

/// 各租户 last-seen 指纹（仅 reload 全部成功后提交——失败保留旧值，下轮重试自愈）。
static LAST_FP: OnceLock<tokio::sync::Mutex<HashMap<String, DefFingerprint>>> = OnceLock::new();

/// 轮询兜底 poller：遍历全部已建租户，指纹对比 → 变化才全量重载。
/// 由 [`init_flow_cache`] 按需启动（`flow.def_cache_ttl_secs` 解析为 0 则不启动）。
pub async fn spawn_def_reload_poller() {
    let ttl = def_poll_ttl_secs();
    if ttl == 0 {
        tracing::info!("定义/决策轮询兜底未启用（flow.def_cache_ttl_secs=0）");
        return;
    }
    spawn_def_reload_poller_with(ttl).await;
}

/// 指定周期启动轮询（测试注入用；生产走 [`spawn_def_reload_poller`] 读配置）。
pub async fn spawn_def_reload_poller_with(ttl: u64) {
    let last_fp = LAST_FP.get_or_init(Default::default);
    tracing::info!(ttl_secs = ttl, "定义/决策指纹轮询兜底已启动（多副本正确性保障）");
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(ttl));
        loop {
            ticker.tick().await;
            for rt in all_runtimes().await {
                let Some(fp) = def_fingerprint(&flow_db_of(&rt)).await else {
                    continue; // 表未建/DB 瞬断：本轮跳过，不消费指纹。
                };
                let mut last = last_fp.lock().await;
                let changed = last.get(&rt.tenant) != Some(&fp);
                if !changed {
                    continue;
                }
                match reload_tenant(&rt).await {
                    Ok(()) => {
                        last.insert(rt.tenant.clone(), fp);
                        tracing::info!(tenant = %rt.tenant, "指纹变化，定义/决策已全量重载");
                    }
                    Err(e) => {
                        // 不提交指纹：下轮指纹仍不同 → 自动重试自愈。
                        tracing::warn!(tenant = %rt.tenant, error = %e, "指纹变化但重载失败（不提交指纹，下轮重试）");
                    }
                }
            }
        }
    });
}

/// 轮询周期解析：显式配置优先（无 Redis 纯轮询模式）；未配置时 Redis 启用=30 / 未启用=0。
/// pub 供测试直调。
pub fn def_poll_ttl_secs() -> u64 {
    let explicit = cmx_utils::ConfigManager::try_global()
        .and_then(|cm| cm.get_string("flow.def_cache_ttl_secs").ok())
        .and_then(|v| v.trim().parse::<u64>().ok());
    match explicit {
        Some(v) => v,
        None if cache_enabled() => 30,
        None => 0,
    }
}

/// 取租户运行时的 flow 库 db_id（指纹查询目标）。
fn flow_db_of(rt: &Arc<FlowRuntime>) -> String {
    crate::tenancy::TenancyConfig::global().flow_db_id(&rt.tenant)
}

// ————————————————————— 初始化（flow-server "cache" 钩子调用）—————————————————————

/// 初始化 flow 侧 Redis 缓存 + 订阅 + 轮询兜底。
///
/// `[redis]` 未配置 → 单副本模式：跳过缓存初始化与订阅，仅按 `flow.def_cache_ttl_secs`
/// 决定是否起轮询（显式配置 > 0 时仍可纯轮询兜底）。已配置 → init_cache **有界重试**
/// （`redis.retry_secs` 默认 5 / `redis.max_retries` 默认 12，穷尽返回 Err 终止启动）。
pub async fn init_flow_cache() -> Result<(), String> {
    let cfg = read_redis_config();
    if let Some(cfg) = cfg {
        let retry_secs = read_u64("redis.retry_secs", 5).max(1);
        let max_retries = read_u64("redis.max_retries", 12);
        let mut attempt = 0u64;
        loop {
            attempt += 1;
            match cmx_service_base_cache_init(&cfg).await {
                Ok(()) => break,
                Err(e) => {
                    if attempt > max_retries {
                        return Err(format!(
                            "Redis 初始化失败（已重试 {max_retries}×{retry_secs}s）: {e}——\
                             已配置 [redis] 即要求多副本能力，请检查 Redis 可达性或移除该配置段"
                        ));
                    }
                    tracing::warn!(attempt, max_retries, error = %e, "Redis 初始化失败，稍后重试");
                    tokio::time::sleep(std::time::Duration::from_secs(retry_secs)).await;
                }
            }
        }
        cmx_buffer::GlobalSubscriberManager::initialize()
            .await
            .map_err(|e| format!("Redis 订阅管理器初始化失败: {e}"))?;
        register_invalidate_subscription().await;
        // R4.3：SSE 事件跨副本桥同链注册（失效广播与事件桥共享订阅管理器）。
        crate::events::register_sse_bridge().await;
        // R4.4：设计器协同桥（psubscribe pattern）同链注册。
        crate::collab::register_collab_bridge().await;
        tracing::info!(channel = INVALIDATE_CHANNEL, node = %node_id(), "✅ flow Redis 缓存已启用（多副本失效广播 + SSE 事件桥生效）");
    } else {
        tracing::info!("[redis] 未配置——单副本模式（进程内即时生效，无跨节点失效广播）");
    }
    spawn_def_reload_poller().await;
    Ok(())
}

/// 读 [redis] 段（get_as 反序列化；缺段/缺 url → None）。
fn read_redis_config() -> Option<cmx_buffer::RedisConfig> {
    let cm = cmx_utils::ConfigManager::try_global()?;
    cm.get_as::<cmx_buffer::RedisConfig>("redis").ok()
}

fn read_u64(key: &str, default: u64) -> u64 {
    cmx_utils::ConfigManager::try_global()
        .and_then(|cm| cm.get_string(key).ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(default)
}

/// cmx_service_base::init_cache 的间接层——flow-app 不直接依赖 cmx-service-base，
/// 经全局缓存管理器等价初始化（同一 RedisClient 喂 Cache/Subscriber 两个全局单例）。
async fn cmx_service_base_cache_init(cfg: &cmx_buffer::RedisConfig) -> Result<(), String> {
    let client = cmx_buffer::RedisClient::new(cfg.clone())
        .await
        .map_err(|e| e.to_string())?;
    cmx_buffer::GlobalCacheManager::initialize_with_client(client.clone())
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// 订阅失效频道（回调内 spawn 异步处理，不阻塞 pubsub 分发线程）。
async fn register_invalidate_subscription() {
    if !cmx_buffer::GlobalSubscriberManager::is_initialized() {
        return;
    }
    let sub = cmx_buffer::GlobalSubscriberManager::get().clone();
    if let Err(e) = sub
        .register_channel_fn(INVALIDATE_CHANNEL, move |_ch, payload| {
            let msg: Option<InvalidateMsg> = serde_json::from_str(payload).ok();
            if let Some(msg) = msg {
                tokio::spawn(async move {
                    handle_invalidate(&msg).await;
                });
            }
        })
        .await
    {
        tracing::warn!(error = %e, "失效频道订阅注册失败（轮询兜底仍生效）");
    }
}
