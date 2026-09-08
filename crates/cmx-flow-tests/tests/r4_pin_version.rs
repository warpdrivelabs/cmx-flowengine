//! R4.1 端到端：实例 pin 定义版本（技术债 006 残余）。
//!
//! 内存段（始终可跑）：注册表版本化语义——deploy_versioned 三态（pinned/active 双写/裸
//! deploy 清 pinned）、惰性 loader、None fallback、start 冻结版本。
//!
//! PG 段（#[ignore] 门控）：
//!   TEST_PG_URL=postgres://dbuser:pwd@host:5432/cmx_fico \
//!     cargo test -p cmx-flow-tests --test r4_pin_version -- --ignored --nocapture
//!
//! 验证：发起冻结 active_version 入实例行 → 发布 v2 后在跑实例仍按 v1 流程图推进 →
//! A9 迁移换版本 → 子流程混跑 → hi 归档带版本 → CAS 不覆写版本列 → 存量回填幂等。

use std::sync::Arc;

use cmx_flow_bpmn::compile;
use cmx_flow_engine::{Engine, InstanceState, InMemoryStore, RuntimeStore, Variables};
use cmx_flow_model::{DefinitionLoader, ProcessDefinition};

// ————————————————————— 内存段：注册表版本化语义 —————————————————————

/// 最小 BPMN：start → userTask(名称可参数化) → end。v1/v2 用不同节点 id 区分流程图。
fn bpmn(process_id: &str, task_id: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL">
  <process id="{process_id}" name="pin测试" isExecutable="true">
    <startEvent id="start"/>
    <sequenceFlow id="s0" sourceRef="start" targetRef="{task_id}"/>
    <userTask id="{task_id}" name="审批"/>
    <sequenceFlow id="s1" sourceRef="{task_id}" targetRef="done"/>
    <endEvent id="done"/>
  </process>
</definitions>"#
    )
}

fn vdef(xml: &str, version: i32) -> ProcessDefinition {
    let mut d = compile(xml).expect("编译应成功");
    d.version = Some(version);
    d
}

/// 固定返回一份产物的假 loader（记录装载请求）。
struct FakeLoader {
    asks: std::sync::Mutex<Vec<(String, i32)>>,
}

#[async_trait::async_trait]
impl DefinitionLoader for FakeLoader {
    async fn load(&self, key: &str, version: i32) -> Option<ProcessDefinition> {
        self.asks.lock().unwrap().push((key.to_string(), version));
        Some(vdef(&bpmn(key, "extra_task"), version))
    }
}

/// deploy_versioned 三态：promote=true 双写 active+pinned；promote=false 只写 pinned。
#[tokio::test]
async fn deploy_versioned_slots() {
    let mut engine = Engine::new(InMemoryStore::new());
    cmx_flow_tests::install_dynamic_approval(&mut engine, &["task_a", "task_b", "t1", "t2", "t3", "u1", "bf_t1", "cas_t1", "extra_task", "v2_only_task", "t1_extra", "sub_t1", "sub_v2_task", "p_t1"]);
    let loader = Arc::new(FakeLoader { asks: Default::default() });
    engine.set_definition_loader(loader.clone());

    // v1 以 active 身份装载（等价 build_for/hot_load 协议）。
    engine
        .deploy_versioned(vdef(&bpmn("pin_sem", "task_a"), 1), true)
        .expect("装载 v1");

    // v2 以纯 pin 身份装载（等价启动装载扩展）：不动 active。
    engine
        .deploy_versioned(vdef(&bpmn("pin_sem", "task_b"), 2), false)
        .expect("装载 v2(pin)");

    // active = v1（get_definition 永远取 active）。
    let active = engine.get_definition("pin_sem").expect("active 应存在");
    assert_eq!(active.version, Some(1));
    assert!(active.node_by_bpmn("task_a").is_some());

    // 双槽一致守护（D4）：装载协议（promote=true）后 active 槽与 pinned[active_version] 同版本。
    let via_pinned = engine
        .get_definition_versioned("pin_sem", Some(1))
        .await
        .expect("pinned[v1] 应存在");
    assert_eq!(via_pinned.version, active.version);
    assert_eq!(via_pinned.nodes.len(), active.nodes.len());

    // pinned v2 可按版本取，且不影响 active。
    let pin2 = engine
        .get_definition_versioned("pin_sem", Some(2))
        .await
        .expect("pinned[v2] 应存在");
    assert!(pin2.node_by_bpmn("task_b").is_some());
    assert_eq!(engine.get_definition("pin_sem").unwrap().version, Some(1));

    // loader 未被触发（内存已命中）。
    assert!(loader.asks.lock().unwrap().is_empty());
}

