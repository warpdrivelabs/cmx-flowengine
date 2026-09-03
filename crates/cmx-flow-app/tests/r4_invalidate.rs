//! R4.2 测试：定义/决策失效协议 + 指纹兜底。
//!
//! 内存段（始终可跑）：失效载荷序列化往返、src 跳过自身、未启用 Redis 时 notify 静默、
//! 轮询周期解析默认值（未启用=0）。
//!
//! PG 段（#[ignore] + TEST_PG_URL）：五元组指纹行为——发布/激活（含 activate 互换）指纹
//! 必变、同一 key 连续存草稿指纹不变（防设计期 reload 风暴）、决策变更指纹变。
//!
//! Redis 段（#[ignore] + REDIS_URL）：协议级收发——notify 发布 → 订阅收到（tenant/src/kind
//! 字段正确）+ src 跳过自身（handle_invalidate 直调自身 src 无副作用）。
//! 重装载全链（消息→DB 重装载）由双副本 E2E（docs/full-test/r4-multi-replica.sh）覆盖。
//!
//! 纯轮询模式（PG 门控内）：spawn_def_reload_poller_with(1) + 直调 def_svc.publish 绕过
//! handler 热装载 → ≤3s 内引擎内存收敛（指纹兜底自愈能力的最小验证）。

use cmx_flow_app::def_invalidate::{
    InvalidateMsg, def_fingerprint, def_poll_ttl_secs, handle_invalidate, notify_invalidate,
};

// ————————————————————— 内存段 —————————————————————

/// 失效载荷序列化往返（camelCase wire 契约）。
#[test]
fn invalidate_msg_roundtrip() {
    let msg = InvalidateMsg {
        tenant: "t1".into(),
        kind: "definition".into(),
        action: "upsert".into(),
        key: "k".into(),
        version: Some(3),
        ts: 1700000000,
        src: "host-1".into(),
    };
    let json = serde_json::to_string(&msg).unwrap();
    assert!(json.contains("\"tenant\":\"t1\""), "{json}");
    let back: InvalidateMsg = serde_json::from_str(&json).unwrap();
    assert_eq!((back.tenant, back.kind, back.action, back.key, back.version, back.src),
        (msg.tenant.clone(), msg.kind.clone(), msg.action.clone(), msg.key.clone(), msg.version, msg.src.clone()));
}

/// src 跳过自身：handle_invalidate 收到自己发的消息应立即返回（不触发租户定位——
/// 直调不 panic 且无日志副作用即视为通过；租户定位需要 DB，走自身 src 提前 return）。
#[tokio::test]
async fn handle_invalidate_skips_own_src() {
    let own = cmx_flow_app::def_invalidate::node_id().to_string();
    let msg = InvalidateMsg {
        tenant: "no_such_tenant".into(),
        kind: "definition".into(),
        action: "upsert".into(),
        key: "k".into(),
        version: None,
        ts: 0,
        src: own,
    };
    // 无 DB 环境下若未提前 return，flow_for_tenant 会尝试建库连接并报错——不 panic 即证明跳过。
    handle_invalidate(&msg).await;
}

/// 未启用 Redis：notify_invalidate 静默跳过（本测试进程不初始化全局缓存）。
#[tokio::test]
async fn notify_is_noop_without_redis() {
    assert!(!cmx_flow_app::def_invalidate::cache_enabled());
    notify_invalidate("definition", "upsert", "k", Some(1)).await; // 不 panic。
}

/// 轮询周期默认值：未启用 Redis 且未显式配置 → 0（关，单副本零行为变化）。
#[test]
fn poll_ttl_defaults_to_zero_without_redis() {
    assert_eq!(def_poll_ttl_secs(), 0);
}

// ————————————————————— PG 段 —————————————————————

mod pg {
    use cmx_core::model::cell::DataValue;
    use cmx_database_pg::{DbConfig, DbType, SqlParams, execute_sql_with_params, get_default_pg_db_manager};

