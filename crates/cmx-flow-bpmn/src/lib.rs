/*
 * @Describe: cmx-flow-bpmn —— BPMN 2.0 XML 编译器。
 *
 * 对外仅暴露 `compile(xml) -> ProcessDefinition`。BPMN 作为交换格式，编译成中立 IR 后
 * 引擎不再接触 XML。M1 支持子集：startEvent / endEvent / userTask / serviceTask /
 * exclusiveGateway + 带条件 sequenceFlow；遇到未支持的活动类元素显式报错而非静默丢弃。
 *
 * P0 审批定义抽离后：userTask **零审批属性**——携带 assignee/candidates/cc/formKey 等
 * 遗留属性或 multiInstanceLoopCharacteristics 时 **warn 并忽略、编译继续**（见
 * compiler::parse_user_task；运行时发起闸兜底，配置一律改在「审批定义」工作台维护）。
 */

pub mod compiler;
pub mod error;

pub use compiler::compile;
pub use error::{Error, Result};

/// 测试专用：极简 WARN 捕获 subscriber（无第三方依赖，`with_default` 线程局部作用域，
/// 并行测试安全）。供 compiler / lib 两处契约测试断言「降级为警告」契约。
#[cfg(test)]
pub(crate) mod warn_capture {
    use std::sync::{Arc, Mutex};

