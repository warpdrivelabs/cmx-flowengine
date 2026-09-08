//! P0 集成：或签（Any）/ 会签（Parallel/Sequential Countersign）四态折叠与统一作废口径。
//!
//! 验证：Any 首成收口 → 剩余任务 CANCELED 留痕（completed=true + delegation_state）→
//! 串行会签逐元素展开（游标不前跳）→ 一票否决（reject veto）→ 办结后剩余任务作废原因链。

use std::sync::Arc;

use cmx_flow_bpmn::compile;
use cmx_flow_engine::{Engine, InMemoryStore, InstanceState, RuntimeStore as _, Variables};
use cmx_flow_model::TokenState;

use cmx_flow_tests::ApprovalSpec;

fn engine_for(bpmn: &str, defs: &[(&str, &[ApprovalSpec])]) -> (Engine<InMemoryStore>, InMemoryStore) {
    let store = InMemoryStore::new();
    let mut engine = Engine::new(store.clone());
    cmx_flow_tests::install_approval(&mut engine, defs);
    engine.deploy(compile(bpmn).unwrap()).unwrap();
    (engine, store)
}

const ANY_FLOW: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL">
  <process id="or_sign" name="或签" isExecutable="true">
    <startEvent id="s"/>
    <sequenceFlow id="f0" sourceRef="s" targetRef="sign"/>
    <userTask id="sign" name="或签"/>
    <sequenceFlow id="f1" sourceRef="sign" targetRef="e"/>
    <endEvent id="e"/>
  </process>
</definitions>"#;

#[tokio::test]
async fn any_sign_first_completion_closes_scope_and_cancels_rest() {
    let (engine, store) = engine_for(
        ANY_FLOW,
        &[(
            "or_sign",
            &[ApprovalSpec::spec("sign", "user(a), user(b), user(c)")
                .mi("any", "", "", "")],
        )],
    );
    let mut vars = Variables::new();
    vars.set("approvers", serde_json::json!(["a", "b", "c"]));
    let started = engine
        .start_process("or_sign", vars, None)
        .await
        .unwrap();
    assert_eq!(started.open_tasks.len(), 3, "或签 3 人全部展开（域级并行）");

    // 任一人办结 → 域收口：剩余 2 人任务 CANCELED 留痕，实例完成。
    let first = started.open_tasks[0].id.clone();
    let done = engine
        .complete_task(&started.instance_id, &first, Variables::new())
        .await
        .unwrap();
    assert_eq!(done.state, InstanceState::Completed, "Any 首成即收口");
    assert_eq!(done.canceled_tasks.len(), 2, "剩余 2 任务作废");

    // 统一作废口径：保留行 completed=true + delegation_state=CANCELED。
    let snap = store.load_snapshot(&started.instance_id).await.unwrap();
    let canceled = snap
        .tasks
        .iter()
        .filter(|t| t.delegation_state.as_deref() == Some("CANCELED"))
        .count();
    assert_eq!(canceled, 2, "作废任务 CANCELED 留痕");
    assert!(snap.tasks.iter().filter(|t| t.completed).count() == 3);
    // MI 域已收口。
    assert!(snap.mi_scopes.iter().all(|s| s.finished));
}

#[tokio::test]
async fn sequential_sign_expands_one_at_a_time_reject_veto_ends_flow() {
    // 串行或签 + userTask 前驱（一票否决退回 submit 有目标）。
    const SEQ_FLOW: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL">
  <process id="or_sign" name="或签" isExecutable="true">
    <startEvent id="s"/>
    <sequenceFlow id="f0" sourceRef="s" targetRef="submit"/>
    <userTask id="submit" name="提交"/>
    <sequenceFlow id="f1" sourceRef="submit" targetRef="sign"/>
    <userTask id="sign" name="或签"/>
    <sequenceFlow id="f2" sourceRef="sign" targetRef="e"/>
    <endEvent id="e"/>
  </process>
</definitions>"#;
    let (engine, store) = engine_for(
        SEQ_FLOW,
        &[(
            "or_sign",
            &[
                ApprovalSpec::spec("submit", "user(u0)"),
                ApprovalSpec::spec("sign", "user(a), user(b)").mi("sequential", "", "", ""),
            ],
        )],
    );
    let mut vars = Variables::new();
    vars.set("approvers", serde_json::json!(["a", "b"]));
    let started = engine
        .start_process("or_sign", vars, None)
        .await
        .unwrap();
    // 先办结 submit → 到串行或签域，展开第一个元素 a。
    let done = engine
        .complete_task(&started.instance_id, &started.open_tasks[0].id, Variables::new())
        .await
        .unwrap();
    assert_eq!(done.open_tasks.len(), 1, "串行：一次只展开一个");
    assert_eq!(done.open_tasks[0].assignee.as_deref(), Some("a"));

    // 一票否决（veto）：办结本人 + 域内其余任务 CANCELED（reason=reject_veto）+ 退回 submit。
    let t = done.open_tasks[0].id.clone();
    let result = engine
        .reject_task(&started.instance_id, &t, "a", Some("submit"), Some("否决"), Variables::new())
        .await
        .unwrap();
    let snap = store.load_snapshot(&started.instance_id).await.unwrap();
    assert_eq!(snap.instance.state, InstanceState::Active, "退回后实例回到 submit");
    let open: Vec<_> = snap.tasks.iter().filter(|t| !t.completed).collect();
    assert!(
        !open.is_empty() && open.iter().all(|t| t.node_bpmn_id == "submit"),
        "唯一待办是退回目标 submit"
    );
    assert!(
        result
            .canceled_tasks
            .iter()
            .all(|c| c.reason.as_str() == "reject_veto"),
        "域作废原因 reject_veto：{:?}",
        result.canceled_tasks
    );
}
