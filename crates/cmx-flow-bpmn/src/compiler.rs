/*
 * @Describe: BPMN 2.0 XML → ProcessDefinition IR 编译器。
 *
 * 两趟编译：
 *   Pass 1：遍历 <process> 直接子元素，为每个受支持的流程节点建 FlowNode（此时出边空），
 *           同时建 bpmn_id → NodeId 索引。
 *   Pass 2：遍历 <sequenceFlow>，按 sourceRef/targetRef 用索引解析成 NodeId，挂到源节点的
 *           outgoing；解析 conditionExpression 与 default 标记。
 * 最后 validate() 自检并返回。
 *
 * 命名空间处理：BPMN 元素可能带 `bpmn:` / `bpmn2:` 等前缀。统一用 `node.tag_name().name()`
 * 取本地名（不含前缀）比较，做到前缀无关。扩展属性（flowable:/camunda: assignee 等）用
 * 「本地属性名匹配」抓取，忽略其命名空间，兼容三家方言。
 */

use std::collections::HashMap;

use cmx_flow_model::{
    BoundaryError, BoundaryTimer, BusinessRule, CallActivity, ErrorStart, FlowNode, MessageCatch,
    MessageStart, NodeId, NodeKind, ProcessDefinition, SequenceFlow, ServiceTask, TimerSpec,
    UserTask, VarMapping,
    duration::{parse_iso8601_cycle, parse_iso8601_datetime, parse_iso8601_duration},
};
use roxmltree::{Document, Node};

use crate::error::{Error, Result};

/// 从 BPMN XML 字符串编译出一份流程定义。
///
/// 若 XML 含多个 `<process>`，取**第一个 isExecutable 或第一个出现**的。M1 不处理协作泳道。
pub fn compile(xml: &str) -> Result<ProcessDefinition> {
    let doc = Document::parse(xml)?;
    let process = find_process(&doc)?;

    let key = process
        .attribute("id")
        .ok_or_else(|| Error::MissingElement("process 缺少 id".into()))?
        .to_string();
    let name = process.attribute("name").map(|s| s.to_string());

    // —— Pass 1：建节点 + 索引（递归进嵌入 subProcess，A5 扁平化） —— //
    let mut nodes: Vec<FlowNode> = Vec::new();
    let mut index: HashMap<String, NodeId> = HashMap::new();
    collect_nodes(&process, &mut nodes, &mut index, None)?;

    // —— Pass 2：解析 sequenceFlow，挂出边（递归进 subProcess） —— //
    collect_flows(&process, &process, &mut nodes, &index)?;

    // —— Pass 3：嵌入 subProcess 合成接线（透传入口 + 内部 endEvent 接子流程出口，A5） —— //
    wire_subprocesses(&process, &mut nodes, &index)?;

    // —— 定位唯一 startEvent（普通 或 消息启动 A2） —— //
    let start = nodes
        .iter()
        .find(|n| matches!(n.kind, NodeKind::StartEvent | NodeKind::MessageStartEvent(_)))
        .map(|n| n.id)
        .ok_or_else(|| Error::MissingElement("流程缺少 startEvent".into()))?;

    let def = ProcessDefinition {
        key,
        name,
        nodes,
        start,
        index,
        // F4：起点表单（process 级 cmx:startFormKey，前缀无关，同 userTask 的 formKey）。
        start_form_key: local_attr(&process, "startFormKey"),
        // ④：撤回策略（process 级 cmx:withdrawPolicy，strict|lenient，前缀无关）。
        withdraw_policy: local_attr(&process, "withdrawPolicy"),
        // ⑤：变量声明（process 级 <extensionElements><cmx:varSchema>JSON</cmx:varSchema>）。
        var_schema: parse_var_schema(&process)?,
        // ⑤：变量校验策略（process 级 cmx:varValidation，strict|lenient|off）。
        var_validation: local_attr(&process, "varValidation"),
        // 版本号由装载侧回填（见 ir.rs ProcessDefinition::version），编译产物恒 None。
        version: None,
    };
    def.validate()?;
    Ok(def)
}

/// 递归建节点。scope 是 process 或 subProcess 元素；其活动类子元素建成节点，遇 subProcess 递归。
/// `event_sp`：若非 None，表示当前 scope 是事件子流程（A3），其内部 startEvent 建成 ErrorStartEvent。
fn collect_nodes(
    scope: &Node,
    nodes: &mut Vec<FlowNode>,
    index: &mut HashMap<String, NodeId>,
    event_sp: Option<&str>,
) -> Result<()> {
    for child in scope.children().filter(Node::is_element) {
        let local = child.tag_name().name();
        let kind = match local {
            "startEvent" => Some(match event_sp {
                // A3：事件子流程内的 startEvent 须带 errorEventDefinition → ErrorStartEvent。
                Some(sp_bpmn) => parse_error_start_event(&child, sp_bpmn)?,
                None => parse_start_event(&child)?,
            }),
            "endEvent" => Some(if has_terminate_definition(&child) {
                NodeKind::TerminateEndEvent
            } else {
                NodeKind::EndEvent
            }),
            "userTask" => Some(parse_user_task(&child)?),
            "serviceTask" => Some(parse_service_task(&child)?),
            "businessRuleTask" => Some(parse_business_rule_task(&child)?),
            "exclusiveGateway" => Some(NodeKind::ExclusiveGateway),
            "parallelGateway" => Some(NodeKind::ParallelGateway),
            "inclusiveGateway" => Some(NodeKind::InclusiveGateway),
            "eventBasedGateway" => Some(NodeKind::EventBasedGateway),
            "boundaryEvent" => parse_boundary_event(&child)?,
            "intermediateCatchEvent" => parse_intermediate_catch(&child)?,
            "callActivity" => Some(NodeKind::CallActivity(parse_call_activity(&child)?)),
            // 子流程：triggeredByEvent="true" → 事件子流程（A3，透传节点，不接主流程入边）；
            // 否则普通嵌入子流程（A5，透传节点）。两者内部节点均递归提升进同一 arena。
            // 块级边界事件需嵌套作用域，本轮不支持——显式挡回。
            "subProcess" => {
                if scope_has_boundary_on(scope, child.attribute("id").unwrap_or("")) {
                    return Err(Error::Unsupported(format!(
                        "subProcess (id={:?}) 的块级边界事件需嵌套作用域，本轮不支持",
                        child.attribute("id")
                    )));
                }
                if is_triggered_by_event(&child) {
                    Some(NodeKind::EventSubProcess)
                } else {
                    Some(NodeKind::SubProcess)
                }
            }
            "sequenceFlow" => None,
            _ => {
                if is_flow_node_like(local) {
                    return Err(Error::Unsupported(format!(
                        "元素 <{local}> (id={:?})",
                        child.attribute("id")
                    )));
                }
                None
            }
        };

        if let Some(kind) = kind {
            let is_plain_subprocess = matches!(kind, NodeKind::SubProcess);
            let is_event_subprocess = matches!(kind, NodeKind::EventSubProcess);
            let bpmn_id = child
                .attribute("id")
                .ok_or_else(|| Error::MissingElement(format!("<{local}> 缺少 id")))?
                .to_string();
            let node_id = NodeId(nodes.len());
            index.insert(bpmn_id.clone(), node_id);
            nodes.push(FlowNode {
                id: node_id,
                bpmn_id: bpmn_id.clone(),
                name: child.attribute("name").map(|s| s.to_string()),
                kind,
                incoming_count: 0,
                outgoing: Vec::new(),
            });
            if is_plain_subprocess {
                collect_nodes(&child, nodes, index, None)?;
            } else if is_event_subprocess {
                // 递归时把本事件子流程 bpmn_id 作为上下文，令其内部 startEvent 建成 ErrorStartEvent。
                collect_nodes(&child, nodes, index, Some(&bpmn_id))?;
            }
        }
    }
    Ok(())
}

