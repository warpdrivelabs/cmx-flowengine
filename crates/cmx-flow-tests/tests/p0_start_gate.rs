//! P0 集成：提交闸（D3：每次实例创建统一过闸）。
//!
//! 验证：缺配置 → ApprovalGateMissing（400 列全缺失节点）→ 配置齐放行 →
//! 生效组织回写 instance.org_id + __orgSource 留痕（D1/D7）→
//! callActivity 子流程拉起时子闸失败走 Incident（不抛错、可 retry）。

use std::sync::Arc;

use cmx_flow_bpmn::compile;
use cmx_flow_engine::{Engine, Error, InMemoryStore, RuntimeStore as _, Variables};
use cmx_flow_model::TokenState;
use serde_json::json;

use cmx_flow_tests::ApprovalSpec;

const MAIN: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL">
  <process id="gate_flow" name="闸测试" isExecutable="true">
    <startEvent id="s"/>
    <sequenceFlow id="f0" sourceRef="s" targetRef="submit"/>
    <userTask id="submit" name="提交"/>
    <sequenceFlow id="f1" sourceRef="submit" targetRef="any"/>
    <userTask id="any" name="会审"/>
    <sequenceFlow id="f2" sourceRef="any" targetRef="done"/>
    <endEvent id="done"/>
  </process>
</definitions>"#;

#[tokio::test]
async fn missing_config_lists_all_unconfigured_nodes() {
    let store = InMemoryStore::new();
    let mut engine = Engine::new(store);
    // 装配里**不含** gate_flow 的 submit 节点 → 闸拦截。
    cmx_flow_tests::install_approval(&mut engine, &[("gate_flow", &[ApprovalSpec::spec("any", "user(u2)")])]);
    engine.deploy(compile(MAIN).unwrap()).unwrap();
    let mut vars = Variables::new();
    vars.set("initiator", json!("u1"));
    let err = engine
        .start_process("gate_flow", vars, None)
        .await
        .unwrap_err();
    match err {
        Error::ApprovalGateMissing { org, def_key, nodes } => {
            assert_eq!((org.as_str(), def_key.as_str()), ("org-root", "gate_flow"));
            //闸错误一次列全缺失节点（v5：不再逐节点报错往返）。
            assert!(nodes.contains("submit"), "缺失清单应含 submit 节点：{nodes}");
            assert!(!nodes.contains("any"), "已配置的 any 不在缺失清单：{nodes}");
        }
        other => panic!("应为 ApprovalGateMissing，实际 {other:?}"),
    }
}

#[tokio::test]
async fn configured_flow_passes_gate_and_records_org() {
    let store = InMemoryStore::new();
    let mut engine = Engine::new(store.clone());
    cmx_flow_tests::install_approval(&mut engine, &[("gate_flow", &[ApprovalSpec::spec("submit", "user(u1)"), ApprovalSpec::spec("any", "user(u2)")])]);
    engine.deploy(compile(MAIN).unwrap()).unwrap();
    let mut vars = Variables::new();
    vars.set("initiator", json!("u1"));
    let started = engine
        .start_process("gate_flow", vars, None)
        .await
        .unwrap();
    assert_eq!(started.open_tasks.len(), 1);
    assert_eq!(started.open_tasks[0].assignee.as_deref(), Some("u1"));

    // D7 留痕：生效组织回写 + __orgSource=primary（param 未提供；夹具未登记主属的用户
    // 落测试缺省主属 org-root——生产无此缺省，两级链尽即 400）。
    let snap = store.load_snapshot(&started.instance_id).await.unwrap();
    assert_eq!(snap.instance.org_id.as_deref(), Some("org-root"));
    assert_eq!(
        snap.instance.variables.get("__orgSource").and_then(|v| v.as_str()),
        Some("primary"),
    );
    assert_eq!(snap.instance.dimensions.get("org").map(String::as_str), Some("org-root"));
}

#[tokio::test]
async fn explicit_org_param_wins_and_is_recorded() {
    let store = InMemoryStore::new();
    let mut engine = Engine::new(store.clone());
    cmx_flow_tests::install_approval(&mut engine, &[("gate_flow", &[ApprovalSpec::spec("submit", "user(u1)"), ApprovalSpec::spec("any", "user(u2)")])]);
    engine.deploy(compile(MAIN).unwrap()).unwrap();
    let started = engine
        .start_process_org("gate_flow", Variables::new(), None, Some("org-bj".into()))
        .await
        .unwrap();
    let snap = store.load_snapshot(&started.instance_id).await.unwrap();
    assert_eq!(snap.instance.org_id.as_deref(), Some("org-bj"));
    assert_eq!(
        snap.instance.variables.get("__orgSource").and_then(|v| v.as_str()),
        Some("param"),
    );
}

#[tokio::test]
async fn subflow_gate_failure_parks_parent_token_as_incident() {
    let store = InMemoryStore::new();
    let mut engine = Engine::new(store.clone());
    // 主流程配置齐全；子流程 fin_review **未配** → 子闸失败。
    cmx_flow_tests::install_approval(&mut engine, &[("gate_main", &[ApprovalSpec::spec("go", "user(u1)")])]);
    // 发起显式带 initiator：生产 D1 两级链（param → 主属）要求至少一级可解析。
    engine
        .deploy(compile(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL"
             xmlns:cmx="http://cmx/flow">
  <process id="gate_main" isExecutable="true">
    <startEvent id="s"/>
    <sequenceFlow id="f0" sourceRef="s" targetRef="go"/>
    <userTask id="go" name="发起"/>
    <sequenceFlow id="f1" sourceRef="go" targetRef="call"/>
    <callActivity id="call" name="子流程" cmx:calledElement="fin_review"/>
    <sequenceFlow id="f2" sourceRef="call" targetRef="e"/>
    <endEvent id="e"/>
  </process>
</definitions>"#,
        )
        .unwrap())
        .unwrap();
    engine
        .deploy(compile(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL">
  <process id="fin_review" isExecutable="true">
    <startEvent id="s"/>
    <sequenceFlow id="f0" sourceRef="s" targetRef="t"/>
    <userTask id="t" name="复核"/>
    <sequenceFlow id="f1" sourceRef="t" targetRef="e"/>
    <endEvent id="e"/>
  </process>
</definitions>"#,
        )
        .unwrap())
        .unwrap();

    let mut vars = Variables::new();
    vars.set("initiator", json!("u1"));
    let started = engine
        .start_process("gate_main", vars, None)
        .await
        .unwrap();
    // 办结 go → 令牌到 callActivity → 子闸失败 → 挂载点转 Incident（不抛错、无僵尸子实例）。
    let done = engine
        .complete_task(&started.instance_id, &started.open_tasks[0].id, Variables::new())
        .await
        .unwrap();
    assert_eq!(done.state, cmx_flow_engine::InstanceState::Active);
    let snap = store.load_snapshot(&started.instance_id).await.unwrap();
    let call_tok = snap.tokens.iter().find(|t| t.node_bpmn_id == "call").unwrap();
    assert_eq!(call_tok.state, TokenState::Incident, "子闸失败 → 挂载点 Incident");
    assert!(store.find_child_instances(&started.instance_id).await.unwrap().is_empty());
    assert_eq!(done.canceled_tasks.len(), 0);
}