/// 惰性 loader：pinned miss → 回调装载 → 驻留（第二次取不再回调）。
#[tokio::test]
async fn lazy_loader_on_miss() {
    let mut engine = Engine::new(InMemoryStore::new());
    cmx_flow_tests::install_dynamic_approval(&mut engine, &["task_a", "task_b", "t1", "t2", "t3", "u1", "bf_t1", "cas_t1", "extra_task", "v2_only_task", "t1_extra", "sub_t1", "sub_v2_task", "p_t1"]);
    let loader = Arc::new(FakeLoader { asks: Default::default() });
    engine.set_definition_loader(loader.clone());

    // 只装 active v1；v9 不在内存。
    engine
        .deploy_versioned(vdef(&bpmn("pin_lazy", "t1"), 1), true)
        .expect("装载 v1");

    let d9 = engine
        .get_definition_versioned("pin_lazy", Some(9))
        .await
        .expect("miss 应回调 loader");
    assert_eq!(d9.version, Some(9));
    assert_eq!(loader.asks.lock().unwrap().as_slice(), [("pin_lazy".into(), 9)]);

    // 驻留：第二次取不再回调。
    let _ = engine
        .get_definition_versioned("pin_lazy", Some(9))
        .await
        .expect("驻留后应命中");
    assert_eq!(loader.asks.lock().unwrap().len(), 1);
}

/// 未命中且无 loader → DefinitionNotFound（含 key@v 详情）。
#[tokio::test]
async fn miss_without_loader_is_not_found() {
    let mut engine = Engine::new(InMemoryStore::new());
    cmx_flow_tests::install_dynamic_approval(&mut engine, &["task_a", "task_b", "t1", "t2", "t3", "u1", "bf_t1", "cas_t1", "extra_task", "v2_only_task", "t1_extra", "sub_t1", "sub_v2_task", "p_t1"]);
    let err = engine
        .get_definition_versioned("nope", Some(3))
        .await
        .expect_err("应报未部署");
    assert!(err.to_string().contains("nope@v3"), "{err}");
}

/// 裸 deploy（version=None）写 active 且清空 pinned（双槽一致不变量）。
#[tokio::test]
async fn bare_deploy_clears_pinned() {
    let mut engine = Engine::new(InMemoryStore::new());
    cmx_flow_tests::install_dynamic_approval(&mut engine, &["task_a", "task_b", "t1", "t2", "t3", "u1", "bf_t1", "cas_t1", "extra_task", "v2_only_task", "t1_extra", "sub_t1", "sub_v2_task", "p_t1"]);
    engine
        .deploy_versioned(vdef(&bpmn("pin_bare", "t1"), 1), true)
        .expect("装载 v1");
    engine
        .deploy_versioned(vdef(&bpmn("pin_bare", "t2"), 2), false)
        .expect("装载 v2(pin)");

    // 裸 deploy：恢复单产物不变量。
    engine.deploy(compile(&bpmn("pin_bare", "t3")).expect("编译"))
        .expect("裸部署");
    assert!(engine.get_definition("pin_bare").unwrap().node_by_bpmn("t3").is_some());
    // pinned 被清空：Some(2) 明确 miss → DefinitionNotFound（**不静默退 active**——
    // 静默回退会掩盖 pin 丢失，属于「pin 静默失效」反模式；裸 deploy 语义即宣告版本产物不可用）。
    let err = engine
        .get_definition_versioned("pin_bare", Some(2))
        .await
        .expect_err("裸 deploy 清 pinned 后 Some(2) 应 NotFound");
    assert!(err.to_string().contains("pin_bare@v2"), "{err}");
}