/// 递归挂出边。process 传顶层（供 source_default_of 查网关 default）；scope 是当前作用域。
fn collect_flows(
    process: &Node,
    scope: &Node,
    nodes: &mut [FlowNode],
    index: &HashMap<String, NodeId>,
) -> Result<()> {
    for child in scope.children().filter(Node::is_element) {
        let local = child.tag_name().name();
        if local == "subProcess" {
            collect_flows(process, &child, nodes, index)?;
            continue;
        }
        if local != "sequenceFlow" {
            continue;
        }
        let flow_id = child.attribute("id").unwrap_or("<anon-flow>").to_string();
        let source_ref = child.attribute("sourceRef").ok_or_else(|| {
            Error::MissingElement(format!("sequenceFlow {flow_id} 缺少 sourceRef"))
        })?;
        let target_ref = child.attribute("targetRef").ok_or_else(|| {
            Error::MissingElement(format!("sequenceFlow {flow_id} 缺少 targetRef"))
        })?;
        let source_id = *index.get(source_ref).ok_or_else(|| {
            Error::DanglingReference(format!(
                "sequenceFlow {flow_id} 的 sourceRef '{source_ref}' 无对应节点"
            ))
        })?;
        let target_id = *index.get(target_ref).ok_or_else(|| {
            Error::DanglingReference(format!(
                "sequenceFlow {flow_id} 的 targetRef '{target_ref}' 无对应节点"
            ))
        })?;
        let condition = parse_condition(&child);
        let is_default = source_default_of(process, source_ref)
            .map(|d| d == flow_id)
            .unwrap_or(false);
        nodes[source_id.0].outgoing.push(SequenceFlow {
            bpmn_id: flow_id,
            target: target_id,
            target_bpmn_id: target_ref.to_string(),
            condition,
            is_default,
        });
        nodes[target_id.0].incoming_count += 1;
    }
    Ok(())
}

/// 嵌入子流程合成接线（A5）：subProcess 透传节点接到其内部 startEvent；内部 endEvent 接到
/// subProcess 的出口目标。递归处理嵌套子流程。
fn wire_subprocesses(
    scope: &Node,
    nodes: &mut Vec<FlowNode>,
    index: &HashMap<String, NodeId>,
) -> Result<()> {
    for child in scope.children().filter(Node::is_element) {
        if child.tag_name().name() != "subProcess" {
            continue;
        }
        let sp_bpmn = child.attribute("id").unwrap_or("").to_string();
        let sp_id = *index
            .get(&sp_bpmn)
            .ok_or_else(|| Error::DanglingReference(format!("subProcess {sp_bpmn} 无对应节点")))?;

        // A3 事件子流程：不接主流程入边（EventSubProcess 节点无 outgoing 透传）；仅递归处理其内部。
        // 其内部 ErrorStartEvent 由 collect_flows 挂好出边到处理分支；内部 endEvent 保持 EndEvent
        // （中断型事件子流程处理完即结束该分支，不回主流程）。引擎激活时直接把令牌置于 ErrorStartEvent。
        if is_triggered_by_event(&child) {
            wire_subprocesses(&child, nodes, index)?;
            continue;
        }

        let inner_start = child
            .children()
            .filter(Node::is_element)
            .find(|n| n.tag_name().name() == "startEvent")
            .and_then(|n| n.attribute("id"))
            .ok_or_else(|| {
                Error::MissingElement(format!("subProcess {sp_bpmn} 缺少内部 startEvent"))
            })?;
        let inner_start_id = *index.get(inner_start).ok_or_else(|| {
            Error::DanglingReference(format!("subProcess {sp_bpmn} 内部 start 无节点"))
        })?;

        // subProcess 的出口目标（父作用域 outgoing，已由 collect_flows 挂上）。
        let exit_targets: Vec<SequenceFlow> = nodes[sp_id.0].outgoing.clone();
        // subProcess 节点改为只透传到内部 start。
        nodes[sp_id.0].outgoing = vec![SequenceFlow {
            bpmn_id: format!("{sp_bpmn}__to_inner_start"),
            target: inner_start_id,
            target_bpmn_id: inner_start.to_string(),
            condition: None,
            is_default: false,
        }];
        nodes[inner_start_id.0].incoming_count += 1;

        // 内部 endEvent → 透传接到 subProcess 出口目标（无出口则保持 EndEvent）。
        let inner_ends: Vec<String> = child
            .children()
            .filter(Node::is_element)
            .filter(|n| n.tag_name().name() == "endEvent")
            .filter_map(|n| n.attribute("id").map(|s| s.to_string()))
            .collect();
        for end_bpmn in &inner_ends {
            let end_id = *index.get(end_bpmn).ok_or_else(|| {
                Error::DanglingReference(format!("subProcess {sp_bpmn} 内部 end {end_bpmn} 无节点"))
            })?;
            if !exit_targets.is_empty() {
                nodes[end_id.0].kind = NodeKind::SubProcess;
                nodes[end_id.0].outgoing = exit_targets.clone();
                for e in &exit_targets {
                    nodes[e.target.0].incoming_count += 1;
                }
            }
        }

        wire_subprocesses(&child, nodes, index)?;
    }
    Ok(())
}

