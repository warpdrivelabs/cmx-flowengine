//! 事件总线 + SSE 事件流（S3 headless）——R4.3 起支持多副本（技术债 008②）。
//!
//! S1 的生命周期事件（FlowEvent）除了出站 webhook（POST 第三方），也广播到进程内 tokio broadcast，
//! 供 SSE 端点 `GET /api/flow/v1/events` 实时推给订阅者——第三方 UI 增量刷新替轮询。
//!
//! **多副本桥**（Redis pubsub，`[redis]` 配置后自动启用）：publish 双写——本地总线一份 +
//! `cmx:flow:sse` 频道一份（载荷 `{src, event}`）；订阅桥收到远端消息后 `inject` 进本地
//! 总线，`src` 跳过自身防回环。效果：任一副本产生的实例事件，全集群 SSE 订阅者都能看到
//! （发布方本地订阅者只收一份——本地 send 先行，远端回环被 src 去重）。Redis 不可达时
//! 双写降级为本地单份（warn），不阻塞 emit。
//!
//! 隔离：SSE 按 `current_tenant()` 过滤，只推本租户事件（对齐 S2 多租户隔离，跨租户不泄漏）。
//! 解耦：与 webhook 独立——webhook 关也能 SSE；无订阅者时 broadcast 静默丢，不阻塞 emit。
//!
//! 乱序窗口声明：跨副本事件经 pubsub 中转，到达序不保证（先发生的事件可能后到）；
//! SSE 消费者（UI 增量刷新）按事件语义幂等处理，不依赖全序。L2 定义/决策轮询兜底
//! 的重装载**不产生** FlowEvent——缓存收敛不走 SSE 事件流。

use std::convert::Infallible;
use std::sync::OnceLock;
use std::time::Duration;

use axum::extract::Query;
use axum::response::sse::{Event, KeepAlive, Sse};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::{Stream, StreamExt};

use cmx_flow_adapters::FlowEvent;

use crate::tenant::current_tenant;

/// 事件总线容量（缓冲未及消费的事件；满则最老的被丢，SSE 侧忽略 Lagged 继续）。
const BUS_CAPACITY: usize = 512;

/// SSE 事件跨副本转发频道（手写 `cmx:` 前缀，对齐插件集群同步先例）。
pub const SSE_BRIDGE_CHANNEL: &str = "cmx:flow:sse";

/// 桥载荷：事件 + 发出节点（订阅方跳过自己发的——发布方本地已 send 过，防重复/回环）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SseBridgeMsg {
    /// 发出节点标识（复用 def_invalidate 的 node_id：hostname-pid）。
    src: String,
    /// 事件本体。
    event: FlowEvent,
}

static EVENT_BUS: OnceLock<broadcast::Sender<FlowEvent>> = OnceLock::new();

fn bus() -> &'static broadcast::Sender<FlowEvent> {
    EVENT_BUS.get_or_init(|| broadcast::channel(BUS_CAPACITY).0)
}

/// 广播一条事件（emit 时与 webhook 并发调）。无订阅者则静默丢。
///
/// 多副本：Redis 已启用时**双写**——本地总线 + 跨节点频道（异步，不阻塞 emit）。
pub fn publish(event: FlowEvent) {
    // 本地优先：Redis 挂了本地订阅者仍可收到（降级为单副本行为）。
    // send 只在无接收者时 Err——正常（没人订阅 SSE），忽略。
    let _ = bus().send(event.clone());
    if let Some(cm) = cmx_buffer::GlobalCacheManager::try_get() {
        let msg = SseBridgeMsg {
            src: crate::def_invalidate::node_id().to_string(),
            event,
        };
        tokio::spawn(async move {
            if let Err(e) = cm.pubsub().publish_json(SSE_BRIDGE_CHANNEL, &msg).await {
                tracing::warn!(error = %e, "SSE 事件跨节点转发失败（本节点订阅者不受影响）");
            }
        });
    }
}

/// 注入一条远端事件到本地总线（订阅桥回调用；pub 供测试直调）。
pub fn inject(event: FlowEvent) {
    let _ = bus().send(event);
}

/// 订阅事件总线（SSE handler 用）。
pub fn subscribe() -> broadcast::Receiver<FlowEvent> {
    bus().subscribe()
}

/// 订阅跨副本 SSE 桥频道（[`crate::def_invalidate::init_flow_cache`] 在 Redis 启用时调用）。
///
/// 收到远端消息 → `inject` 进本地总线（租户过滤仍在 SSE handler 侧，桥不做裁剪——
/// 裁剪需逐订阅者身份，留在流侧）。注册失败仅 warn（跨节点转发不可用，本节点 SSE 正常）。
pub async fn register_sse_bridge() {
    if !cmx_buffer::GlobalSubscriberManager::is_initialized() {
        return;
    }
    let sub = cmx_buffer::GlobalSubscriberManager::get().clone();
    if let Err(e) = sub
        .register_channel_fn(SSE_BRIDGE_CHANNEL, move |_ch, payload| {
            let Ok(msg) = serde_json::from_str::<SseBridgeMsg>(payload) else {
                return;
            };
            if msg.src != crate::def_invalidate::node_id() {
                inject(msg.event);
            }
        })
        .await
    {
        tracing::warn!(error = %e, "SSE 桥频道订阅注册失败（跨节点事件转发不可用，本节点正常）");
    }
}

