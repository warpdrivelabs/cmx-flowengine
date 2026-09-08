//! R4.1 app 层测试：任务投影按实例 pin 版本取数 + 删版本护栏计数 + 待办行 version 读回。
//!
//! 内存段（始终可跑）：find_def_for_task 三段确定性 fallback、raw_todo_json 表单按 pin 版本
//! 定义取（表单是流程定义的一部分——发布新版本后在跑实例待办表单不错版，技术债 006 残余
//! 的核心用户可见面）。
//!
//! PG 段（#[ignore] 门控，TEST_PG_URL）：
//!   TEST_PG_URL=postgres://dbuser:pwd@host:5432/cmx_fico \
//!     cargo test -p cmx-flow-app --test r4_pin_app -- --ignored --nocapture
//! biz_link 待办行 definition_version 读回 + count_running_by_def_version 护栏口径。

use cmx_flow_bpmn::compile;
use cmx_flow_model::ProcessDefinition;

/// v1 图：t1(formKey=F1) → end；v2 图：t1(formKey=F2) → end。
fn v1_def() -> ProcessDefinition {
    let mut d = compile(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL"
             xmlns:flowable="http://flowable.org/bpmn"
             xmlns:cmx="http://cmx/flow">
  <process id="pin_proj" name="投影v1" isExecutable="true">
    <startEvent id="start"/>
    <sequenceFlow id="s0" sourceRef="start" targetRef="t1"/>
    <userTask id="t1" name="一审" cmx:formKey="F1" cmx:formMode="approve" cmx:formFields="amount"/>
    <sequenceFlow id="s1" sourceRef="t1" targetRef="done"/>
    <endEvent id="done"/>
  </process>
</definitions>"#,
    )
    .expect("v1 编译失败");
    d.version = Some(1);
    d
}

fn v2_def() -> ProcessDefinition {
    let mut d = compile(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL"
             xmlns:flowable="http://flowable.org/bpmn"
             xmlns:cmx="http://cmx/flow">
  <process id="pin_proj" name="投影v2" isExecutable="true">
    <startEvent id="start"/>
    <sequenceFlow id="s0" sourceRef="start" targetRef="t1"/>
    <userTask id="t1" name="一审" cmx:formKey="F2"/>
    <sequenceFlow id="s1" sourceRef="t1" targetRef="done"/>
    <endEvent id="done"/>
  </process>
</definitions>"#,
    )
    .expect("v2 编译失败");
    d.version = Some(2);
    d
}

/// 裸产物（version=None，测试直 deploy 形态）。
fn bare_def() -> ProcessDefinition {
    compile(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL"
             xmlns:flowable="http://flowable.org/bpmn">
  <process id="pin_proj" name="投影裸" isExecutable="true">
    <startEvent id="start"/>
    <sequenceFlow id="s0" sourceRef="start" targetRef="t1"/>
    <userTask id="t1" name="一审"/>
    <sequenceFlow id="s1" sourceRef="t1" targetRef="done"/>
    <endEvent id="done"/>
  </process>
</definitions>"#,
    )
    .expect("裸编译失败")
}