/// 判断某 scope 内是否有 boundaryEvent 附着在给定 subProcess id 上（块级边界，本轮不支持）。
fn scope_has_boundary_on(scope: &Node, sp_id: &str) -> bool {
    if sp_id.is_empty() {
        return false;
    }
    scope.children().filter(Node::is_element).any(|n| {
        n.tag_name().name() == "boundaryEvent" && n.attribute("attachedToRef") == Some(sp_id)
    })
}

/// 找到要编译的 `<process>` 元素。
fn find_process<'a>(doc: &'a Document<'_>) -> Result<Node<'a, 'a>> {
    let root = doc.root_element(); // <definitions>
    // 优先 isExecutable="true"，否则第一个 process。
    let mut first: Option<Node> = None;
    for child in root.children().filter(Node::is_element) {
        if child.tag_name().name() == "process" {
            if first.is_none() {
                first = Some(child);
            }
            if child.attribute("isExecutable") == Some("true") {
                return Ok(child);
            }
        }
    }
    first.ok_or_else(|| Error::MissingElement("definitions 下没有 process".into()))
}

/// userTask 解析：审批人事属性零容忍、表单属性照常编入。
///
/// 审批人事要素（assignee / candidateUsers / candidateGroups / candidates / cc，方言前缀
/// 无关）与 `multiInstanceLoopCharacteristics` 子元素已迁「审批定义」工作台（组织 × 流程
/// 维度）——检测到 → **warn 并忽略，编译继续**：报错会导致历史已发布定义（库内 BPMN 无法
/// 追溯修改）重载整体失败，且运行时发起有提交闸兜底（节点未配置审批定义 → 实例创建报
/// ApprovalGateMissing），不会静默丢审批人。**表单三属性例外**：formKey / formMode /
/// formFields 是「这个环节办什么单、怎么渲染」的定义级事实，与组织无关，照常编入 IR
/// （改动随定义重新发布生效）。流程级 cmx:startFormKey / withdrawPolicy / varSchema 不受影响。
fn parse_user_task(node: &Node) -> Result<NodeKind> {
    const LEGACY_ATTRS: &[&str] = &["assignee", "candidateUsers", "candidateGroups", "candidates", "cc"];
    let legacy: Vec<String> = LEGACY_ATTRS
        .iter()
        .filter_map(|a| local_attr(node, a).map(|v| format!("{a}=\"{v}\"")))
        .collect();
    if !legacy.is_empty() {
        tracing::warn!(
            node = node.attribute("id").unwrap_or("<无 id>"),
            "userTask 携带遗留审批属性 {}（已忽略，编译继续）：审批人配置已抽离到「审批定义」\
             （按组织 × 流程在工作台配置，子组织默认继承上级），BPMN 节点不再接受审批人事属性——\
             请删除该属性，改在审批定义工作台为节点配置审批对象，否则实例发起时会被提交闸拦截",
            legacy.join(" ")
        );
    }
    let has_mi = node
        .children()
        .filter(Node::is_element)
        .any(|n| n.tag_name().name() == "multiInstanceLoopCharacteristics");
    if has_mi {
        tracing::warn!(
            node = node.attribute("id").unwrap_or("<无 id>"),
            "userTask 携带遗留 multiInstanceLoopCharacteristics（已忽略，编译继续）：\
             会签/或签改在「审批定义」的处理方式（单签/或签/并行会签/串行会签）中配置，\
             BPMN 不再携带；节点未配置审批定义时实例发起会被提交闸拦截"
        );
    }
    // F2：表单绑定（cmx:formKey / formMode / formFields，前缀无关，同 assignee 的读法）。
    Ok(NodeKind::UserTask(UserTask {
        form_key: local_attr(node, "formKey"),
        form_mode: local_attr(node, "formMode"),
        form_fields: local_attr(node, "formFields")
            .map(|s| {
                s.split(',')
                    .map(|x| x.trim().to_string())
                    .filter(|x| !x.is_empty())
                    .collect()
            })
            .unwrap_or_default(),
    }))
}

/// 判断 endEvent 是否为终止事件（含 `<terminateEventDefinition>` 子元素，前缀/方言无关）。
fn has_terminate_definition(node: &Node) -> bool {
    node.children()
        .filter(Node::is_element)
        .any(|n| n.tag_name().name() == "terminateEventDefinition")
}

/// 解析 process 级变量声明（⑤）：读 `<extensionElements><varSchema>JSON</varSchema>`（前缀无关），
/// JSON 反序列化为 `VarSchema`。无该元素/空 → None。坏 JSON 或 shape 违规 → 编译报错（挡回非法定义）。
fn parse_var_schema(process: &Node) -> Result<Option<cmx_flow_model::VarSchema>> {
    let ext = process
        .children()
        .filter(Node::is_element)
        .find(|n| n.tag_name().name() == "extensionElements");
    let Some(ext) = ext else { return Ok(None) };
    let vs = ext
        .children()
        .filter(Node::is_element)
        .find(|n| n.tag_name().name() == "varSchema");
    let Some(vs) = vs else { return Ok(None) };
    let text = vs.text().unwrap_or("").trim();
    if text.is_empty() {
        return Ok(None);
    }
    let schema: cmx_flow_model::VarSchema = serde_json::from_str(text)
        .map_err(|e| Error::Unsupported(format!("varSchema JSON 解析失败: {e}")))?;
    let violations = schema.validate_shape();
    if !violations.is_empty() {
        let msg = violations
            .iter()
            .map(|v| format!("{}: {}", v.var, v.message))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(Error::Unsupported(format!("varSchema 声明非法: {msg}")));
    }
    Ok(Some(schema))
}