/// start 冻结：deploy_versioned 装载后发起，实例 definition_version = def.version；
/// 裸 deploy 发起的实例 pin=None（推进退 active）。
#[tokio::test]
async fn start_freezes_version() {

    // 版本化装载：pin v1。
    let mut engine = Engine::new(InMemoryStore::new());
    cmx_flow_tests::install_dynamic_approval(&mut engine, &["task_a", "task_b", "t1", "t2", "t3", "u1", "bf_t1", "cas_t1", "extra_task", "v2_only_task", "t1_extra", "sub_t1", "sub_v2_task", "p_t1"]);
    engine
        .deploy_versioned(vdef(&bpmn("pin_start", "t1"), 1), true)
        .expect("装载 v1");
    let r = engine
        .start_process("pin_start", Variables::new(), None)
        .await
        .expect("发起应成功");
    let snap = engine.store().load_snapshot(&r.instance_id).await.expect("载入失败");
    assert_eq!(snap.instance.definition_version, Some(1), "实例应冻结发起时版本");

    // 裸装载：pin=None。
    let mut engine2 = Engine::new(InMemoryStore::new());
    cmx_flow_tests::install_dynamic_approval(&mut engine2, &["task_a", "task_b", "t1", "t2", "t3", "u1", "bf_t1", "cas_t1", "extra_task", "v2_only_task", "t1_extra", "sub_t1", "sub_v2_task", "p_t1"]);
    engine2
        .deploy(compile(&bpmn("pin_start2", "t1")).expect("编译"))
        .expect("裸部署");
    let r2 = engine2
        .start_process("pin_start2", Variables::new(), None)
        .await
        .expect("发起应成功");
    let snap2 = engine2.store().load_snapshot(&r2.instance_id).await.expect("载入失败");
    assert_eq!(snap2.instance.definition_version, None);
}

/// active_definitions：每 key 恰一条 active（列表类端点用）；pin 历史版本不出现在列表。
#[tokio::test]
async fn active_definitions_lists_one_per_key() {
    let mut engine = Engine::new(InMemoryStore::new());
    cmx_flow_tests::install_dynamic_approval(&mut engine, &["task_a", "task_b", "t1", "t2", "t3", "u1", "bf_t1", "cas_t1", "extra_task", "v2_only_task", "t1_extra", "sub_t1", "sub_v2_task", "p_t1"]);
    engine
        .deploy_versioned(vdef(&bpmn("pin_list", "t1"), 1), true)
        .expect("装载 v1");
    engine
        .deploy_versioned(vdef(&bpmn("pin_list", "t2"), 2), false)
        .expect("装载 v2(pin)");
    engine
        .deploy_versioned(vdef(&bpmn("pin_list2", "u1"), 5), true)
        .expect("装载另一 key");

    let actives = engine.active_definitions();
    assert_eq!(actives.len(), 2, "每 key 恰一条: {actives:?}");
    let pin_list = actives.iter().find(|d| d.key == "pin_list").expect("应有 pin_list");
    assert_eq!(pin_list.version, Some(1), "pin_list 列表应只出 active v1");
}

// ————————————————————— PG 段：真库 pin 全链 —————————————————————

/// PG 门控工具（对齐 m5_1_pg 模式；TEST_PG_URL 缺省时跳过）。
#[cfg(test)]
mod pg {
    use super::*;
    use cmx_core::model::cell::DataValue;
    use cmx_database_pg::{DbConfig, DbType, SqlParams, execute_sql_with_params, get_default_pg_db_manager, query_sql_with_params};
    use cmx_flow_def::{DefinitionService, PgDefinitionStore};
    use cmx_flow_store_pg::PgRuntimeStore;

    pub const DB_ID: &str = "cmx_flow_r4_pin_test";

    /// 同库串行：5 个 PG 用例共用 setup/cleanup 与同库表，并行互相踩踏
    /// （A 的 cleanup 删 B 在用的行 / 池替换致 connection closed）——
    /// 进程内串行（event_store_pg TEST_LOCK 同款先例）。
    pub static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// 数据源注册收敛：并行用例各自 register 同一 db_id 会替换对方在用的池
    /// （registry.insert 直接覆盖 → 旧池 drop → connection closed）。
    static DB_READY: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

    pub async fn setup() -> Option<String> {
        let url = std::env::var("TEST_PG_URL").ok()?;
        DB_READY
            .get_or_init(|| async {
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
            })
            .await;
        Some(DB_ID.to_string())
    }

