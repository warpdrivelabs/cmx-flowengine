//! P0 集成：减签（remove_sign）——减某人 + 连带其下游 + 父任务恢复 + 台账留痕 + reason 必填。
//!
//! 加签（before 前加签）：原任务 SUSPENDED 挂起 → 子任务办结回归父任务。
//! 减签：把某人的待办（含加签子任务链）作废（CANCELED, reason=remove_sign），
//! 被挂起的父任务恢复为可办。

use std::sync::Arc;

use cmx_flow_bpmn::compile;
use cmx_flow_engine::{Engine, InMemoryStore, InstanceState, RuntimeStore as _, Variables};

use cmx_flow_tests::ApprovalSpec;

const FLOW: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL">
  <process id="rs_flow" isExecutable="true">
    <startEvent id="s"/>
    <sequenceFlow id="f0" sourceRef="s" targetRef="t"/>
    <userTask id="t" name="审批"/>
    <sequenceFlow id="f1" sourceRef="t" targetRef="e"/>
    <endEvent id="e"/>
  </process>
</definitions>"#;

#[tokio::test]
async fn remove_sign_requires_reason() {
    let store = InMemoryStore::new();
    let mut engine = Engine::new(store);
    cmx_flow_tests::install_approval(&mut engine, &[("rs_flow", &[ApprovalSpec::spec("t", "user(boss)")])]);
    engine.deploy(compile(FLOW).unwrap()).unwrap();
    let started = engine
        .start_process("rs_flow", Variables::new(), None)
        .await
        .unwrap();
    let task = &started.open_tasks[0];
    // reason 缺失/空白 → 拒绝（审计硬要求）。
    let err = engine
        .remove_sign(&started.instance_id, &task.id, "boss", "someone", None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("原因"), "reason 必填：{err}");
}

#[tokio::test]
async fn add_sign_suspends_parent_then_remove_sign_restores_it() {
    let store = InMemoryStore::new();
    let mut engine = Engine::new(store.clone());
    cmx_flow_tests::install_approval(&mut engine, &[("rs_flow", &[ApprovalSpec::spec("t", "user(boss)")])]);
    engine.deploy(compile(FLOW).unwrap()).unwrap();
    let started = engine
        .start_process("rs_flow", Variables::new(), None)
        .await
        .unwrap();
    let parent_id = started.open_tasks[0].id.clone();
    assert_eq!(started.open_tasks[0].assignee.as_deref(), Some("boss"));

    // 前加签：boss 把任务给 clerk 先办 → 父任务 SUSPENDED，子任务 assignee=clerk。
    engine
        .add_sign(
            &started.instance_id,
            &parent_id,
            "boss",
            "clerk",
            true,
            Some("先让clerk补材料"),
        )
        .await
        .unwrap();
    let snap = store.load_snapshot(&started.instance_id).await.unwrap();
    let parent = snap.tasks.iter().find(|t| t.id == parent_id).unwrap();
    assert_eq!(
        parent.delegation_state.as_deref(),
        Some("SUSPENDED"),
        "前加签后父任务挂起"
    );
    let child = snap
        .tasks
        .iter()
        .find(|t| t.parent_task_id.as_deref() == Some(parent_id.as_str()) && !t.completed)
        .expect("加签子任务存在");
    assert_eq!(child.assignee.as_deref(), Some("clerk"));
    eprintln!("DIAG-after-addsign tokens={:?}", snap.tokens.iter().map(|t| (t.id.clone(), format!("{:?}", t.state))).collect::<Vec<_>>());
    eprintln!("DIAG-after-addsign child.token_id={:?}", child.token_id);

    // 减签：把 clerk 的子任务减掉（reason 必填）→ 子任务链 CANCELED（reason=remove_sign）→
    // 父任务恢复 SUSPENDED → NULL，boss 可继续办理。
    let result = engine
        .remove_sign(
            &started.instance_id,
            &child.id,
            "boss",
            "clerk",
            Some("材料已补齐，无需clerk处理"),
        )
        .await
        .unwrap();
    assert_eq!(result.canceled_tasks.len(), 1, "子任务作废留痕");

    let snap = store.load_snapshot(&started.instance_id).await.unwrap();
    let child = snap.tasks.iter().find(|t| t.id == child.id).unwrap();
    assert!(child.completed, "子任务已了结");
    assert_eq!(child.delegation_state.as_deref(), Some("CANCELED"));
    let parent = snap.tasks.iter().find(|t| t.id == parent_id).unwrap();
    assert_eq!(
        parent.delegation_state, None,
        "父任务从 SUSPENDED 恢复可办"
    );
    assert!(!parent.completed, "父任务仍待 boss 办理");

    eprintln!("DIAG tokens={:?}", snap.tokens.iter().map(|t| (t.id.clone(), format!("{:?}", t.state))).collect::<Vec<_>>());
    eprintln!("DIAG parent.token_id={:?} parent.state={:?}", parent.token_id, parent.delegation_state);

    // 恢复后 boss 可正常办结 → 流程完成。
    let done = engine
        .complete_task(&started.instance_id, &parent_id, Variables::new())
        .await
        .unwrap();
    assert_eq!(done.state, InstanceState::Completed);
}