/// 从 `timerEventDefinition` 子元素解析出 [`TimerSpec`]（A4/A5，边界与中间捕获共用）。
///
/// 读三个子元素之一：`<timeDuration>`（相对时长）/ `<timeDate>`（绝对时刻）/ `<timeCycle>`（循环）。
/// 任一文本若为 `${expr}` 包裹（含 `${`），则不在编译期解析，存 `TimerSpec::Expr` 交运行期按
/// 实例变量求值——这让「截止日期从流程变量读取」（A4）成立。三者都缺则报错。
fn parse_timer_spec(timer_def: &Node, ctx_id: Option<&str>) -> Result<TimerSpec> {
    if let Some(text) = child_text(timer_def, "timeDuration") {
        let t = text.trim();
        if t.contains("${") {
            return Ok(TimerSpec::Expr {
                expr: t.to_string(),
                cyclic: false,
            });
        }
        let d = parse_iso8601_duration(t)
            .map_err(|e| Error::Unsupported(format!("定时器 timeDuration 解析失败: {e}")))?;
        return Ok(TimerSpec::Duration { seconds: d.seconds });
    }
    if let Some(text) = child_text(timer_def, "timeDate") {
        let t = text.trim();
        if t.contains("${") {
            return Ok(TimerSpec::Expr {
                expr: t.to_string(),
                cyclic: false,
            });
        }
        let at = parse_iso8601_datetime(t)
            .map_err(|e| Error::Unsupported(format!("定时器 timeDate 解析失败: {e}")))?;
        return Ok(TimerSpec::Date { at });
    }
    if let Some(text) = child_text(timer_def, "timeCycle") {
        let t = text.trim();
        if t.contains("${") {
            return Ok(TimerSpec::Expr {
                expr: t.to_string(),
                cyclic: true,
            });
        }
        let c = parse_iso8601_cycle(t)
            .map_err(|e| Error::Unsupported(format!("定时器 timeCycle 解析失败: {e}")))?;
        return Ok(TimerSpec::Cycle {
            interval_seconds: c.interval_seconds,
            repeats: c.repeats,
        });
    }
    Err(Error::Unsupported(format!(
        "timerEventDefinition (ctx={ctx_id:?}) 需含 <timeDuration> / <timeDate> / <timeCycle> 之一"
    )))
}

/// subProcess 是否为事件子流程（A3）：`triggeredByEvent="true"`。
fn is_triggered_by_event(node: &Node) -> bool {
    node.attribute("triggeredByEvent") == Some("true")
}

/// 解析事件子流程内的 startEvent（A3）：须带 `errorEventDefinition` → ErrorStartEvent。
/// errorRef/errorCode 缺省 = catch-all。非错误类型（message/timer/signal 起）本轮不支持，显式报错。
fn parse_error_start_event(node: &Node, event_sp_bpmn: &str) -> Result<NodeKind> {
    let err_def = node
        .children()
        .filter(Node::is_element)
        .find(|n| n.tag_name().name() == "errorEventDefinition");
    let Some(err_def) = err_def else {
        return Err(Error::Unsupported(format!(
            "事件子流程 {event_sp_bpmn} 内 startEvent (id={:?}) 缺 errorEventDefinition，A3 仅支持错误触发",
            node.attribute("id")
        )));
    };
    let error_code = local_attr(&err_def, "errorRef")
        .or_else(|| local_attr(&err_def, "errorCode"))
        .or_else(|| local_attr(node, "errorCode"))
        .filter(|s| !s.is_empty());
    Ok(NodeKind::ErrorStartEvent(ErrorStart {
        error_code,
        event_subprocess_bpmn_id: event_sp_bpmn.to_string(),
    }))
}

/// 解析 startEvent：普通无类型 → `StartEvent`；带 messageEventDefinition → `MessageStartEvent`（A2）。
///
/// 消息名取 `messageEventDefinition.messageRef` 或事件 `cmx:message`/`name`/`id`。
/// 相关键变量取 `cmx:correlationVar`（可空，消息启动场景一般不需要相关键）。
/// 其它 start 类型（timer/signal/error/escalation/compensate/conditional）显式报 Unsupported
/// ——技术债 020：此前带这些定义的 startEvent 被**静默编成普通 StartEvent**（定时/信号触发
/// 语义丢失，导入成功但流程跑错），020 批次改为 fail-fast。
fn parse_start_event(node: &Node) -> Result<NodeKind> {
    // 事件子元素名 → 是否已知不支持的触发类型。
    let unsupported: Option<String> = node
        .children()
        .filter(Node::is_element)
        .map(|n| n.tag_name().name().to_string())
        .find(|name| {
            matches!(
                name.as_str(),
                "timerEventDefinition"
                    | "signalEventDefinition"
                    | "errorEventDefinition"
                    | "escalationEventDefinition"
                    | "compensateEventDefinition"
                    | "conditionalEventDefinition"
            )
        });
    if let Some(def) = unsupported {
        return Err(Error::Unsupported(format!(
            "startEvent (id={:?}) 带 <{def}>：普通流程仅支持无类型（自动触发）或 messageEventDefinition（A2 消息启动）；\
             定时/信号/错误等启动触发待补——如需事件子流程请用 EventSubProcess + errorEventDefinition（A3）",
            node.attribute("id")
        )));
    }
    let has_message = node
        .children()
        .filter(Node::is_element)
        .any(|n| n.tag_name().name() == "messageEventDefinition");
    if !has_message {
        return Ok(NodeKind::StartEvent);
    }
    // 消息名：优先 messageEventDefinition.messageRef，退回事件属性/id。
    let msg_ref = node
        .children()
        .filter(Node::is_element)
        .find(|n| n.tag_name().name() == "messageEventDefinition")
        .and_then(|n| local_attr(&n, "messageRef"));
    let message_name = msg_ref
        .or_else(|| local_attr(node, "message"))
        .or_else(|| node.attribute("name").map(|s| s.to_string()))
        .unwrap_or_else(|| node.attribute("id").unwrap_or("message_start").to_string());
    let correlation_var = local_attr(node, "correlationVar").filter(|s| !s.is_empty());
    Ok(NodeKind::MessageStartEvent(MessageStart {
        message_name,
        correlation_var,
    }))
}
/// timerEventDefinition（A1 中间定时捕获）。
///
/// 定时器分支：读 `timerEventDefinition` → [`TimerSpec`]（相对/绝对/循环/变量表达式），
/// 建 [`NodeKind::IntermediateTimerCatchEvent`]。令牌到达即挂 WaitingTimer，到期沿唯一出边前进。
fn parse_intermediate_catch(node: &Node) -> Result<Option<NodeKind>> {
    // 定时器中间捕获（A1）优先判定。
    if let Some(timer_def) = node
        .children()
        .filter(Node::is_element)
        .find(|n| n.tag_name().name() == "timerEventDefinition")
    {
        let spec = parse_timer_spec(&timer_def, node.attribute("id"))?;
        return Ok(Some(NodeKind::IntermediateTimerCatchEvent(spec)));
    }
    let has_message = node
        .children()
        .filter(Node::is_element)
        .any(|n| n.tag_name().name() == "messageEventDefinition");
    if !has_message {
        return Err(Error::Unsupported(format!(
            "intermediateCatchEvent (id={:?}) 仅支持 messageEventDefinition（A4）或 timerEventDefinition（A1），其它类型待补",
            node.attribute("id")
        )));
    }
    // 消息名：优先 messageEventDefinition.messageRef，退回事件的 cmx:message / name 属性 / id。
    let msg_ref = node
        .children()
        .filter(Node::is_element)
        .find(|n| n.tag_name().name() == "messageEventDefinition")
        .and_then(|n| local_attr(&n, "messageRef"));
    let message_name = msg_ref
        .or_else(|| local_attr(node, "message"))
        .or_else(|| node.attribute("name").map(|s| s.to_string()))
        .unwrap_or_else(|| node.attribute("id").unwrap_or("message").to_string());
    let correlation_var = local_attr(node, "correlationVar").filter(|s| !s.is_empty());
    Ok(Some(NodeKind::MessageCatchEvent(MessageCatch {
        message_name,
        correlation_var,
    })))
}

