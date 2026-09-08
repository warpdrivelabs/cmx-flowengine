//! P0 集成：auto_pass 三通道——空集合跳过（empty_policy=auto_pass）、元素解析 0 人跳过、
//! 发起人自审自动通过（self_approval=auto_pass，仅 Single 通道消费）。
//!
//! 留痕口径：任务行 assignee='system' + completed=true（历史可见，报表可单列）；
//! auto_passed 结果由引擎返回（app 层据此合成 created+completed 事件 + APPROVE_AUTO 意见）。

use std::sync::Arc;

use cmx_flow_bpmn::compile;
use cmx_flow_engine::{Engine, InMemoryStore, InstanceState, RuntimeStore as _, Variables};
use cmx_flow_model::{EmptyPolicy, SelfApproval};

use cmx_flow_tests::ApprovalSpec;

const FLOW: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL">
  <process id="ap_flow" isExecutable="true">
    <startEvent id="s"/>
    <sequenceFlow id="f0" sourceRef="s" targetRef="sign"/>
    <userTask id="sign" name="会签"/>
    <sequenceFlow id="f1" sourceRef="sign" targetRef="e"/>
    <endEvent id="e"/>
  </process>
</definitions>"#;

fn engine_with(spec: cmx_flow_tests::ApprovalSpec) -> (Engine<InMemoryStore>, InMemoryStore) {
    let store = InMemoryStore::new();
    let mut engine = Engine::new(store.clone());
    cmx_flow_tests::install_approval(&mut engine, &[("ap_flow", &[spec])]);
    engine.deploy(compile(FLOW).unwrap()).unwrap();
    (engine, store)
}

#[tokio::test]
async fn empty_collection_with_auto_pass_policy_skips_node() {
    // 空集合 + empty_policy=auto_pass → 域跳过 → 直达完成（旧行为的显式恢复口径）。
    let (engine, store) = engine_with(
        ApprovalSpec::spec("sign", "")
            .mi("parallel", "approvers", "approver", "")
            .auto_pass(),
    );
    let mut vars = Variables::new();
    vars.set("approvers", serde_json::json!([]));
    let started = engine.start_process("ap_flow", vars, None).await.unwrap();
    assert_eq!(started.state, InstanceState::Completed, "空集合 AutoPass 跳过节点");
    assert_eq!(started.auto_passed.len(), 1, "域级跳过建留痕任务");
    let snap = store.load_snapshot(&started.instance_id).await.unwrap();
    assert_eq!(snap.tasks.len(), 1, "留痕：任务行 assignee=system + completed=true");
    assert_eq!(snap.tasks[0].assignee.as_deref(), Some("system"));
    assert!(snap.tasks[0].completed);
    assert_eq!(snap.tasks[0].node_bpmn_id, "sign");
}

#[tokio::test]
async fn empty_collection_default_policy_parks_incident() {
    // 缺省 empty_policy=incident → 空集合停靠（与 AutoPass 形成口径对照）。
    let (engine, _store) = engine_with(ApprovalSpec::spec("sign", "").mi("parallel", "approvers", "approver", ""));
    let mut vars = Variables::new();
    vars.set("approvers", serde_json::json!([]));
    let started = engine.start_process("ap_flow", vars, None).await.unwrap();
    assert_eq!(started.state, InstanceState::Active, "缺省口径停靠 Incident");
    assert!(started.open_tasks.is_empty());
}

#[tokio::test]
async fn self_approval_autopass_records_system_task() {
    // 发起人 = 唯一审批人 + self_approval=auto_pass → 建任务即自动通过（system 留痕）。
    let (engine, store) = engine_with(
        ApprovalSpec::spec("sign", "user(${initiator})").self_approval_auto(),
    );
    let mut vars = Variables::new();
    vars.set("initiator", serde_json::json!("u_self"));
    let started = engine.start_process("ap_flow", vars, None).await.unwrap();
    assert_eq!(started.state, InstanceState::Completed, "自审自动通过 → 流程完成");
    assert_eq!(started.auto_passed.len(), 1, "返回 auto_passed 供 app 层合成事件/意见");
    assert_eq!(started.auto_passed[0].node_bpmn_id, "sign");
    assert_eq!(started.auto_passed[0].resolved.len(), 1);

    // 留痕：任务行 assignee=system + completed=true。
    let snap = store.load_snapshot(&started.instance_id).await.unwrap();
    assert_eq!(snap.tasks.len(), 1);
    assert_eq!(snap.tasks[0].assignee.as_deref(), Some("system"));
    assert!(snap.tasks[0].completed);
}

#[tokio::test]
async fn self_approval_normal_keeps_task_for_initiator() {
    // 缺省 self_approval=normal：发起人是唯一审批人 → 照常建任务（不自审通过）。
    let (engine, store) = engine_with(ApprovalSpec::spec("sign", "user(${initiator})"));
    let mut vars = Variables::new();
    vars.set("initiator", serde_json::json!("u_self"));
    let started = engine.start_process("ap_flow", vars, None).await.unwrap();
    assert_eq!(started.state, InstanceState::Active);
    assert_eq!(started.open_tasks.len(), 1);
    assert_eq!(started.open_tasks[0].assignee.as_deref(), Some("u_self"));
    let _ = EmptyPolicy::Incident; // 口径文档引用
    let _ = SelfApproval::Normal;
    let _ = store;
}