    pub const DB_ID: &str = "cmx_flow_r4_inval_test";

    pub async fn setup() -> Option<String> {
        let url = std::env::var("TEST_PG_URL").ok()?;
        let manager = get_default_pg_db_manager();
        let cfg = DbConfig {
            db_type: DbType::Postgres,
            db_url: url,
            db_id: DB_ID.to_string(),
            db_name: None,
            db_schema: Some("public".to_string()),
            default: true,
            pool_config: Default::default(),
            health_check_interval: 60,
            health_check_timeout: 5,
            domain_code: None,
            application_code: None,
            module_code: None,
            source_type: Some("default".to_string()),
        };
        manager.register_data_source(cfg).await.expect("注册数据源失败");
        Some(DB_ID.to_string())
    }

    pub async fn exec(sql: &str, params: Vec<DataValue>) {
        execute_sql_with_params(DB_ID, None, sql, SqlParams::DataValues(params))
            .await
            .expect("执行失败");
    }
}

const FP_BPMN: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL">
  <process id="r4_fp_def" name="指纹" isExecutable="true">
    <startEvent id="start"/>
    <sequenceFlow id="s0" sourceRef="start" targetRef="t1"/>
    <userTask id="t1" name="一审"/>
    <sequenceFlow id="s1" sourceRef="t1" targetRef="done"/>
    <endEvent id="done"/>
  </process>
</definitions>"#;

/// 五元组指纹行为：发布必变；**同一 key 连续存草稿不变**（防设计期 reload 风暴）；
/// activate 互换（1→2 + 2→1）必变（SUM(active_version) 可被交换抵消，聚合哈希不会）。
#[tokio::test]
#[ignore]
async fn pg_fingerprint_semantics() {
    use cmx_flow_def::{DefinitionService, PgDefinitionStore};

    let Some(db) = pg::setup().await else { return };
    let svc = DefinitionService::new(PgDefinitionStore::new(&db));
    svc.ensure_schema().await.expect("建表失败");
    // 清残留。
    for sql in [
        "DELETE FROM cmx_flow_definition_version WHERE def_key = 'r4_fp_def'",
        "DELETE FROM cmx_flow_definition WHERE key = 'r4_fp_def'",
        "DELETE FROM cmx_flow_decision WHERE key = 'r4_fp_dec'",
    ] {
        pg::exec(sql, vec![]).await;
    }

    // 新建 key 首次存草稿 → 主表多一行（active_version NULL → 'N'）→ 指纹变：预期行为
    // （load_published 只装 PUBLISHED，触发一次无害空 reload）。
    svc.save_draft("指纹测试", None, None, None, None, FP_BPMN, None, None)
        .await
        .unwrap();
    let fp1 = def_fingerprint(&db).await.expect("指纹应可得");

    // **同一 key 连续存草稿** → 指纹不变（主表 updated_at 不进指纹——防设计期 reload 风暴）。
    svc.save_draft("指纹测试2", None, None, None, None, FP_BPMN, None, None)
        .await
        .unwrap();
    svc.save_draft("指纹测试3", None, None, None, None, FP_BPMN, None, None)
        .await
        .unwrap();
    assert_eq!(def_fingerprint(&db).await.unwrap(), fp1, "同一 key 连续存草稿指纹不变");

    let fp0 = fp1;

    // 发布 v1 → 指纹变（active_version 0→1 + 版本表 +1）。
    let v1 = svc.publish("r4_fp_def", None, None).await.unwrap();
    assert_eq!(v1, 1);
    let fp2 = def_fingerprint(&db).await.unwrap();
    assert_ne!(fp2, fp0, "发布必变");

    // 再发布 v2 → 变。
    svc.save_draft("指纹测试", None, None, None, None, FP_BPMN, None, None)
        .await
        .unwrap();
    let v2 = svc.publish("r4_fp_def", None, None).await.unwrap();
    assert_eq!(v2, 2);
    let fp3 = def_fingerprint(&db).await.unwrap();
    assert_ne!(fp3, fp2);

    // activate 互换：2→1 → 1→2（net 效果 active_version 回到 2，若用 SUM 会被抵消）。
    svc.activate_version("r4_fp_def", 1).await.unwrap();
    let fp4 = def_fingerprint(&db).await.unwrap();
    assert_ne!(fp4, fp3, "activate 切换必变（聚合哈希免疫交换抵消）");
    svc.activate_version("r4_fp_def", 2).await.unwrap();
    let fp5 = def_fingerprint(&db).await.unwrap();
    assert_ne!(fp5, fp4);
    // 回到与 fp3 相同状态（active=2，无新增行）→ 指纹应等于 fp3（幂等对账基础）。
    assert_eq!(fp5, fp3, "同库状态 ⇒ 同指纹（对账幂等）");

    // 决策表变更 → 指纹变。
    use cmx_flow_model::decision_from_json;
    let table = decision_from_json(&serde_json::json!({
        "key": "r4_fp_dec", "inputs": ["a"], "outputs": ["x"],
        "hitPolicy": "FIRST",
        "rules": [{"conditions": ["a > 1"], "outputs": {"x": 1}}]
    }))
    .unwrap();
    svc_store_decision(&db, &table).await;
    let fp6 = def_fingerprint(&db).await.unwrap();
    assert_ne!(fp6, fp5, "决策表 upsert 必变");

    // 清理。
    for sql in [
        "DELETE FROM cmx_flow_definition_version WHERE def_key = 'r4_fp_def'",
        "DELETE FROM cmx_flow_definition WHERE key = 'r4_fp_def'",
        "DELETE FROM cmx_flow_decision WHERE key = 'r4_fp_dec'",
    ] {
        pg::exec(sql, vec![]).await;
    }
}