/// 解析 boundaryEvent：仅支持 timerEventDefinition + timeDuration（M2.5 边界定时器）。
///
/// 定时器边界返回 Some(BoundaryTimerEvent)；非定时器类型（error/message/signal 等）显式报
/// 「不支持」，避免静默改变语义。attachedToRef（宿主）由引擎运行期按 bpmn_id 关联，编译期只存。
fn parse_boundary_event(node: &Node) -> Result<Option<NodeKind>> {
    // 必须有 attachedToRef（宿主）。
    let attached_to = local_attr(node, "attachedToRef").ok_or_else(|| {
        Error::MissingElement(format!(
            "boundaryEvent (id={:?}) 缺少 attachedToRef",
            node.attribute("id")
        ))
    })?;

    // 错误边界事件（A8，boundaryEvent + errorEventDefinition）优先判定。
    if let Some(err_def) = node
        .children()
        .filter(Node::is_element)
        .find(|n| n.tag_name().name() == "errorEventDefinition")
    {
        // errorCode：优先 errorEventDefinition.errorRef，退回 errorCode 属性 / 事件 cmx:errorCode。
        // 缺省（全无）= catch-all（捕获任意 BPMN 错误）。
        let error_code = local_attr(&err_def, "errorRef")
            .or_else(|| local_attr(&err_def, "errorCode"))
            .or_else(|| local_attr(node, "errorCode"))
            .filter(|s| !s.is_empty());
        return Ok(Some(NodeKind::BoundaryErrorEvent(BoundaryError {
            attached_to_bpmn_id: attached_to,
            error_code,
        })));
    }

    // 找 timerEventDefinition 子元素。
    let timer_def = node
        .children()
        .filter(Node::is_element)
        .find(|n| n.tag_name().name() == "timerEventDefinition");
    let Some(timer_def) = timer_def else {
        // 非定时器/错误边界事件（message/signal 等）——本轮不支持，显式报错。
        return Err(Error::Unsupported(format!(
            "boundaryEvent (id={:?}) 类型不支持，当前仅 timerEventDefinition（M2.5）/ errorEventDefinition（A8）",
            node.attribute("id")
        )));
    };

    // 定时器定义（A4/A5）：timeDuration / timeDate / timeCycle / ${expr}，边界与中间捕获共用解析。
    let spec = parse_timer_spec(&timer_def, node.attribute("id"))?;

    // cancelActivity 缺省为 true（BPMN 默认中断型）。
    let cancel_activity = node
        .attributes()
        .find(|a| a.name() == "cancelActivity")
        .map(|a| a.value() != "false")
        .unwrap_or(true);

    Ok(Some(NodeKind::BoundaryTimerEvent(BoundaryTimer {
        attached_to_bpmn_id: attached_to,
        spec,
        cancel_activity,
    })))
}

/// 解析 callActivity（M5）：被调子流程 key + 输入/输出变量映射。
///
/// M5.1 支持标准 `calledElement`（写死子流程 key）；预留 `cmx:calledKey`（M5.2 逻辑路由名）。
/// 变量映射用 flowable/camunda 风格的 `<extensionElements>` 下 `<in source= target=>` /
/// `<out source= target=>` 子元素（本地名匹配，忽略命名空间前缀，兼容各方言）。
fn parse_call_activity(node: &Node) -> Result<CallActivity> {
    let called_element = local_attr(node, "calledElement").unwrap_or_default();
    let called_key = local_attr(node, "calledKey");
    // RD0：路由维度（cmx:dimKey）。None → 引擎按 "org" 缺省（向后兼容 M5.2 组织路由）。
    let dim_key = local_attr(node, "dimKey");
    // 二者至少有一个：M5.1 通常给 calledElement；M5.2 给 calledKey。
    if called_element.is_empty() && called_key.is_none() {
        return Err(Error::MissingElement(format!(
            "callActivity (id={:?}) 需指定 calledElement 或 cmx:calledKey",
            node.attribute("id")
        )));
    }
    let input_vars = parse_var_mappings(node, "in");
    let output_vars = parse_var_mappings(node, "out");
    // 兜底：设计器用 cmx:inVars / cmx:outVars 属性存映射（`source:target` 逗号分隔），规避
    // bpmn-js moddle 扩展注册。仅当结构化 <in>/<out> 缺失时读属性，二者不叠加（避免重复）。
    let input_vars = if input_vars.is_empty() {
        parse_attr_var_mappings(node, "inVars")
    } else {
        input_vars
    };
    let output_vars = if output_vars.is_empty() {
        parse_attr_var_mappings(node, "outVars")
    } else {
        output_vars
    };
    Ok(CallActivity {
        called_element,
        called_key,
        dim_key,
        input_vars,
        output_vars,
    })
}

/// 递归收集 callActivity 下所有指定本地名（in / out）的变量映射子元素。
///
/// 兼容两种放置：直接子元素，或包在 `<extensionElements>` 里。source==target 用 source 一个属性时同名。
fn parse_var_mappings(node: &Node, local: &str) -> Vec<VarMapping> {
    let mut out = Vec::new();
    collect_var_mappings(node, local, &mut out);
    out
}