    /// 清理测试 key 的实例/定义数据（跨用例互不干扰）。
    pub async fn cleanup(def_keys: &[&str]) {
        for k in def_keys {
            let _ = execute_sql_with_params(
                DB_ID,
                None,
                "DELETE FROM cmx_flow_hi_instance WHERE definition_key = $1",
                SqlParams::DataValues(vec![DataValue::String((*k).into())]),
            )
            .await;
            let ids = query_sql_with_params(
                DB_ID,
                None,
                "SELECT id FROM cmx_flow_instance WHERE definition_key = $1",
                SqlParams::DataValues(vec![DataValue::String((*k).into())]),
                "r4_cleanup_ids",
            )
            .await;
            if let Ok(ds) = ids {
                let schema = ds.schema.as_ref();
                for row in ds.iter() {
                    if let Some(DataValue::String(id)) = row.get_by_name(schema, "id") {
                        for tbl in ["cmx_flow_task", "cmx_flow_token", "cmx_flow_incident", "cmx_flow_biz_link", "cmx_flow_task_comment"] {
                            let _ = execute_sql_with_params(
                                DB_ID,
                                None,
                                &format!("DELETE FROM {tbl} WHERE instance_id = $1"),
                                SqlParams::DataValues(vec![DataValue::String(id.clone())]),
                            )
                            .await;
                        }
                    }
                }
            }
            let _ = execute_sql_with_params(
                DB_ID,
                None,
                "DELETE FROM cmx_flow_instance WHERE definition_key = $1",
                SqlParams::DataValues(vec![DataValue::String((*k).into())]),
            )
            .await;
            for sql in [
                "DELETE FROM cmx_flow_definition_version WHERE def_key = $1",
                "DELETE FROM cmx_flow_definition WHERE key = $1",
            ] {
                let _ = execute_sql_with_params(
                    DB_ID,
                    None,
                    sql,
                    SqlParams::DataValues(vec![DataValue::String((*k).into())]),
                )
                .await;
            }
        }
    }

    /// 建引擎 + def service，并把 (key, active_version) 版本化装载进引擎（装载协议同 build_for）。
    pub async fn build(db_id: &str) -> (Engine<PgRuntimeStore>, DefinitionService<PgDefinitionStore>) {
        let store = PgRuntimeStore::new(db_id);
        store.ensure_schema().await.expect("运行态建表失败");
        let svc = DefinitionService::new(PgDefinitionStore::new(db_id));
        svc.ensure_schema().await.expect("定义建表失败");
        let mut engine = Engine::new(store);
        cmx_flow_tests::install_dynamic_approval(
            &mut engine,
            &["t1", "t2", "t1_extra", "v2_only_task", "sub_t1", "sub_v2_task", "p_t1", "cas_t1"],
        );
        (engine, svc)
    }

    /// 发布 + 版本化装载（promote=true），返回新版本号。
    pub async fn publish_and_load(
        engine: &Engine<PgRuntimeStore>,
        svc: &DefinitionService<PgDefinitionStore>,
        key: &str,
        xml: &str,
    ) -> i32 {
        svc.save_draft("R4 pin 测试", None, None, None, None, xml, None, Some("r4it".into()))
            .await
            .expect("存草稿失败");
        let v = svc.publish(key, None, Some("r4it".into())).await.expect("发布失败");
        let rec = svc.get_version(key, v).await.expect("取版本失败").expect("版本应存在");
        let mut def = compile(&rec.bpmn_xml).expect("编译失败");
        def.version = Some(v);
        engine.deploy_versioned(def, true).expect("装载失败");
        v
    }

    pub async fn instance_row(db_id: &str, id: &str) -> (Option<i64>, Option<String>) {
        let ds = query_sql_with_params(
            db_id,
            None,
            "SELECT definition_version, state FROM cmx_flow_instance WHERE id = $1",
            SqlParams::DataValues(vec![DataValue::String(id.to_string())]),
            "r4_inst_row",
        )
        .await
        .expect("查实例行失败");
        let schema = ds.schema.as_ref();
        ds.iter()
            .next()
            .map(|row| {
                let v = match row.get_by_name(schema, "definition_version") {
                    Some(DataValue::Int(v)) => Some(*v),
                    _ => None,
                };
                let s = match row.get_by_name(schema, "state") {
                    Some(DataValue::String(s)) => Some(s.clone()),
                    _ => None,
                };
                (v, s)
            })
            .expect("实例行应存在")
    }
}