/// 决策 upsert 复用 PgDecisionStore（不重复实现）。
async fn svc_store_decision(db: &str, table: &cmx_flow_model::DecisionTable) {
    cmx_flow_store_pg::PgDecisionStore::new(db)
        .ensure_schema()
        .await
        .expect("决策建表失败");
    cmx_flow_store_pg::PgDecisionStore::new(db)
        .upsert(table, Some("r4it"))
        .await
        .expect("决策落库失败");
}

/// 纯轮询模式（无 Redis）：poller(1s) + 直调 def_svc.publish（绕 handler 热装载）→
/// 指纹变化触发全量重载 → 引擎内存 ≤3s 收敛（start 可用）。
/// 随机租户名走 flow_for_tenant 强制全新 build_for（single 模式映射默认库）。
#[tokio::test]
#[ignore]
async fn pg_poll_fallback_converges_without_redis() {
    use cmx_flow_def::DefinitionService;

    let Some(_db) = pg::setup().await else { return };
    // engine 测试注册的 DB_ID 与 flow_for_tenant 解析的 db_id 不同——把 TEST 库也以
    // fico-db 注册（flow_app::biz_link 的 db() 同款解析），供 flow runtime 使用。
    // （若同进程已注册会幂等失败——忽略。）
    let url = std::env::var("TEST_PG_URL").unwrap();
    let _ = cmx_database_pg::get_default_pg_db_manager()
        .register_data_source(cmx_database_pg::DbConfig {
            db_type: cmx_database_pg::DbType::Postgres,
            db_url: url,
            db_id: "fico-db".into(),
            db_name: None,
            db_schema: Some("public".into()),
            default: false,
            pool_config: Default::default(),
            health_check_interval: 60,
            health_check_timeout: 5,
            domain_code: None,
            application_code: None,
            module_code: None,
            source_type: Some("default".into()),
        })
        .await;

    // 清残留。
    for sql in [
        "DELETE FROM cmx_flow_instance WHERE definition_key = 'r4_poll_def'",
        "DELETE FROM cmx_flow_definition_version WHERE def_key = 'r4_poll_def'",
        "DELETE FROM cmx_flow_definition WHERE key = 'r4_poll_def'",
    ] {
        pg::exec(sql, vec![]).await;
    }

    const B: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL">
  <process id="r4_poll_def" name="轮询兜底" isExecutable="true">
    <startEvent id="start"/>
    <sequenceFlow id="s0" sourceRef="start" targetRef="t1"/>
    <userTask id="t1" name="一审"/>
    <sequenceFlow id="s1" sourceRef="t1" targetRef="done"/>
    <endEvent id="done"/>
  </process>
</definitions>"#;

    // 随机租户强制全新 build_for（RUNTIMES 懒建；single 模式映射默认库 fico-db）。
    let tenant = format!("r4poll{}", std::process::id());
    let rt = cmx_flow_app::engine::flow_for_tenant(&tenant)
        .await
        .expect("建租户运行时失败");
    // 初始：定义未发布 → 引擎无该 key。
    assert!(rt.engine.get_definition("r4_poll_def").is_err(), "发布前应未装载");

    // 启 1s 轮询（无 Redis 纯轮询模式的显式注入形态）。
    cmx_flow_app::def_invalidate::spawn_def_reload_poller_with(1).await;

    // 直调 def_svc 落库（绕过 handler——模拟「另一副本写的 DB」）。
    let svc = DefinitionService::new(cmx_flow_def::PgDefinitionStore::new("fico-db"));
    svc.ensure_schema().await.unwrap();
    svc.save_draft("轮询兜底", None, None, None, None, B, None, None)
        .await
        .unwrap();
    let v = svc.publish("r4_poll_def", None, None).await.unwrap();
    assert_eq!(v, 1);

    // ≤3s 指纹轮询应完成重载：引擎 active 槽出现该定义（版本正确）。
    let mut converged = false;
    for _ in 0..15 {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        if let Ok(def) = rt.engine.get_definition("r4_poll_def") {
            assert_eq!(def.version, Some(1));
            converged = true;
            break;
        }
    }
    assert!(converged, "纯轮询兜底应在 ≤3s 内收敛（指纹→全量重载）");

    // 清理。
    for sql in [
        "DELETE FROM cmx_flow_instance WHERE definition_key = 'r4_poll_def'",
        "DELETE FROM cmx_flow_definition_version WHERE def_key = 'r4_poll_def'",
        "DELETE FROM cmx_flow_definition WHERE key = 'r4_poll_def'",
    ] {
        pg::exec(sql, vec![]).await;
    }
}

