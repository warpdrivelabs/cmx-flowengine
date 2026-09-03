//! R4.5 测试：incident 自动重试多副本租约（技术债 008④）。
//!
//! 内存段（始终可跑）：分级决策纯 fn——CAS Conflict 保留租约 / 非 Conflict 立即释放。
//!
//! PG 段（#[ignore] + TEST_PG_URL）：租约协议级行为（注册测试数据源 + ensure_schema 建表
//! 后直插 OPEN incident 行，直调三个 fn）——两轮抢占互斥（异节点）/ 本节点重入 / 租约过期
//! 重抢 / keep=true 保留 / keep=false 释放后可抢 / 释放不动他节点租约。完整「双 poller 抢
//! 同一实例」竞态由双副本 E2E 覆盖。

// ————————————————————— 内存段 —————————————————————

/// 分级决策：Conflict（瞬态）→ 保留；其余（真实失败）→ 释放。
#[test]
fn keep_lease_decision() {
    use cmx_flow_engine::Error;
    let conflict = Error::Store(cmx_flow_model::StoreError::Conflict("已被并发修改".into()));
    assert!(
        cmx_flow_app::engine::incident_retry_keep_lease(&conflict),
        "CAS Conflict 应保留租约"
    );
    let backend = Error::Store(cmx_flow_model::StoreError::Backend("连接失败".into()));
    assert!(
        !cmx_flow_app::engine::incident_retry_keep_lease(&backend),
        "存储 Backend 错误应立即释放"
    );
    let not_found = Error::Store(cmx_flow_model::StoreError::InstanceNotFound("i1".into()));
    assert!(
        !cmx_flow_app::engine::incident_retry_keep_lease(&not_found),
        "实例不存在应立即释放"
    );
}

// ————————————————————— PG 段 —————————————————————

use cmx_core::model::cell::DataValue;
use cmx_database_pg::{DbConfig, DbType, SqlParams, execute_sql_with_params, get_default_pg_db_manager, query_sql};

const DB_ID: &str = "cmx_flow_r45_test";

/// 注册测试数据源 + 建表（TEST_PG_URL 未设 → None，调用方跳过）。
async fn setup_db() -> Option<()> {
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
    manager.register_data_source(cfg).await.expect("注册测试数据源失败");
    // ensure_schema 跑全部幂等 DDL（含 R4.5 新列 locked_by/lock_expires_at）。
    cmx_flow_store_pg::PgRuntimeStore::new(DB_ID)
        .ensure_schema()
        .await
        .expect("建表失败");
    Some(())
}

async fn exec(sql: &str, params: Vec<DataValue>) {
    execute_sql_with_params(DB_ID, None, sql, SqlParams::DataValues(params))
        .await
        .expect("SQL 执行失败");
}

async fn count(sql: &str) -> i64 {
    let ds = query_sql(DB_ID, None, sql, "r45_lease_q").await.expect("查询失败");
    let row = ds.iter().next().expect("应有结果行");
    match row.get_by_name(ds.schema.as_ref(), "v") {
        Some(DataValue::Int(n)) => *n,
        _ => panic!("应为整数"),
    }
}

/// 租约协议全链：抢占互斥 / 重入 / 过期重抢 / 分级释放。
#[tokio::test]
#[ignore]
async fn pg_incident_lease_protocol() {
    if setup_db().await.is_none() {
        return;
    }
    let iid = format!("r45-lease-{}", uuid::Uuid::new_v4().simple());
    // 直插两条 OPEN incident 行（同实例异节点——验证「实例粒度」一起锁）；时间列用 now()。
    exec(
        "INSERT INTO cmx_flow_incident (id, instance_id, node_bpmn_id, definition_key, reason, state, created_at, updated_at) \
         VALUES ($1, $2, 'n1', 'r45_def', 'test', 'OPEN', now(), now()), \
                ($3, $2, 'n2', 'r45_def', 'test', 'OPEN', now(), now())",
        vec![
            DataValue::String(format!("{iid}-a")),
            DataValue::String(iid.clone()),
            DataValue::String(format!("{iid}-b")),
        ],
    )
    .await;

    use cmx_flow_app::engine::{release_incident_lease, try_acquire_incident};

    // ① 两轮抢占互斥：node-a 抢到，node-b 被拒。
    assert!(try_acquire_incident(DB_ID, &iid, "node-a").await, "首次抢占应成功");
    assert!(!try_acquire_incident(DB_ID, &iid, "node-b").await, "异节点抢占应被拒");
    // 两行都被锁（实例粒度）。
    assert_eq!(
        count(&format!(
            "SELECT COUNT(*) AS v FROM cmx_flow_incident WHERE instance_id = '{iid}' AND locked_by = 'node-a'"
        ))
        .await,
        2
    );

    // ② 本节点重入（续租）。
    assert!(try_acquire_incident(DB_ID, &iid, "node-a").await, "本节点重入应成功");

    // ③ keep=true（Conflict）保留租约：node-c 仍抢不到。
    release_incident_lease(DB_ID, &iid, "node-a", true).await;
    assert!(!try_acquire_incident(DB_ID, &iid, "node-c").await, "保留租约期间他人应被拒");

    // ④ keep=false 立即释放 → node-c 可抢。
    release_incident_lease(DB_ID, &iid, "node-a", false).await;
    assert!(try_acquire_incident(DB_ID, &iid, "node-c").await, "释放后他人应可抢");

    // ⑤ 租约过期重抢：手工把过期时间拨到过去 → node-d 可抢（节点崩溃防死锁）。
    exec(
        &format!("UPDATE cmx_flow_incident SET lock_expires_at = now() - interval '1 hour' WHERE instance_id = '{iid}'"),
        vec![],
    )
    .await;
    assert!(try_acquire_incident(DB_ID, &iid, "node-d").await, "租约过期后应可重抢");

    // ⑥ 释放不动他节点租约：node-a 的释放不影响 node-d 持有的租约。
    release_incident_lease(DB_ID, &iid, "node-a", false).await;
    assert_eq!(
        count(&format!(
            "SELECT COUNT(*) AS v FROM cmx_flow_incident WHERE instance_id = '{iid}' AND locked_by = 'node-d'"
        ))
        .await,
        2,
        "他节点租约不应被清"
    );

    // 清理。
    exec(&format!("DELETE FROM cmx_flow_incident WHERE instance_id = '{iid}'"), vec![]).await;
}