/// T1.1：发布 v1 → start → 实例行 definition_version=1；
/// T1.2：改流程图发 v2 → complete → 下一任务仍为 **v1 流程图**的任务 → 推进终态。
#[tokio::test]
#[ignore]
async fn pg_pin_survives_new_publish() {
    let _g = pg::TEST_LOCK.lock().await;
    let Some(db) = pg::setup().await else { return };
    pg::cleanup(&["r4_pin_flow"]).await;
    let (engine, svc) = pg::build(&db).await;

    // v1：start → t1 → t1_extra(v1 独有节点) → end。
    let v1 = pg::publish_and_load(
        &engine,
        &svc,
        "r4_pin_flow",
        &bpmn_v1(),
    )
    .await;
    assert_eq!(v1, 1);

    let r = engine
        .start_process("r4_pin_flow", Variables::new(), Some("R4-PIN-1".into()))
        .await
        .expect("发起失败");
    let (dv, _) = pg::instance_row(&db, &r.instance_id).await;
    assert_eq!(dv, Some(1), "实例行应冻结 definition_version=1");

    // v2：流程图改道（t1 → v2_only_task → done，不再经过 t1_extra）。
    let v2 = pg::publish_and_load(
        &engine,
        &svc,
        "r4_pin_flow",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL">
  <process id="r4_pin_flow" name="R4v2" isExecutable="true">
    <startEvent id="start"/>
    <sequenceFlow id="s0" sourceRef="start" targetRef="v2_only_task"/>
    <userTask id="v2_only_task" name="v2专属"/>
    <sequenceFlow id="s1" sourceRef="v2_only_task" targetRef="done"/>
    <endEvent id="done"/>
  </process>
</definitions>"#,
    )
    .await;
    assert_eq!(v2, 2);
    assert_eq!(
        engine.get_definition("r4_pin_flow").unwrap().version,
        Some(2),
        "active 槽应已切 v2"
    );

    // 办结 v1 实例的首任务 t1 → 下一任务必须是 v1 图的 t1_extra（而非 v2 的 v2_only_task）。
    let task = &r.open_tasks[0];
    assert_eq!(task.node_bpmn_id, "t1");
    let after = engine
        .complete_task(&r.instance_id, &task.id, Variables::new())
        .await
        .expect("办结失败");
    assert!(
        after.open_tasks.iter().any(|t| t.node_bpmn_id == "t1_extra"),
        "在跑实例应按 pin v1 推进到 t1_extra，实际任务: {:?}",
        after.open_tasks.iter().map(|t| t.node_bpmn_id.clone()).collect::<Vec<_>>()
    );

    // 推进终态 + hi 归档断言（T1.8）。
    let t2 = &after.open_tasks[0];
    let done = engine
        .complete_task(&r.instance_id, &t2.id, Variables::new())
        .await
        .expect("办结失败");
    assert_eq!(done.state, InstanceState::Completed);

    let hi = query_hi_version(&db, &r.instance_id).await;
    assert_eq!(hi, Some(1), "hi 归档行应带 definition_version=1");

    pg::cleanup(&["r4_pin_flow"]).await;
}

fn bpmn_v1() -> String {
    r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL">
  <process id="r4_pin_flow" name="R4v1" isExecutable="true">
    <startEvent id="start"/>
    <sequenceFlow id="s0" sourceRef="start" targetRef="t1"/>
    <userTask id="t1" name="一审"/>
    <sequenceFlow id="s1" sourceRef="t1" targetRef="t1_extra"/>
    <userTask id="t1_extra" name="v1专属"/>
    <sequenceFlow id="s2" sourceRef="t1_extra" targetRef="done"/>
    <endEvent id="done"/>
  </process>
</definitions>"#
    .to_string()
}

async fn query_hi_version(db: &str, instance_id: &str) -> Option<i64> {
    use cmx_core::model::cell::DataValue;
    use cmx_database_pg::{SqlParams, query_sql_with_params};
    let ds = query_sql_with_params(
        db,
        None,
        "SELECT definition_version FROM cmx_flow_hi_instance WHERE id = $1",
        SqlParams::DataValues(vec![DataValue::String(instance_id.to_string())]),
        "r4_hi_row",
    )
    .await
    .expect("查 hi 行失败");
    let schema = ds.schema.as_ref();
    ds.iter()
        .next()
        .and_then(|row| match row.get_by_name(schema, "definition_version") {
            Some(DataValue::Int(v)) => Some(*v),
            _ => None,
        })
}