/// 从 `cmx:inVars` / `cmx:outVars` 属性解析变量映射（设计器落点，规避 moddle 扩展）。
///
/// 格式：`source:target` 对，逗号分隔；省略 `:target` 时 target = source。
/// 例：`amount:subAmount, applicant` → [{amount→subAmount}, {applicant→applicant}]。
fn parse_attr_var_mappings(node: &Node, local: &str) -> Vec<VarMapping> {
    let raw = match local_attr(node, local) {
        Some(s) => s,
        None => return Vec::new(),
    };
    let mut out = Vec::new();
    for pair in raw.split(',') {
        let pair = pair.trim();
        if pair.is_empty() {
            continue;
        }
        let (source, target) = match pair.split_once(':') {
            Some((s, t)) => (s.trim().to_string(), t.trim().to_string()),
            None => (pair.to_string(), pair.to_string()),
        };
        if source.is_empty() {
            continue;
        }
        let target = if target.is_empty() { source.clone() } else { target };
        out.push(VarMapping { source, target });
    }
    out
}

fn collect_var_mappings(node: &Node, local: &str, out: &mut Vec<VarMapping>) {
    for child in node.children().filter(Node::is_element) {
        let name = child.tag_name().name();
        if name == local {
            let source =
                local_attr(&child, "source").or_else(|| local_attr(&child, "sourceExpression"));
            if let Some(source) = source {
                let target = local_attr(&child, "target").unwrap_or_else(|| source.clone());
                out.push(VarMapping { source, target });
            }
        } else if name == "extensionElements" {
            // 下钻一层找 in/out。
            collect_var_mappings(&child, local, out);
        }
    }
}