/// SSE 查询参数：可选按 user 再筛（tenant 由认证上下文定，不从 query 取——防跨租户越权）。
#[derive(Debug, Deserialize)]
pub struct SseQuery {
    /// 只推 assignee = 此 user 的 task 事件（可选）。
    #[serde(default)]
    user: Option<String>,
}

/// `GET /api/flow/v1/events` —— SSE 实时事件流。
///
/// 按当前租户过滤（认证中间件建的 scope）；可选 `?user=` 再按办理人筛 task 事件。
/// 每条事件：`event: <名>`（instance.started 等）+ `data: <FlowEvent JSON>`。
/// SSE 生命周期事件流（GET 例外：EventSource 只能 GET；jwt 模式先 POST /sse/ticket 铸票）。
#[utoipa::path(
    get,
    path = "/api/flow/v1/events",
    tag = "实时",
    summary = "SSE 生命周期事件流（第三方 UI 增量刷新替轮询）",
    params(
        ("user" = Option<String>, Query, description = "只推 assignee = 此 user 的 task 事件（可选；tenant 由认证上下文定，防跨租户越权）"),
    ),
    responses(
        (status = 200, content_type = "text/event-stream", description = "SSE 流：event: <instance.started 等> + data: <FlowEvent JSON>"),
    )
)]
pub async fn sse_events(
    Query(q): Query<SseQuery>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let tenant = current_tenant();
    let want_user = q.user;

    // 活跃连接计数：建连 +1；guard 随流一起被 Drop（客户端断开）时 -1。
    crate::observe::sse_connect();
    let guard = SseConnGuard;

    let stream = BroadcastStream::new(subscribe())
        // 忽略 Lagged（订阅者落后丢老事件）等错误，只取成功事件。
        .filter_map(|res| res.ok())
        // 租户隔离：只推本租户事件（事件无 tenant 字段的视为 default 兼容）。
        .filter(move |ev: &FlowEvent| {
            let ev_tenant = ev.tenant.as_deref().unwrap_or("default");
            ev_tenant == tenant
        })
        // 可选按 user 筛（只影响带 assignee 的 task 事件；不带 assignee 的实例事件仍推）。
        .filter(move |ev: &FlowEvent| match &want_user {
            Some(u) => ev.assignee.as_deref().map(|a| a == u).unwrap_or(true),
            None => true,
        })
        .map(move |ev: FlowEvent| {
            let _ = &guard; // 把 guard 移进流闭包，流 Drop 时 guard 一并 Drop → 连接 -1。
            let name = ev.event.clone();
            // json_data 失败几乎不可能（FlowEvent 可序列化）；失败则发个 comment 占位。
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

/// SSE 活跃连接 RAII 计数守卫：Drop（客户端断开 / 流结束）时递减活跃连接数。
struct SseConnGuard;
impl Drop for SseConnGuard {
    fn drop(&mut self) {
        crate::observe::sse_disconnect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_event(tenant: Option<&str>) -> FlowEvent {
        let mut ev = FlowEvent::new(
            cmx_flow_adapters::FlowEventKind::InstanceStarted,
            "inst-1",
            "2026-09-03T00:00:00Z".into(),
        );
        if let Some(t) = tenant {
            ev = ev.tenant(Some(t.into()));
        }
        ev
    }

    #[tokio::test]
    async fn inject_reaches_local_subscriber() {
        let mut rx = subscribe();
        inject(sample_event(Some("t-bridge")));
        let ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("应收到注入事件")
            .expect("channel 不应关闭");
        assert_eq!(ev.instance_id, "inst-1");
        assert_eq!(ev.tenant.as_deref(), Some("t-bridge"));
    }

    #[tokio::test]
    async fn bridge_payload_roundtrip() {
        // 桥载荷 JSON 往返（serialize → deserialize 还原事件 + src）——锁 FlowEvent
        // 的 Deserialize 契约（缺省字段容忍）。
        let msg = SseBridgeMsg {
            src: "node-a".into(),
            event: sample_event(None),
        };
        let json = serde_json::to_string(&msg).unwrap();
        let back: SseBridgeMsg = serde_json::from_str(&json).unwrap();
        assert_eq!(back.src, "node-a");
        assert_eq!(back.event.event, "instance.started");
        assert_eq!(back.event.instance_id, "inst-1");
        assert_eq!(back.event.tenant, None);
    }
}