/// T1.6：A9 迁移换定义 → 实例 definition_version 落库切到目标版本（经 update_instance_cas）。
#[tokio::test]
#[ignore]
async fn pg_migration_switches_pin() {
    let _g = pg::TEST_LOCK.lock().await;
    let Some(db) = pg::setup().await else { return };
    pg::cleanup(&["r4_mig_dst"]).await;
    let (engine, svc) = pg::build(&db).await;

    // v1（process id 须与 key 一致——save_draft 以 XML process id 为准）：t1 → t1_extra。
    let v1_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL">
  <process id="r4_mig_dst" name="R4mig1" isExecutable="true">
    <startEvent id="start"/>
    <sequenceFlow id="s0" sourceRef="start" targetRef="t1"/>
    <userTask id="t1" name="一审"/>
    <sequenceFlow id="s1" sourceRef="t1" targetRef="t1_extra"/>
    <userTask id="t1_extra" name="v1专属"/>
    <sequenceFlow id="s2" sourceRef="t1_extra" targetRef="done"/>
    <endEvent id="done"/>
  </process>
</definitions>"#;
    pg::publish_and_load(&engine, &svc, "r4_mig_dst", v1_xml).await;

    let r = engine
        .start_process("r4_mig_dst", Variables::new(), None)
        .await
        .expect("发起失败");
    assert_eq!(pg::instance_row(&db, &r.instance_id).await.0, Some(1));

    // 迁移到 v2（同 key：发布 v2 后 validate+migrate 到同 key 目标）。
    let v2_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL">
  <process id="r4_mig_dst" name="R4mig2" isExecutable="true">
    <startEvent id="start"/>
    <sequenceFlow id="s0" sourceRef="start" targetRef="t1"/>
    <userTask id="t1" name="一审"/>
    <sequenceFlow id="s1" sourceRef="t1" targetRef="v2_only_task"/>
    <userTask id="v2_only_task" name="v2专属"/>
    <sequenceFlow id="s2" sourceRef="v2_only_task" targetRef="done"/>
    <endEvent id="done"/>
  </process>
</definitions>"#;
    pg::publish_and_load(&engine, &svc, "r4_mig_dst", v2_xml).await;

    let plan = cmx_flow_model::MigrationPlan {
        target_definition_key: "r4_mig_dst".into(),
        activity_mappings: [
            ("t1".to_string(), "t1".to_string()),
            ("t1_extra".to_string(), "v2_only_task".to_string()),
        ]
        .into_iter()
        .collect(),
    };
    engine
        .migrate_instance(&r.instance_id, &plan)
        .await
        .expect("迁移失败");

    // 落库断言（CAS 通道）：definition_version 应已切 2。
    let (dv, _) = pg::instance_row(&db, &r.instance_id).await;
    assert_eq!(dv, Some(2), "迁移后实例行应 pin v2");

    // 迁移后按 v2 推进：办结 t1 → 下一任务 v2_only_task。
    let snap = engine.store().load_snapshot(&r.instance_id).await.expect("载入失败");
    let t = snap.tasks.iter().find(|t| !t.completed).expect("应有在办任务");
    let after = engine
        .complete_task(&r.instance_id, &t.id, Variables::new())
        .await
        .expect("办结失败");
    assert!(after.open_tasks.iter().any(|t| t.node_bpmn_id == "v2_only_task"));

    pg::cleanup(&["r4_mig_dst"]).await;
}

