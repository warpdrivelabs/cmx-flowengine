//! R4.3 测试：SSE 事件跨副本桥 + JWT 票据协议。
//!
//! 内存段（始终可跑）：票据协议见 `src/sse.rs` 内联单测（三态签发/域分隔/过期/重放）；
//! 事件桥载荷往返见 `src/events.rs` 内联单测。
//!
//! Redis 段（#[ignore] + REDIS_URL，单用例串行——全局缓存单例不可双初始化）：桥协议级收发——
//! - **发布方本地订阅者只收一份**：publish 双写后本地总线恰一条（Redis 回环被 src 去重
//!   拦下，不二次 inject）；
//! - **远端消息注入**：手工 publish 一条 `src=other-node` 载荷 → 真实桥注册的回调 inject
//!   进本地总线，本地订阅者收到（camelCase wire 契约锁定）。
//!
//! 完整双副本 E2E（两进程互发）由 docs/full-test/r4-multi-replica.sh 覆盖。

#[tokio::test]
#[ignore]
async fn redis_bridge_roundtrip() {
    let Some(url) = std::env::var("REDIS_URL").ok().filter(|u| !u.is_empty()) else {
        return;
    };
    if !cmx_buffer::GlobalCacheManager::is_initialized() {
        let cfg = cmx_buffer::RedisConfig::new(url);
        let client = cmx_buffer::RedisClient::new(cfg).await.expect("Redis 连接失败");
        cmx_buffer::GlobalCacheManager::initialize_with_client(client)
            .expect("全局缓存初始化失败");
        cmx_buffer::GlobalSubscriberManager::initialize()
            .await
            .expect("订阅管理器初始化失败");
    }
    assert!(cmx_flow_app::def_invalidate::cache_enabled());
    cmx_flow_app::events::register_sse_bridge().await;

    // —— ① 发布方本地订阅者只收一份（Redis 回环被 src 去重，不重复投递） ——
    let mut rx = cmx_flow_app::events::subscribe();
    cmx_flow_app::events::publish(sample_event("inst-local"));

    let first = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
        .await
        .expect("3s 内应收到本地事件")
        .expect("channel 不应关闭");
    assert_eq!(first.instance_id, "inst-local");

    // Redis 回环若未被 src 去重拦截，会在本地 send 后 ~1s 内二次到达——静默窗口证明无重复。
    if let Ok(dup) = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await {
        let dup = dup.expect("channel 不应关闭");
        panic!("发布方本地订阅者收到了重复事件: instance_id={}", dup.instance_id);
    }

    // —— ② 远端消息注入：其它节点发布的载荷（src != 本节点）→ 桥 inject 进本地总线 ——
    // 手工模拟远端节点发布的 wire 载荷（camelCase；src 非本节点）。
    // 注意传 Value 而非 String——publish_json 会再 to_string 一次，传字符串会双重编码。
    let payload = serde_json::json!({
        "src": "other-host-9999",
        "event": {
            "event": "instance.completed",
            "instanceId": "inst-remote",
            "state": "COMPLETED",
            "occurredAt": "2026-09-03T00:00:00Z"
        }
    });
    let cm = cmx_buffer::GlobalCacheManager::try_get().expect("缓存应已初始化");
    cm.pubsub()
        .publish_json(cmx_flow_app::events::SSE_BRIDGE_CHANNEL, &payload)
        .await
        .expect("发布失败");

    let got = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
        .await
        .expect("3s 内应收到注入的远端事件")
        .expect("channel 不应关闭");
    assert_eq!(got.instance_id, "inst-remote");
    assert_eq!(got.event, "instance.completed");
    assert_eq!(got.state.as_deref(), Some("COMPLETED"));
}

fn sample_event(instance_id: &str) -> cmx_flow_adapters::FlowEvent {
    cmx_flow_adapters::FlowEvent::new(
        cmx_flow_adapters::FlowEventKind::InstanceStarted,
        instance_id,
        "2026-09-03T00:00:00Z".into(),
    )
}