// ————————————————————— Redis 段 —————————————————————

/// 协议级收发：notify 发布 → 订阅回调收到（字段正确）。
#[tokio::test]
#[ignore]
async fn redis_notify_roundtrip() {
    let Some(url) = std::env::var("REDIS_URL").ok().filter(|u| !u.is_empty()) else {
        return;
    };
    // 全局单例一次 init（同进程其它 Redis 用例复用；不可重置——TEST_LOCK 思想，这里单用例）。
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

    let (tx, mut rx) = tokio::sync::mpsc::channel::<InvalidateMsg>(4);
    let tx = std::sync::Arc::new(tx);
    cmx_buffer::GlobalSubscriberManager::get()
        .register_channel_fn(
            cmx_flow_app::def_invalidate::INVALIDATE_CHANNEL,
            move |_ch, payload| {
                if let Ok(m) = serde_json::from_str::<InvalidateMsg>(payload) {
                    let _ = tx.try_send(m);
                }
            },
        )
        .await
        .expect("订阅注册失败");

    notify_invalidate("definition", "upsert", "r4_rt_key", Some(7)).await;
    let got = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
        .await
        .expect("3s 内应收到失效消息")
        .expect("消息不应为空");
    assert_eq!(got.kind, "definition");
    assert_eq!(got.action, "upsert");
    assert_eq!(got.key, "r4_rt_key");
    assert_eq!(got.version, Some(7));
    assert_eq!(got.tenant, "default");
    assert_eq!(got.src, cmx_flow_app::def_invalidate::node_id());
}