/// T1.7：子流程混跑——父停首 userTask 期间发子定义 v2 → complete 后子实例 pin 子 v2、父仍 pin v1。
#[tokio::test]
#[ignore]
async fn pg_subflow_pins_own_active() {
    let _g = pg::TEST_LOCK.lock().await;
    let Some(db) = pg::setup().await else { return };
    pg::cleanup(&["r4_sub_parent", "r4_sub_child"]).await;
    let (engine, svc) = pg::build(&db).await;

    // 子定义 v1：start → sub_t1 → end。
    pg::publish_and_load(
        &engine,
        &svc,
        "r4_sub_child",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL">
  <process id="r4_sub_child" name="子v1" isExecutable="true">
    <startEvent id="start"/>
    <sequenceFlow id="s0" sourceRef="start" targetRef="sub_t1"/>
    <userTask id="sub_t1" name="子一审"/>
    <sequenceFlow id="s1" sourceRef="sub_t1" targetRef="done"/>
    <endEvent id="done"/>
  </process>
</definitions>"#,
    )
    .await;

    // 父：start → p_t1 → callActivity → p_end。父 pin 的是父定义的 v1。
    let parent_v1 = pg::publish_and_load(
        &engine,
        &svc,
        "r4_sub_parent",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL">
  <process id="r4_sub_parent" name="父v1" isExecutable="true">
    <startEvent id="start"/>
    <sequenceFlow id="s0" sourceRef="start" targetRef="p_t1"/>
    <userTask id="p_t1" name="父一审"/>
    <sequenceFlow id="s1" sourceRef="p_t1" targetRef="call"/>
    <callActivity id="call" name="调子" calledElement="r4_sub_child"/>
    <sequenceFlow id="s2" sourceRef="call" targetRef="done"/>
    <endEvent id="done"/>
  </process>
</definitions>"#,
    )
    .await;

    let r = engine
        .start_process("r4_sub_parent", Variables::new(), None)
        .await
        .expect("发起失败");
    assert_eq!(pg::instance_row(&db, &r.instance_id).await.0, Some(parent_v1 as i64));

    // 父停在 p_t1 期间：子定义发布 v2（流程图改道 sub_v2_task）。
    pg::publish_and_load(
        &engine,
        &svc,
        "r4_sub_child",
        r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL">
  <process id="r4_sub_child" name="子v2" isExecutable="true">
    <startEvent id="start"/>
    <sequenceFlow id="s0" sourceRef="start" targetRef="sub_v2_task"/>
    <userTask id="sub_v2_task" name="子v2专属"/>
    <sequenceFlow id="s1" sourceRef="sub_v2_task" targetRef="done"/>
    <endEvent id="done"/>
  </process>
</definitions>"#,
    )
    .await;

    // 办结父 p_t1 → 触发 callActivity → 子实例 pin 子定义**发起时刻** active（v2）。
    // complete 返回的 open_tasks 只含父实例视图（父停 WaitingSubflow 无任务）——
    // 子任务从 find_child_instances + load_snapshot 查（对齐 m5_1_pg 模式）。
    let t = &r.open_tasks[0];
    engine
        .complete_task(&r.instance_id, &t.id, Variables::new())
        .await
        .expect("办结失败");

    // 子实例行冻结 v2；父仍 pin v1。
    use cmx_flow_engine::RuntimeStore;
    let children = engine
        .store()
        .find_child_instances(&r.instance_id)
        .await
        .expect("查子实例失败");
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].definition_version, Some(2), "子实例应 pin 子 v2");
    let sub_snap = engine
        .store()
        .load_snapshot(&children[0].id)
        .await
        .expect("载入子失败");
    assert!(
        sub_snap.tasks.iter().any(|t| !t.completed && t.node_bpmn_id == "sub_v2_task"),
        "子实例应按子定义 v2 起步（发起时刻 active），任务: {:?}",
        sub_snap.tasks.iter().map(|t| t.node_bpmn_id.clone()).collect::<Vec<_>>()
    );
    assert_eq!(
        pg::instance_row(&db, &r.instance_id).await.0,
        Some(parent_v1 as i64),
        "父仍 pin v1"
    );

    pg::cleanup(&["r4_sub_parent", "r4_sub_child"]).await;
}