/// 取某元素下指定本地名子元素的文本内容（trim 后非空才返回）。
fn child_text(parent: &Node, local_name: &str) -> Option<String> {
    for child in parent.children().filter(Node::is_element) {
        if child.tag_name().name() == local_name {
            let text: String = child
                .children()
                .filter_map(|n| n.text())
                .collect::<String>()
                .trim()
                .to_string();
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

/// 解析 serviceTask 的 delegate 键。
///
/// 依次尝试：flowable/camunda 的 `delegateExpression`、`class`，再退回自定义 `delegate`。
/// 三者都无则报「不支持」——serviceTask 必须能定位执行体，否则引擎无从执行。
fn parse_service_task(node: &Node) -> Result<NodeKind> {
    let is_async = local_attr(node, "async")
        .or_else(|| local_attr(node, "flowable:async"))
        .map(|v| v == "true")
        .unwrap_or(false);

    // A7 外部 Worker：flowable:type="external-worker" + flowable:topic。
    // 须在 delegate 解析前判定——否则 `type` 属性会被当成 delegate 键（"external-worker"）。
    let type_attr = local_attr(node, "type");
    if type_attr.as_deref() == Some("external-worker") {
        let topic = local_attr(node, "topic")
            .or_else(|| local_attr(node, "flowable:topic"))
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                Error::Unsupported(format!(
                    "serviceTask (id={:?}) type=external-worker 但缺 topic",
                    node.attribute("id")
                ))
            })?;
        return Ok(NodeKind::ServiceTask(ServiceTask {
            delegate: String::new(),
            is_async: true, // 外部 worker 天然异步等待
            external_topic: Some(topic),
        }));
    }

    let delegate = local_attr(node, "delegateExpression")
        .or_else(|| local_attr(node, "class"))
        .or_else(|| local_attr(node, "delegate"))
        .or(type_attr);
    match delegate {
        Some(d) => Ok(NodeKind::ServiceTask(ServiceTask {
            delegate: normalize_delegate(&d),
            is_async,
            external_topic: None,
        })),
        None => Err(Error::Unsupported(format!(
            "serviceTask (id={:?}) 未指定 delegate/class/delegateExpression",
            node.attribute("id")
        ))),
    }
}

/// 解析 businessRuleTask（A3）：取决策表 key（flowable/camunda decisionRef，或 cmx:decision）。
fn parse_business_rule_task(node: &Node) -> Result<NodeKind> {
    let decision_key = local_attr(node, "decisionRef")
        .or_else(|| local_attr(node, "decision"))
        .or_else(|| local_attr(node, "decisionRefBinding"));
    match decision_key.filter(|s| !s.trim().is_empty()) {
        Some(k) => Ok(NodeKind::BusinessRuleTask(BusinessRule {
            decision_key: k.trim().to_string(),
        })),
        None => Err(Error::Unsupported(format!(
            "businessRuleTask (id={:?}) 未指定 decisionRef（决策表 key）",
            node.attribute("id")
        ))),
    }
}

/// 归一化 delegate 键：剥掉可能的 `${...}` 包裹，得到纯注册键。
fn normalize_delegate(raw: &str) -> String {
    let s = raw.trim();
    if s.len() >= 3 && (s.starts_with("${") || s.starts_with("#{")) && s.ends_with('}') {
        s[2..s.len() - 1].trim().to_string()
    } else {
        s.to_string()
    }
}

/// 解析 sequenceFlow 的 conditionExpression 文本（子元素文本）。
fn parse_condition(flow: &Node) -> Option<String> {
    for child in flow.children().filter(Node::is_element) {
        if child.tag_name().name() == "conditionExpression" {
            let text: String = child
                .children()
                .filter_map(|n| n.text())
                .collect::<String>()
                .trim()
                .to_string();
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

/// 取某源节点（网关）的 `default` 属性值（default flow 的边 id）。
fn source_default_of(process: &Node, source_ref: &str) -> Option<String> {
    process
        .children()
        .filter(Node::is_element)
        .find(|n| n.attribute("id") == Some(source_ref))
        .and_then(|n| n.attribute("default"))
        .map(|s| s.to_string())
}

/// 按「本地属性名」取属性值，忽略命名空间前缀，兼容 flowable:/camunda:/无前缀。
fn local_attr(node: &Node, local_name: &str) -> Option<String> {
    node.attributes()
        .find(|a| a.name() == local_name)
        .map(|a| a.value().to_string())
}

/// 判断一个本地元素名是否「像流程节点」——用于对未支持的活动类元素给出明确报错，
/// 而不是静默忽略（静默忽略会改变流程语义，是危险的）。
fn is_flow_node_like(local: &str) -> bool {
    matches!(
        local,
        "task"
            | "scriptTask"
            | "sendTask"
            | "receiveTask"
            | "manualTask"
            | "eventBasedGateway"
            | "complexGateway"
            | "intermediateThrowEvent"
            | "boundaryEvent"
            // 技术债 020：以下两者此前不在清单——adHocSubProcess/transaction 被静默跳过
            // （内部节点全部丢弃、语义丢失），改显式 Unsupported。
            | "adHocSubProcess"
            | "transaction"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use cmx_flow_model::NodeKind;

    // 含 callActivity 的最小主流程；call_inner 插在 calledElement 之后，可放属性 + 自定义子元素。
    // 约定：call_inner 需自行闭合开标签（给出 `>` 或属性后接 `>` + 子元素）。
    fn main_with_call(call_open_and_children: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL"
             xmlns:flowable="http://flowable.org/bpmn"
             xmlns:cmx="http://cmx/flow">
  <process id="main" name="主" isExecutable="true">
    <startEvent id="start"/>
    <sequenceFlow id="s0" sourceRef="start" targetRef="c"/>
    <callActivity id="c" name="子调用" calledElement="sub" {call_open_and_children}
    </callActivity>
    <sequenceFlow id="s1" sourceRef="c" targetRef="done"/>
    <endEvent id="done"/>
  </process>
</definitions>"#
        )
    }

    fn call_activity_of(xml: &str) -> CallActivity {
        let def = compile(xml).expect("编译应成功");
        for node in &def.nodes {
            if let NodeKind::CallActivity(ca) = &node.kind {
                return ca.clone();
            }
        }
        panic!("未找到 callActivity");
    }

    #[test]
    fn attr_var_mappings_parsed() {
        // cmx:inVars / cmx:outVars 属性写法（设计器落点）；开标签用自闭前的 `>` 收口。
        let xml = main_with_call(
            r#"cmx:inVars="amount:subAmount, applicant" cmx:outVars="finResult:result">"#,
        );
        let ca = call_activity_of(&xml);
        assert_eq!(ca.input_vars.len(), 2);
        assert_eq!(ca.input_vars[0].source, "amount");
        assert_eq!(ca.input_vars[0].target, "subAmount");
        // 省略 :target → target = source
        assert_eq!(ca.input_vars[1].source, "applicant");
        assert_eq!(ca.input_vars[1].target, "applicant");
        assert_eq!(ca.output_vars.len(), 1);
        assert_eq!(ca.output_vars[0].source, "finResult");
        assert_eq!(ca.output_vars[0].target, "result");
    }

    #[test]
    fn structured_in_out_still_win_over_attr() {
        // 同时给结构化 <in>/<out> 和属性时，结构化优先（属性仅兜底）。
        let inner = r#"cmx:inVars="ignored:ignored">
      <extensionElements>
        <flowable:in source="realIn" target="realInT"/>
      </extensionElements>"#;
        let xml = main_with_call(inner);
        let ca = call_activity_of(&xml);
        assert_eq!(ca.input_vars.len(), 1);
        assert_eq!(ca.input_vars[0].source, "realIn");
        assert_eq!(ca.input_vars[0].target, "realInT");
    }

    #[test]
    fn no_mappings_is_empty() {
        let xml = main_with_call(">");
        let ca = call_activity_of(&xml);
        assert!(ca.input_vars.is_empty());
        assert!(ca.output_vars.is_empty());
    }

    // —— ⑤：process 级 varSchema 解析 —— //

    fn flow_with_var_schema(schema_json: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL"
             xmlns:flowable="http://flowable.org/bpmn"
             xmlns:cmx="http://cmx/flow">
  <process id="vs" name="含变量声明" isExecutable="true">
    <extensionElements><cmx:varSchema>{schema_json}</cmx:varSchema></extensionElements>
    <startEvent id="start"/>
    <sequenceFlow id="s0" sourceRef="start" targetRef="t"/>
    <userTask id="t" name="办理"/>
    <sequenceFlow id="s1" sourceRef="t" targetRef="done"/>
    <endEvent id="done"/>
  </process>
</definitions>"#
        )
    }

    #[test]
    fn parses_var_schema_with_object_and_array() {
        let json = r#"[
          {"name":"amount","type":"NUMBER","label":"金额","required":true},
          {"name":"products","type":"ARRAY","label":"明细",
           "item":{"name":"p","type":"OBJECT","fields":[
             {"name":"sku","type":"STRING"},{"name":"ownerUser","type":"STRING"}]}}
        ]"#;
        let def = compile(&flow_with_var_schema(json)).expect("应编译");
        let schema = def.var_schema.expect("应有 var_schema");
        assert_eq!(schema.decls.len(), 2);
        let paths: Vec<String> = schema.flatten_paths().into_iter().map(|p| p.path).collect();
        assert!(paths.contains(&"amount".to_string()));
        assert!(paths.contains(&"products".to_string()));
        assert!(paths.contains(&"products[].ownerUser".to_string()));
    }

    #[test]
    fn no_var_schema_is_none() {
        let xml = main_with_call(">");
        assert!(compile(&xml).unwrap().var_schema.is_none(), "未声明 → None");
    }

    #[test]
    fn bad_var_schema_json_rejected() {
        let def = compile(&flow_with_var_schema("{not valid json"));
        assert!(def.is_err(), "坏 JSON 应编译报错");
    }

    #[test]
    fn invalid_var_schema_shape_rejected() {
        // 枚举无候选 → shape 违规 → 编译报错。
        let json = r#"[{"name":"e","type":"ENUM"}]"#;
        assert!(compile(&flow_with_var_schema(json)).is_err(), "shape 违规应报错");
    }
}

#[cfg(test)]
mod required_contract_tests {
    use super::*;

    /// 强校验 D3：mdm_cr_approval 式变量契约——required×4 + cmx:varValidation="strict"
    /// （属性带 cmx 前缀，local_attr 取本地名应命中）。守护发布闸依赖的字段解析：
    /// source START_PARAM / description / transparent 数组拼写一旦漂移即在此红。
    #[test]
    fn parses_required_contract_strict_like_mdm_definition() {
        let json = r#"[
          {"name":"initiator","type":"STRING","required":true,"source":"START_PARAM",
           "description":"发起人 id"},
          {"name":"docNo","type":"STRING","required":true,"description":"CR 业务单号"},
          {"name":"bizTable","type":"STRING","required":true},
          {"name":"bizId","type":"STRING","required":true}
        ]"#;
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL"
             xmlns:flowable="http://flowable.org/bpmn"
             xmlns:cmx="http://cmx/flow">
  <process id="vs" name="契约样例" isExecutable="true" cmx:varValidation="strict">
    <extensionElements><cmx:varSchema>{json}</cmx:varSchema></extensionElements>
    <startEvent id="start"/>
    <sequenceFlow id="s0" sourceRef="start" targetRef="t"/>
    <userTask id="t" name="办理"/>
    <sequenceFlow id="s1" sourceRef="t" targetRef="done"/>
    <endEvent id="done"/>
  </process>
</definitions>"#
        );
        let def = compile(&xml).expect("mdm 式契约应编译");
        assert_eq!(def.var_validation.as_deref(), Some("strict"));
        let schema = def.var_schema.expect("应有 var_schema");
        assert_eq!(schema.decls.len(), 4);
        assert!(schema.decls.iter().all(|d| d.required), "四变量全 required");
        assert_eq!(
            schema.decls[0].source,
            cmx_flow_model::VarSource::StartParam
        );
        assert_eq!(schema.decls[0].description.as_deref(), Some("发起人 id"));
    }

    /// P0 契约（兼容模式）：userTask 携带遗留**审批人事**属性 → warn 并忽略、
    /// 编译继续——历史已发布定义（库内 BPMN 无法追溯修改）重载不再整体失败；
    /// 运行时发起闸兜底（节点未配置审批定义 → ApprovalGateMissing），不会静默丢审批人。
    #[test]
    fn legacy_approval_attributes_warned_and_ignored() {
        for attr in [
            r#"flowable:assignee="u1""#,
            r#"flowable:candidateUsers="u1,u2""#,
            r#"flowable:candidateGroups="finance""#,
            r#"cmx:candidates="role(finance)""#,
            r#"cmx:cc="user(u_boss)""#,
        ] {
            let xml = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL"
             xmlns:flowable="http://flowable.org/bpmn"
             xmlns:cmx="http://cmx/flow">
  <process id="p" isExecutable="true">
    <startEvent id="s"/>
    <sequenceFlow id="f0" sourceRef="s" targetRef="t"/>
    <userTask id="t" {attr}/>
    <sequenceFlow id="f1" sourceRef="t" targetRef="e"/>
    <endEvent id="e"/>
  </process>
</definitions>"#
            );
            let (warns, def) = crate::warn_capture::capture_warns(|| compile(&xml));
            let def = def.expect("遗留审批属性应降级为警告，编译继续");
            match &def.node_by_bpmn("t").unwrap().kind {
                NodeKind::UserTask(ut) => {
                    assert_eq!(*ut, UserTask::default(), "遗留审批属性应被忽略为缺省结构")
                }
                other => panic!("t 应为 userTask，实际 {other:?}"),
            }
            assert!(
                warns
                    .iter()
                    .any(|m| m.contains("遗留审批属性") && m.contains("审批定义")),
                "遗留属性 {attr} 应发出含审批定义指引的警告，实际: {warns:?}"
            );
        }
    }

    /// P0 新契约（后放宽为兼容模式）：multiInstanceLoopCharacteristics 子元素 →
    /// warn 并忽略、编译继续，处理方式改在审批定义配置。
    #[test]
    fn legacy_multi_instance_warned_and_ignored() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL"
             xmlns:flowable="http://flowable.org/bpmn">
  <process id="p" isExecutable="true">
    <startEvent id="s"/>
    <sequenceFlow id="f0" sourceRef="s" targetRef="t"/>
    <userTask id="t" name="会签">
      <multiInstanceLoopCharacteristics isSequential="false" flowable:collection="approvers">
        <completionCondition>${nrOfCompletedInstances &gt;= 1}</completionCondition>
      </multiInstanceLoopCharacteristics>
    </userTask>
    <sequenceFlow id="f1" sourceRef="t" targetRef="e"/>
    <endEvent id="e"/>
  </process>