/// T1.3 核心：在跑实例（pin v1）的待办表单按 v1 定义取（F1），即使 active 已是 v2（F2）
/// ——表单是流程定义的一部分，随 pin 版本走，不随最新发布漂移。
#[tokio::test]
async fn todo_form_uses_pin_version() {
    let defs = vec![v1_def(), v2_def()]; // 装载序：active v1 先入（此时 v2 未发）——
    // 实际装载序为 build_for(active) → 发布 v2 后 hot_load 追加；此处模拟 [v1, v2]。

    let row = cmx_flow_app::biz_link::RawTodo {
        task_id: "t-1".into(),
        instance_id: "i-1".into(),
        node_bpmn_id: "t1".into(),
        name: Some("一审".into()),
        definition_key: "pin_proj".into(),
        definition_version: Some(1),
        business_key: None,
        variables_json: None,
        created_at: None,
        claimable: false,
        current_node: Some("t1".into()),
        element_value: None,
        org_id: Some("o1".to_string()),
        delegation_state: None,
    };
    // 表单投影 = 流程定义 IR（userTask cmx:formKey…），按 (key, pin 版本) 反查。
    let forms = cmx_flow_app::handlers::form_map_for_page(&defs, std::slice::from_ref(&row));
    let v = cmx_flow_app::handlers::raw_todo_json(&row, &defs, &forms);
    assert_eq!(v["formKey"], "F1", "pin v1 实例待办表单应按 v1 定义取");
    assert_eq!(v["formMode"], "approve");

    // pin v2 的实例 → 按 v2 定义取 F2（同节点不同版本可有不同表单）。
    let row2 = cmx_flow_app::biz_link::RawTodo { definition_version: Some(2), ..row };
    let forms2 = cmx_flow_app::handlers::form_map_for_page(&defs, std::slice::from_ref(&row2));
    let v2 = cmx_flow_app::handlers::raw_todo_json(&row2, &defs, &forms2);
    assert_eq!(v2["formKey"], "F2", "pin v2 实例待办表单应按 v2 定义取");

    // 定义不在装载集合（如历史归档）→ formKey null（前端按无表单纯审批渲染）。
    let row3 = cmx_flow_app::biz_link::RawTodo { definition_key: "gone".into(), ..row2 };
    let forms3 = cmx_flow_app::handlers::form_map_for_page(&defs, std::slice::from_ref(&row3));
    let v3 = cmx_flow_app::handlers::raw_todo_json(&row3, &defs, &forms3);
    assert!(v3["formKey"].is_null(), "定义缺失 → formKey null");
}

/// fallback 三段：pin miss 退裸装载条目；pin None 退首个（active）。
#[tokio::test]
async fn find_def_fallback_chain() {
    // 集合形态 A（生产）：[active v2, pinned v1]。
    let defs = vec![v2_def(), v1_def()];
    let hit = cmx_flow_app::handlers::find_def_for_task(&defs, "pin_proj", Some(1))
        .expect("pinned v1 应命中");
    assert_eq!(hit.version, Some(1));
    // 终态行 pin v9（不在集合）→ 退 active 近似（首个 key 匹配）。
    let fallback = cmx_flow_app::handlers::find_def_for_task(&defs, "pin_proj", Some(9))
        .expect("终态降级应退 active");
    assert_eq!(fallback.version, Some(2), "miss 应回退到 active");
    // pin None（存量回填前行）→ 直接退首个（active）。
    let none_pin = cmx_flow_app::handlers::find_def_for_task(&defs, "pin_proj", None)
        .expect("None pin 应退 active");
    assert_eq!(none_pin.version, Some(2));

    // 集合形态 B（裸装载）：pin Some(v) miss 退裸条目。
    let bare = vec![bare_def()];
    let via_bare = cmx_flow_app::handlers::find_def_for_task(&bare, "pin_proj", Some(3))
        .expect("应退裸装载条目");
    assert!(via_bare.version.is_none());
}

// ————————————————————— PG 段 —————————————————————

mod pg {
    use cmx_core::model::cell::DataValue;
    use cmx_database_pg::{DbConfig, DbType, SqlParams, execute_sql_with_params, get_default_pg_db_manager};

    // biz_link 内部 db() 走 current_flow_db_id()——无 scope/ConfigManager 时回退常量
    // FLOW_DB_ID（"fico-db"），故测试数据源必须以该 db_id 注册（对齐生产行为）。
    pub const DB_ID: &str = "fico-db";

    pub async fn setup() -> Option<()> {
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
        let store = cmx_flow_store_pg::PgRuntimeStore::new(DB_ID);
        store.ensure_schema().await.expect("运行态建表失败");
        Some(())
    }

    pub async fn exec(sql: &str, params: Vec<DataValue>) {
        execute_sql_with_params(DB_ID, None, sql, SqlParams::DataValues(params))
            .await
            .expect("执行失败");
    }