/// T1.5：存量回填——手工置 NULL 后重跑 ensure_schema → 回填 = 主表 active_version；
/// 孤儿行（无 active 版本的 key）保持 NULL；>200 孤儿不遮蔽可回填行。
#[tokio::test]
#[ignore]
async fn pg_backfill_is_idempotent_and_orphan_safe() {
    use cmx_core::model::cell::DataValue;
    use cmx_database_pg::{SqlParams, execute_sql_with_params, query_sql_with_params};

    let _g = pg::TEST_LOCK.lock().await;
    let Some(db) = pg::setup().await else { return };
    pg::cleanup(&["r4_backfill"]).await;
    let (engine, svc) = pg::build(&db).await;

    let v = pg::publish_and_load(
        &engine,
        &svc,
        "r4_backfill",
        &bpmn("r4_backfill", "bf_t1"),
    )
    .await;
    let r = engine
        .start_process("r4_backfill", Variables::new(), None)
        .await
        .expect("发起失败");
    assert_eq!(pg::instance_row(&db, &r.instance_id).await.0, Some(v as i64));

    // 手工置 NULL 模拟存量行 + 造 >200 孤儿（无匹配定义的 key）。
    execute_sql_with_params(
        &db,
        None,
        "UPDATE cmx_flow_instance SET definition_version = NULL WHERE id = $1",
        SqlParams::DataValues(vec![DataValue::String(r.instance_id.clone())]),
    )
    .await
    .expect("置 NULL 失败");
    for i in 0..205 {
        execute_sql_with_params(
            &db,
            None,
            "INSERT INTO cmx_flow_instance (id, definition_key, state, variables, created_at, updated_at, version) \
             VALUES ($1, $2, 'ACTIVE', '{}'::jsonb, now(), now(), 0)",
            SqlParams::DataValues(vec![
                DataValue::String(format!("r4_orphan_{i}")),
                DataValue::String("r4_orphan_def".into()),
            ]),
        )
        .await
        .expect("造孤儿失败");
    }

    // 重跑 ensure_schema（回填在此内）。
    let store = cmx_flow_store_pg::PgRuntimeStore::new(&db);
    store.ensure_schema().await.expect("重跑建表失败");

    // 可回填行已被回填（孤儿不遮蔽批窗）。
    assert_eq!(pg::instance_row(&db, &r.instance_id).await.0, Some(v as i64));
    // 孤儿保持 NULL。
    let ds = query_sql_with_params(
        &db,
        None,
        "SELECT definition_version FROM cmx_flow_instance WHERE id = 'r4_orphan_0'",
        SqlParams::DataValues(vec![]),
        "r4_orphan_row",
    )
    .await
    .expect("查孤儿失败");
    assert!(matches!(
        ds.iter().next().and_then(|row| row.get_by_name(ds.schema.as_ref(), "definition_version")),
        None | Some(DataValue::Null)
    ));

    // 清理孤儿。
    for i in 0..205 {
        let _ = execute_sql_with_params(
            &db,
            None,
            "DELETE FROM cmx_flow_instance WHERE id = $1",
            SqlParams::DataValues(vec![DataValue::String(format!("r4_orphan_{i}"))]),
        )
        .await;
    }
    pg::cleanup(&["r4_backfill"]).await;
}

/// T1.9：CAS 推进链不覆写 definition_version——成功推进后乐观锁 version 增长而 pin 列恒定；
/// 冲突路径（旧快照二次保存，对齐 cas_conflict_pg 模式）整体回滚不落任何列。
#[tokio::test]
#[ignore]
async fn pg_cas_keeps_pin_version() {
    use cmx_core::model::cell::DataValue;
    use cmx_database_pg::{SqlParams, execute_sql_with_params};
    use cmx_flow_engine::RuntimeStore;

    let _g = pg::TEST_LOCK.lock().await;
    let Some(db) = pg::setup().await else { return };
    pg::cleanup(&["r4_cas_pin"]).await;
    let (engine, svc) = pg::build(&db).await;
    pg::publish_and_load(&engine, &svc, "r4_cas_pin", &bpmn("r4_cas_pin", "cas_t1")).await;

    let r = engine
        .start_process("r4_cas_pin", Variables::new(), None)
        .await
        .expect("发起失败");
    let t = &r.open_tasks[0];

    // 成功推进一轮：complete 后乐观锁 version 增长，definition_version 恒为 1
    // （complete_task 内部重 load 最新快照，外部 bump 不构成其冲突）。
    let before = engine
        .store()
        .load_snapshot(&r.instance_id)
        .await
        .expect("载入失败");
    engine
        .complete_task(&r.instance_id, &t.id, Variables::new())
        .await
        .expect("办结失败");
    let after = engine
        .store()
        .load_snapshot(&r.instance_id)
        .await
        .expect("载入失败");
    assert!(after.version > before.version, "乐观锁版本应增长");
    assert_eq!(after.instance.definition_version, Some(1), "pin 列不随推进变化");
    assert_eq!(pg::instance_row(&db, &r.instance_id).await.0, Some(1));

    // 冲突路径：构造版本落后于库的快照再 save → Conflict 整体回滚，不落任何列。
    let stale = engine
        .store()
        .load_snapshot(&r.instance_id)
        .await
        .expect("载入失败");
    execute_sql_with_params(
        &db,
        None,
        "UPDATE cmx_flow_instance SET version = version + 1 WHERE id = $1",
        SqlParams::DataValues(vec![DataValue::String(r.instance_id.clone())]),
    )
    .await
    .expect("bump version 失败");
    let err = engine
        .store()
        .save_snapshot(&stale)
        .await
        .expect_err("旧快照保存应冲突");
    assert!(err.to_string().contains("并发") || err.to_string().contains("conflict"), "{err}");
    assert_eq!(pg::instance_row(&db, &r.instance_id).await.0, Some(1), "冲突回滚不落列");

    pg::cleanup(&["r4_cas_pin"]).await;
}