    use tracing::field::{Field, Visit};
    use tracing::{Event, Id, Metadata, Subscriber, subscriber::with_default};

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<String>>>);

    /// 只收 message 字段的访问器（结构化字段忽略）。
    struct MsgVisitor(String);
    impl Visit for MsgVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.0 = format!("{value:?}");
            }
        }
    }

    impl Subscriber for Capture {
        fn enabled(&self, _meta: &Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _attrs: &tracing::span::Attributes<'_>) -> Id {
            Id::from_u64(1)
        }
        fn record(&self, _span: &Id, _values: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}
        fn event(&self, event: &Event<'_>) {
            if *event.metadata().level() == tracing::Level::WARN {
                let mut v = MsgVisitor(String::new());
                event.record(&mut v);
                self.0.lock().unwrap().push(v.0);
            }
        }
        fn enter(&self, _span: &Id) {}
        fn exit(&self, _span: &Id) {}
    }

    /// 在捕获作用域内执行 `f`，返回捕获到的全部 WARN 消息与 `f` 的结果。
    pub(crate) fn capture_warns<R>(f: impl FnOnce() -> R) -> (Vec<String>, R) {
        let cap = Capture::default();
        let r = with_default(cap.clone(), f);
        (cap.0.lock().unwrap().clone(), r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cmx_flow_model::NodeKind;

    const SAMPLE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL"
             xmlns:flowable="http://flowable.org/bpmn"
             targetNamespace="http://cmx/flow">
  <process id="leave_request" name="请假审批" isExecutable="true">
    <startEvent id="start" name="发起"/>
    <sequenceFlow id="f1" sourceRef="start" targetRef="review"/>
    <userTask id="review" name="经理审批"/>
    <sequenceFlow id="f2" sourceRef="review" targetRef="gw"/>
    <exclusiveGateway id="gw" name="金额判断" default="f_small"/>
    <sequenceFlow id="f_big" sourceRef="gw" targetRef="director">
      <conditionExpression xsi:type="tFormalExpression"
           xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">${amount &gt; 1000}</conditionExpression>
    </sequenceFlow>
    <sequenceFlow id="f_small" sourceRef="gw" targetRef="done"/>
    <userTask id="director" name="总监审批"/>
    <sequenceFlow id="f3" sourceRef="director" targetRef="done"/>
    <endEvent id="done" name="结束"/>
  </process>
</definitions>"#;

    #[test]
    fn compiles_sample_process() {
        let def = compile(SAMPLE).expect("应能编译样例流程");
        assert_eq!(def.key, "leave_request");
        assert_eq!(def.name.as_deref(), Some("请假审批"));
        // 5 个流程节点：start, review, gw, director, done。
        assert_eq!(def.nodes.len(), 5);

        // start 指向 startEvent
        assert!(matches!(def.node(def.start).kind, NodeKind::StartEvent));

        // userTask 编译为空结构（审批配置在「审批定义」，BPMN 零审批属性）。
        let review = def.node_by_bpmn("review").unwrap();
        match &review.kind {
            NodeKind::UserTask(ut) => assert_eq!(*ut, cmx_flow_model::UserTask {}),
            other => panic!("review 应为 userTask，实际 {other:?}"),
        }

        // 网关有两条出边，f_small 为 default，f_big 带条件
        let gw = def.node_by_bpmn("gw").unwrap();
        assert_eq!(gw.outgoing.len(), 2);
        let big = gw.outgoing.iter().find(|f| f.bpmn_id == "f_big").unwrap();
        let small = gw.outgoing.iter().find(|f| f.bpmn_id == "f_small").unwrap();
        assert!(big.condition.is_some(), "f_big 应带条件");
        assert!(big.condition.as_deref().unwrap().contains("amount"));
        assert!(small.is_default, "f_small 应为 default");
    }

    #[test]
    fn rejects_missing_start() {
        let xml = r#"<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL">
          <process id="p" isExecutable="true">
            <endEvent id="e"/>
          </process></definitions>"#;
        let err = compile(xml).unwrap_err();
        assert!(matches!(err, Error::MissingElement(_)));
    }

    #[test]
    fn rejects_unsupported_element() {
        // complexGateway 仍不支持（subProcess 自 A5 起已支持，故改用仍未支持的元素验证挡回逻辑）。
        let xml = r#"<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL">
          <process id="p" isExecutable="true">
            <startEvent id="s"/>
            <sequenceFlow id="f" sourceRef="s" targetRef="cg"/>
            <complexGateway id="cg"/>
          </process></definitions>"#;
        let err = compile(xml).unwrap_err();
        assert!(
            matches!(err, Error::Unsupported(_)),
            "complexGateway 仍应报不支持"
        );
    }

    #[test]
    fn compiles_parallel_gateway_with_incoming_counts() {
        // fork/join：s → fork → (a,b) → join → e
        let xml = r#"<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL"
                     xmlns:flowable="http://flowable.org/bpmn">
          <process id="p" isExecutable="true">
            <startEvent id="s"/>
            <sequenceFlow id="f0" sourceRef="s" targetRef="fork"/>
            <parallelGateway id="fork"/>
            <sequenceFlow id="f1" sourceRef="fork" targetRef="a"/>
            <sequenceFlow id="f2" sourceRef="fork" targetRef="b"/>
            <userTask id="a"/>
            <userTask id="b"/>
            <sequenceFlow id="f3" sourceRef="a" targetRef="join"/>
            <sequenceFlow id="f4" sourceRef="b" targetRef="join"/>
            <parallelGateway id="join"/>
            <sequenceFlow id="f5" sourceRef="join" targetRef="e"/>
            <endEvent id="e"/>
          </process></definitions>"#;
        let def = compile(xml).expect("并行网关应能编译");
        let fork = def.node_by_bpmn("fork").unwrap();
        assert!(matches!(fork.kind, NodeKind::ParallelGateway));
        assert_eq!(fork.outgoing.len(), 2, "fork 有 2 条出边");
        assert_eq!(fork.incoming_count, 1, "fork 入边 1");
        let join = def.node_by_bpmn("join").unwrap();
        assert_eq!(join.incoming_count, 2, "join 入边 2（等 2 个令牌）");
        assert_eq!(join.outgoing.len(), 1, "join 出边 1");
    }

    #[test]
    fn ignores_legacy_multi_instance_forms_with_warning() {
        // 会签（并行）/或签（顺序）两种遗留写法：warn 并忽略，编译继续——
        // 四态处理方式改在审批定义配置，运行时发起闸兜底。
        let parallel = r#"<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL"
                     xmlns:flowable="http://flowable.org/bpmn">
          <process id="p" isExecutable="true">
            <startEvent id="s"/>
            <sequenceFlow id="f0" sourceRef="s" targetRef="sign"/>
            <userTask id="sign" name="会签">
              <multiInstanceLoopCharacteristics isSequential="false"
                   flowable:collection="approvers" flowable:elementVariable="approver">
                <completionCondition>${nrOfCompletedInstances/nrOfInstances &gt;= 0.5}</completionCondition>
              </multiInstanceLoopCharacteristics>
            </userTask>
            <sequenceFlow id="f1" sourceRef="sign" targetRef="e"/>
            <endEvent id="e"/>
          </process></definitions>"#;
        let (warns, def) = warn_capture::capture_warns(|| compile(parallel));
        let def = def.expect("遗留 MI 应降级为警告，编译继续");
        assert!(
            matches!(def.node_by_bpmn("sign").unwrap().kind, NodeKind::UserTask(_)),
            "sign 应编译为普通 userTask（MI 被忽略）"
        );
        assert!(
            warns.iter().any(|m| m.contains("multiInstanceLoopCharacteristics") && m.contains("处理方式")),
            "应发出含处理方式指引的警告，实际: {warns:?}"
        );

        let sequential = r#"<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL">
          <process id="p" isExecutable="true">
            <startEvent id="s"/>
            <sequenceFlow id="f0" sourceRef="s" targetRef="chain"/>
            <userTask id="chain" name="或签">
              <multiInstanceLoopCharacteristics isSequential="true">
                <loopDataInputRef>approvers</loopDataInputRef>
              </multiInstanceLoopCharacteristics>
            </userTask>
            <sequenceFlow id="f1" sourceRef="chain" targetRef="e"/>
            <endEvent id="e"/>
          </process></definitions>"#;
        let (warns, def) = warn_capture::capture_warns(|| compile(sequential));
        let def = def.expect("顺序 MI 应降级为警告，编译继续");
        assert!(
            matches!(def.node_by_bpmn("chain").unwrap().kind, NodeKind::UserTask(_)),
            "chain 应编译为普通 userTask（MI 被忽略）"
        );
        assert!(!warns.is_empty(), "顺序 MI 也应发出警告，实际: {warns:?}");
    }

    #[test]
    fn ignores_legacy_candidate_and_form_attributes_with_warning() {
        // candidateUsers / candidateGroups / candidates / cc / formKey / formMode / formFields
        // 全部为遗留审批属性：warn 并忽略，编译继续（兼容历史已发布定义重载）。
        for attr in [
            r#"flowable:candidateUsers="u1,u2""#,
            r#"flowable:candidateGroups="finance,legal""#,
            r#"xmlns:cmx="http://cmx/flow" cmx:candidates="position(cfo), org(d_fin)""#,
            r#"xmlns:cmx="http://cmx/flow" cmx:cc="user(u_boss)""#,
            r#"xmlns:cmx="http://cmx/flow" cmx:formKey="expense_main" cmx:formMode="edit""#,
            r#"xmlns:cmx="http://cmx/flow" cmx:formFields="amount,reason""#,
        ] {
            let xml = format!(
                r#"<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL"
                     xmlns:flowable="http://flowable.org/bpmn">
          <process id="p" isExecutable="true">
            <startEvent id="s"/>
            <sequenceFlow id="f0" sourceRef="s" targetRef="t"/>
            <userTask id="t" name="审批" {attr}/>
            <sequenceFlow id="f1" sourceRef="t" targetRef="done"/>
            <endEvent id="done"/>
          </process></definitions>"#
            );
            let (warns, def) = warn_capture::capture_warns(|| compile(&xml));
            let def = def.expect("遗留属性应降级为警告，编译继续");
            match &def.node_by_bpmn("t").unwrap().kind {
                NodeKind::UserTask(ut) => assert_eq!(*ut, cmx_flow_model::UserTask {}, "遗留属性应被忽略为空结构"),
                other => panic!("t 应为 userTask，实际 {other:?}"),
            }
            assert!(
                warns.iter().any(|m| m.contains("遗留审批属性") && m.contains("审批定义")),
                "遗留属性 {attr} 应发出含审批定义指引的警告，实际: {warns:?}"
            );
        }
    }

    #[test]
    fn compiles_interrupting_boundary_timer() {
        // 中断型边界定时器：经理审批超时 PT24H 自动升级。
        let xml = r#"<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL"
                     xmlns:flowable="http://flowable.org/bpmn">
          <process id="p" isExecutable="true">
            <startEvent id="s"/>
            <sequenceFlow id="f0" sourceRef="s" targetRef="approve"/>
            <userTask id="approve" name="经理审批"/>
            <sequenceFlow id="f1" sourceRef="approve" targetRef="done"/>
            <boundaryEvent id="timeout" attachedToRef="approve">
              <timerEventDefinition><timeDuration>PT24H</timeDuration></timerEventDefinition>
            </boundaryEvent>
            <sequenceFlow id="f2" sourceRef="timeout" targetRef="escalate"/>
            <userTask id="escalate" name="升级审批"/>
            <sequenceFlow id="f3" sourceRef="escalate" targetRef="done"/>
            <endEvent id="done"/>
          </process></definitions>"#;
        let def = compile(xml).expect("边界定时器应能编译");
        let timeout = def.node_by_bpmn("timeout").unwrap();
        match &timeout.kind {
            NodeKind::BoundaryTimerEvent(bt) => {
                assert_eq!(bt.attached_to_bpmn_id, "approve");
                assert_eq!(bt.spec, cmx_flow_model::TimerSpec::Duration { seconds: 24 * 3600 });
                assert!(bt.cancel_activity, "缺省应为中断型");
            }
            other => panic!("timeout 应为边界定时器，实际 {other:?}"),
        }
        // 边界事件挂在 approve 上，可被 boundary_timers_on 查到。
        assert_eq!(def.boundary_timers_on("approve").len(), 1);
        // 边界事件有一条出边（到 escalate）。
        assert_eq!(timeout.outgoing.len(), 1);
        assert_eq!(timeout.outgoing[0].target_bpmn_id, "escalate");
    }

    #[test]
    fn compiles_non_interrupting_boundary_timer() {
        let xml = r#"<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL"
                     xmlns:flowable="http://flowable.org/bpmn">
          <process id="p" isExecutable="true">
            <startEvent id="s"/>
            <sequenceFlow id="f0" sourceRef="s" targetRef="approve"/>
            <userTask id="approve" name="审批"/>
            <sequenceFlow id="f1" sourceRef="approve" targetRef="done"/>
            <boundaryEvent id="remind" attachedToRef="approve" cancelActivity="false">
              <timerEventDefinition><timeDuration>PT2H</timeDuration></timerEventDefinition>
            </boundaryEvent>
            <sequenceFlow id="f2" sourceRef="remind" targetRef="notify"/>
            <userTask id="notify" name="催办"/>
            <sequenceFlow id="f3" sourceRef="notify" targetRef="done"/>
            <endEvent id="done"/>
          </process></definitions>"#;
        let def = compile(xml).expect("非中断边界定时器应能编译");
        let remind = def.node_by_bpmn("remind").unwrap();
        match &remind.kind {
            NodeKind::BoundaryTimerEvent(bt) => {
                assert!(!bt.cancel_activity, "cancelActivity=false → 非中断型");
                assert_eq!(bt.spec, cmx_flow_model::TimerSpec::Duration { seconds: 7200 });
            }
            other => panic!("remind 应为边界定时器，实际 {other:?}"),
        }
    }

    #[test]
    fn compiles_error_boundary_event() {
        use cmx_flow_model::NodeKind;
        // 错误边界事件（A8）——现已支持：boundaryEvent + errorEventDefinition → BoundaryErrorEvent。
        let xml = r#"<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL">
          <process id="p" isExecutable="true">
            <startEvent id="s"/>
            <sequenceFlow id="f0" sourceRef="s" targetRef="t"/>
            <userTask id="t"/>
            <sequenceFlow id="f1" sourceRef="t" targetRef="done"/>
            <boundaryEvent id="err" attachedToRef="t">
              <errorEventDefinition errorRef="E_X"/>
            </boundaryEvent>
            <sequenceFlow id="f2" sourceRef="err" targetRef="done"/>
            <endEvent id="done"/>
          </process></definitions>"#;
        let def = compile(xml).expect("错误边界事件应可编译（A8）");
        let node = def.node_by_bpmn("err").expect("应有 err 节点");
        match &node.kind {
            NodeKind::BoundaryErrorEvent(be) => {
                assert_eq!(be.attached_to_bpmn_id, "t");
                assert_eq!(be.error_code.as_deref(), Some("E_X"));
            }
            other => panic!("err 应为 BoundaryErrorEvent，实际 {other:?}"),
        }
    }

    #[test]
    fn rejects_unsupported_boundary_event() {
        // 非定时器/错误边界事件（如 signal）——仍不支持，应报错。
        let xml = r#"<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL">
          <process id="p" isExecutable="true">
            <startEvent id="s"/>
            <sequenceFlow id="f0" sourceRef="s" targetRef="t"/>
            <userTask id="t"/>
            <sequenceFlow id="f1" sourceRef="t" targetRef="done"/>
            <boundaryEvent id="sig" attachedToRef="t">
              <signalEventDefinition/>
            </boundaryEvent>
            <sequenceFlow id="f2" sourceRef="sig" targetRef="done"/>
            <endEvent id="done"/>
          </process></definitions>"#;
        let err = compile(xml).unwrap_err();
        assert!(
            matches!(err, Error::Unsupported(_)),
            "非定时器/错误边界事件应报不支持"
        );
    }

    #[test]
    fn compiles_call_activity_with_var_mappings() {
        // callActivity：calledElement + 输入/输出变量映射（extensionElements 下 in/out）。
        let xml = r#"<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL"
                     xmlns:flowable="http://flowable.org/bpmn">
          <process id="main" isExecutable="true">
            <startEvent id="s"/>
            <sequenceFlow id="f0" sourceRef="s" targetRef="call"/>
            <callActivity id="call" name="财务复核" calledElement="fin_review">
              <extensionElements>
                <flowable:in source="amount" target="reviewAmount"/>
                <flowable:out source="approved" target="finApproved"/>
              </extensionElements>
            </callActivity>
            <sequenceFlow id="f1" sourceRef="call" targetRef="done"/>
            <endEvent id="done"/>
          </process></definitions>"#;
        let def = compile(xml).expect("callActivity 应能编译");
        let call = def.node_by_bpmn("call").unwrap();
        match &call.kind {
            NodeKind::CallActivity(ca) => {
                assert_eq!(ca.called_element, "fin_review");
                assert!(ca.called_key.is_none());
                assert_eq!(ca.input_vars.len(), 1);
                assert_eq!(ca.input_vars[0].source, "amount");
                assert_eq!(ca.input_vars[0].target, "reviewAmount");
                assert_eq!(ca.output_vars.len(), 1);
                assert_eq!(ca.output_vars[0].source, "approved");
                assert_eq!(ca.output_vars[0].target, "finApproved");
            }
            other => panic!("call 应为 callActivity，实际 {other:?}"),
        }
        assert_eq!(call.outgoing.len(), 1, "callActivity 有一条出边");
    }

    #[test]
    fn call_activity_requires_target() {
        // 既无 calledElement 也无 calledKey → 报错。
        let xml = r#"<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL">
          <process id="p" isExecutable="true">
            <startEvent id="s"/>
            <sequenceFlow id="f0" sourceRef="s" targetRef="call"/>
            <callActivity id="call"/>
            <sequenceFlow id="f1" sourceRef="call" targetRef="done"/>
            <endEvent id="done"/>
          </process></definitions>"#;
        assert!(matches!(
            compile(xml).unwrap_err(),
            Error::MissingElement(_)
        ));
    }

    #[test]
    fn compiles_call_activity_with_logical_key() {
        // M5.2：cmx:calledKey 逻辑名（运行期由 SubflowRouter 按组织解析）。
        let xml = r#"<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL"
                     xmlns:cmx="http://cmx/flow">
          <process id="p" isExecutable="true">
            <startEvent id="s"/>
            <sequenceFlow id="f0" sourceRef="s" targetRef="call"/>
            <callActivity id="call" name="财务复核" cmx:calledKey="fin_review"/>
            <sequenceFlow id="f1" sourceRef="call" targetRef="done"/>
            <endEvent id="done"/>
          </process></definitions>"#;
        let def = compile(xml).expect("逻辑 key callActivity 应能编译");
        match &def.node_by_bpmn("call").unwrap().kind {
            NodeKind::CallActivity(ca) => {
                assert_eq!(ca.called_key.as_deref(), Some("fin_review"));
                assert!(
                    ca.called_element.is_empty(),
                    "用逻辑 key 时 calledElement 为空"
                );
            }
            other => panic!("call 应为 callActivity，实际 {other:?}"),
        }
    }
}
