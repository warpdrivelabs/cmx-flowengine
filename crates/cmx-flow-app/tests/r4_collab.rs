//! R4.4 测试：设计器协同多副本外置（seq INCR / presence HASH / 广播桥）。
//!
//! 内存段（始终可跑）：StoredPresence 往返、桥载荷往返、内存 seq 单调、内存 join/leave
//! roster——见 `src/collab.rs` 内联单测。
//!
//! Redis 段（#[ignore] + REDIS_URL，单用例串行——全局缓存单例不可双初始化）：
//! - **seq Redis INCR 单调**：随机 defKey 连取三次递增（跨副本单调由 INCR 原子性保证，
//!   协议级验证）；
//! - **presence 读侧过滤 + 惰性清理**：活会话 upsert + 过期会话直写 HASH → scan 只回活的、
//!   过期 field 被 hdel；
//! - **广播桥 src 去重 + 远端注入**：publish 后发布方本地订阅者**恰一份**（pattern 回环被
//!   src 拦下）；手工发 other-src 载荷到 per-草稿频道 → 本地订阅者收到（psubscribe 桥生效）。
//!
//! 完整双副本互达（两进程）由 docs/full-test/r4-multi-replica.sh 场景 D 覆盖。

#[tokio::test]
#[ignore]
async fn redis_collab_seq_presence_and_bridge() {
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
    cmx_flow_app::collab::register_collab_bridge().await;
    // 随机 defKey 防与其它用例/历史残留串（方案 §五：测试用随机 key 防串）。
    let def_key = format!("r44-test-{}", uuid::Uuid::new_v4().simple());
    let tenant = "default";

    // —— ① seq Redis INCR 单调 ——
    let s1 = cmx_flow_app::collab::next_seq(tenant, &def_key).await;
    let s2 = cmx_flow_app::collab::next_seq(tenant, &def_key).await;
    let s3 = cmx_flow_app::collab::next_seq(tenant, &def_key).await;
    assert!(s2 == s1 + 1 && s3 == s2 + 1, "seq 应严格递增: {s1} {s2} {s3}");
    assert!(s1 >= 1, "INCR 首值应为 1（持久 key 上的续跑值 ≥1）");

    // —— ② presence 读侧过滤 + 惰性清理 ——
    let alive = cmx_flow_app::collab::StoredPresence {
        session_id: "s-alive".into(),
        user: "u_a".into(),
        color: "#2a78d6".into(),
        selection: None,
        last_seen: chrono::Utc::now().timestamp(),
    };
    cmx_flow_app::collab::redis_upsert(tenant, &def_key, &alive).await;
    // 直写过期会话（last_seen 早于 TTL 25s 窗口）。
    let cm = cmx_buffer::GlobalCacheManager::try_get().expect("缓存应已初始化");
    let stale = cmx_flow_app::collab::StoredPresence {
        session_id: "s-stale".into(),
        user: "u_b".into(),
        color: "#eb6834".into(),
        selection: None,
        last_seen: chrono::Utc::now().timestamp() - 120,
    };
    // 手工 key 也不带 cmx: 前缀——经 cm.hash() 走 buffer 层自动加（与 redis_upsert 同一 key 空间）。
    let key = format!("flow:collab:presence:{tenant}:{def_key}");
    cm.hash()
        .hset(&key, "s-stale", &serde_json::to_string(&stale).unwrap())
        .await
        .expect("HSET 过期会话失败");
    let (scanned, expired) = cmx_flow_app::collab::redis_scan(tenant, &def_key).await;
    assert_eq!(scanned.len(), 1, "只应扫到活会话");
    assert_eq!(scanned[0].session_id, "s-alive");
    assert_eq!(expired, vec!["s-stale".to_string()], "过期会话应被记入惰性清理");
    // 惰性清理后 HASH 只剩活会话。
    let fields = cm.hash().hgetall(&key).await.expect("HGETALL 失败");
    assert_eq!(fields.len(), 1, "过期 field 应已被 hdel");
    assert!(fields.contains_key("s-alive"));

    // —— ③ 广播桥：发布方本地恰一份（src 去重）+ 远端载荷注入 ——
    let mut rx = cmx_flow_app::collab::subscribe();
    cmx_flow_app::collab::publish(sample_event(&def_key));
    let first = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
        .await
        .expect("3s 内应收到本地协同事件")
        .expect("channel 不应关闭");
    assert_eq!(first.def_key, def_key);
    if let Ok(dup) = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await {
        let dup = dup.expect("channel 不应关闭");
        panic!("发布方本地订阅者收到了重复协同事件: kind={}", dup.kind);
    }
    // 模拟远端副本发到 per-草稿频道（src 非本节点）→ psubscribe 桥应注入。
    let def_key2 = format!("r44-remote-{}", uuid::Uuid::new_v4().simple());
    let payload = serde_json::json!({
        "src": "other-host-8888",
        "event": {
            "kind": "op",
            "tenant": tenant,
            "defKey": def_key2,
            "user": "u_r",
            "payload": { "seq": 9, "origin": "s-r", "op": "updateProperties", "elementId": "n1", "props": {} },
            "at": "2026-09-03T00:00:00Z"
        }
    });
    let channel = format!("cmx:flow:collab:{tenant}:{def_key2}");
    cm.pubsub().publish_json(&channel, &payload).await.expect("发布失败");
    let got = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
        .await
        .expect("3s 内应收到注入的远端协同事件")
        .expect("channel 不应关闭");
    assert_eq!(got.def_key, def_key2);
    assert_eq!(got.kind, "op");
    assert_eq!(got.payload["seq"], 9);

    // 清理 seq key（持久 key，防累积残留）。
    let _ = cm.ops().del(&format!("flow:collab:seq:{tenant}:{def_key}")).await;
}

fn sample_event(def_key: &str) -> cmx_flow_app::collab::CollabEvent {
    cmx_flow_app::collab::CollabEvent {
        kind: "draft.saved".into(),
        tenant: "default".into(),
        def_key: def_key.into(),
        user: Some("u_test".into()),
        payload: serde_json::json!({ "updatedAt": "2026-09-03T00:00:00Z" }),
        at: "2026-09-03T00:00:00Z".into(),
    }
}