</definitions>"#;
        let (warns, def) = crate::warn_capture::capture_warns(|| compile(xml));
        let def = def.expect("遗留 MI 应降级为警告，编译继续");
        match &def.node_by_bpmn("t").unwrap().kind {
            NodeKind::UserTask(ut) => {
                assert_eq!(*ut, UserTask::default(), "MI 应被忽略为缺省结构")
            }
            other => panic!("t 应为 userTask，实际 {other:?}"),
        }
        assert!(
            warns
                .iter()
                .any(|m| m.contains("multiInstanceLoopCharacteristics") && m.contains("处理方式")),
            "应发出含处理方式指引的警告，实际: {warns:?}"
        );
    }

    /// 表单三属性（cmx:formKey / formMode / formFields）是定义级配置：照常编入 IR，
    /// 且不发遗留警告（P0 一度误迁审批定义，后归还流程定义——表单与组织无关）。
    #[test]
    fn form_attributes_parsed_into_ir_without_warning() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL"
             xmlns:cmx="http://cmx/flow">
  <process id="p" isExecutable="true">
    <startEvent id="s"/>
    <sequenceFlow id="f0" sourceRef="s" targetRef="t"/>
    <userTask id="t" cmx:formKey="pay.review" cmx:formMode="edit" cmx:formFields="amount, reason, ,"/>
    <sequenceFlow id="f1" sourceRef="t" targetRef="e"/>
    <endEvent id="e"/>
  </process>
</definitions>"#;
        let (warns, def) = crate::warn_capture::capture_warns(|| compile(xml));
        let def = def.expect("表单属性应正常编译");
        match &def.node_by_bpmn("t").unwrap().kind {
            NodeKind::UserTask(ut) => {
                assert_eq!(ut.form_key.as_deref(), Some("pay.review"));
                assert_eq!(ut.form_mode.as_deref(), Some("edit"));
                assert_eq!(ut.form_fields, vec!["amount", "reason"], "应去空白、丢空段");
            }
            other => panic!("t 应为 userTask，实际 {other:?}"),
        }
        assert!(
            !warns.iter().any(|m| m.contains("遗留")),
            "表单属性不是遗留审批属性，不应告警，实际: {warns:?}"
        );
    }

    /// 零属性的 userTask 正常编译为缺省结构。
    #[test]
    fn clean_user_task_compiles_to_empty_struct() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<definitions xmlns="http://www.omg.org/spec/BPMN/20100524/MODEL">
  <process id="p" isExecutable="true">
    <startEvent id="s"/>
    <sequenceFlow id="f0" sourceRef="s" targetRef="t"/>
    <userTask id="t" name="审批"/>
    <sequenceFlow id="f1" sourceRef="t" targetRef="e"/>
    <endEvent id="e"/>
  </process>
</definitions>"#;
        let def = compile(xml).expect("干净 userTask 应编译");
        match &def.node_by_bpmn("t").unwrap().kind {
            NodeKind::UserTask(ut) => assert_eq!(*ut, UserTask::default()),
            other => panic!("t 应为 userTask，实际 {other:?}"),
        }
    }
}