    pub async fn cleanup_instance(instance_id: &str) {
        for tbl in ["cmx_flow_task", "cmx_flow_token", "cmx_flow_incident"] {
            exec(
                &format!("DELETE FROM {tbl} WHERE instance_id = $1"),
                vec![DataValue::String(instance_id.into())],
            )
            .await;
        }
        exec(
            "DELETE FROM cmx_flow_hi_instance WHERE id = $1",
            vec![DataValue::String(instance_id.into())],
        )
        .await;
        exec(
            "DELETE FROM cmx_flow_instance WHERE id = $1",
            vec![DataValue::String(instance_id.into())],
        )
        .await;
    }
}

/// biz_link 待办行读回 definition_version（open_tasks_by_assignee 链路）。
#[tokio::test]
#[ignore]
async fn pg_todo_rows_carry_pin_version() {
    if pg::setup().await.is_none() {
        return;
    }
    let iid = "r4_app_todo_i1";
    pg::cleanup_instance(iid).await;
    // 需要一条定义行供回填不干扰（本用例只验读回，直接插实例+任务）。
    pg::exec(
        "INSERT INTO cmx_flow_instance (id, definition_key, definition_version, business_key, state, variables, created_at, updated_at, version) \
         VALUES ($1, 'r4_app_def', 3, 'R4-APP-1', 'ACTIVE', '{}'::jsonb, now(), now(), 0)",
        vec![cmx_core::model::cell::DataValue::String(iid.into())],
    )
    .await;
    pg::exec(
        "INSERT INTO cmx_flow_task (id, instance_id, token_id, node_bpmn_id, name, assignee, completed, created_at) \
         VALUES ('r4_app_todo_t1', $1, 'tok-1', 'n1', '一审', 'r4user', false, now())",
        vec![cmx_core::model::cell::DataValue::String(iid.into())],
    )
    .await;

    let page = cmx_flow_app::biz_link::open_tasks_by_assignee(
        "r4user",
        &cmx_flow_app::biz_link::TodoFilter::default(),
    )
    .await
    .expect("查待办失败");
    let row = page
        .rows
        .iter()
        .find(|r| r.task_id == "r4_app_todo_t1")
        .expect("应查到测试任务");
    assert_eq!(row.definition_version, Some(3), "待办行应带实例 pin 版本");
    assert_eq!(row.definition_key, "r4_app_def");

    pg::cleanup_instance(iid).await;
}

/// count_running_by_def_version（DEF_VERSION_REFERENCED 护栏口径）：只计 ACTIVE。
#[tokio::test]
#[ignore]
async fn pg_count_running_by_def_version() {
    if pg::setup().await.is_none() {
        return;
    }
    for (id, state, dv) in [
        ("r4_app_cnt_a", "ACTIVE", 1),
        ("r4_app_cnt_b", "ACTIVE", 1),
        ("r4_app_cnt_c", "COMPLETED", 1),
        ("r4_app_cnt_d", "ACTIVE", 2),
    ] {
        pg::cleanup_instance(id).await;
        pg::exec(
            "INSERT INTO cmx_flow_instance (id, definition_key, definition_version, state, variables, created_at, updated_at, version) \
             VALUES ($1, 'r4_app_def2', $2, $3, '{}'::jsonb, now(), now(), 0)",
            vec![
                cmx_core::model::cell::DataValue::String(id.into()),
                cmx_core::model::cell::DataValue::Int(dv),
                cmx_core::model::cell::DataValue::String(state.into()),
            ],
        )
        .await;
    }

    let n1 = cmx_flow_app::biz_link::count_running_by_def_version("r4_app_def2", 1)
        .await
        .expect("计数失败");
    assert_eq!(n1, 2, "只计 ACTIVE：a+b（c 终态、d 是 v2）");
    let n2 = cmx_flow_app::biz_link::count_running_by_def_version("r4_app_def2", 2)
        .await
        .expect("计数失败");
    assert_eq!(n2, 1);
    let n9 = cmx_flow_app::biz_link::count_running_by_def_version("r4_app_def2", 9)
        .await
        .expect("计数失败");
    assert_eq!(n9, 0);

    for id in ["r4_app_cnt_a", "r4_app_cnt_b", "r4_app_cnt_c", "r4_app_cnt_d"] {
        pg::cleanup_instance(id).await;
    }
}
