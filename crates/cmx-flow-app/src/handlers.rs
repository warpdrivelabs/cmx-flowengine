/*
 * @Describe: cmx-flow 的平台中立 axum handler：提取参数 → 取引擎单例 → 调引擎/定义服务 → ApiResp 信封。
 *
 * 抽核自 cmx-flow-api（原 cmx-flow-demo/main.rs 移植而来）。抽核差异：
 *   - 丢弃原来绑定不用的 State(_s)/CmxSvrContext(_ctx) 两提取器 → handler 与 AppState 类型无关，
 *     故路由 flow_routes::<S>() 对任意 state 泛型 S 成立，平台/独立两壳复用同一 handler。
 *   - 经 crate::engine::flow() 取 OnceCell 单例。
 *   - 返回 Result<Json<ApiResp<Value>>>，信封/错误来自 crate::resp（自持，不依赖 cmx-api）。
 * 响应 JSON 形状与抽核前完全一致（前端依赖 key/name/state/activeVersion/bpmnXml/instances/tasks…）。
 */

use axum::Json;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;

use crate::resp::{ApiResp, FlowError, Result};

use cmx_flow_engine::{
    AssigneeResolver, CandidateKind, CandidateRef, ResolveContext, RuntimeStore, Variables,
};
use cmx_flow_store_pg::{PgIamAssigneeResolver, PgSubflowRouter};

use crate::engine::{FlowRuntime, current_iam_db_id, flow};
use crate::views::{definition_view, instance_state_str, instance_view};

use cmx_flow_adapters::{FlowEvent, FlowEventKind};

// ————————————————————— 出站 webhook emit 辅助 —————————————————————

/// 读实例 `variables.initiator`（T0b 授权基准：发起人判定一律以服务端变量为准）。
/// 实例不存在返回 Err；变量缺失返回 Ok(None)（老数据，调用方自行决定放行或收紧）。
async fn instance_initiator(rt: &FlowRuntime, id: &str) -> Result<Option<String>> {
    let snap = rt
        .engine
        .store()
        .load_snapshot(id)
        .await
        .map_err(|_| FlowError::not_found(format!("实例不存在: {id}")))?;
    Ok(snap
        .instance
        .variables
        .get("initiator")
        .and_then(|v| v.as_str())
        .map(String::from))
}

/// 当前时刻 RFC3339（webhook 事件 occurred_at）。
fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// 发一批生命周期事件：**双发**——出站 webhook（按 MODE 分流）+ 进程内 SSE 广播（S3，始终）。
/// 自动补上当前租户（SSE 按租户过滤）。同请求的事件在 emit 点收齐后单批写入（001 方案 §4.1）。
///
/// **SSE 半边照常广播**；事件订阅半边：事件落投递行（订阅者规则匹配），投递 poller
/// 租约式异步投递（at-least-once）。
///
/// `system_id` 随实例快照带上（wire payload additive；legacy 调用不上线）。
async fn publish_events(_rt: &FlowRuntime, events: Vec<FlowEvent>) {
    if events.is_empty() {
        return;
    }
    let events: Vec<FlowEvent> = events
        .into_iter()
        .map(|e| e.tenant(Some(crate::tenant::current_tenant())))
        .collect();
    for e in &events {
        crate::events::publish(e.clone());
    }
    crate::event_outbox::emit_to_outbox(&events).await;
}

/// 发一条生命周期事件（[`publish_events`] 的单事件便捷形态）。
async fn publish_event(rt: &FlowRuntime, event: FlowEvent) {
    publish_events(rt, vec![event]).await;
}

/// 从实例快照投影出 state/definitionKey/businessKey（webhook 事件公共字段）。
async fn emit_instance_event(rt: &FlowRuntime, kind: FlowEventKind, instance_id: &str) {
    // 借快照补齐展示字段 + system_id（零新增读放大：复用本次重读）；取不到就只带 instance_id
    // （事件是通知，不因取数失败阻断）。
    let loaded = rt.engine.store().load_snapshot(instance_id).await.ok();
    let (state, def_key, biz_key, system_id) = loaded.as_ref().map(|snap| {
        (
            Some(instance_state_str(snap.instance.state).to_string()),
            Some(snap.instance.definition_key.clone()),
            snap.instance.business_key.clone(),
            snap.instance.system_id.clone(),
        )
    }).unwrap_or((None, None, None, None));
    publish_event(
        rt,
        FlowEvent::new(kind, instance_id, now_rfc3339())
            .state(state)
            .definition_key(def_key)
            .business_key(biz_key)
            .system_id(system_id),
    )
    .await;
}

/// 为 ExecutionResult 的每个当前未办结任务 emit 一条 task 事件（task.created / task.reassigned）。
/// 同一次推进的多条事件收齐后**单批写入**。
async fn emit_task_events(
    rt: &FlowRuntime,
    kind: FlowEventKind,
    result: &cmx_flow_engine::ExecutionResult,
) {
    if result.open_tasks.is_empty() {
        return;
    }
    // 补齐 definitionKey/businessKey + system_id（借快照一次，零新增读放大）。
    let loaded = rt.engine.store().load_snapshot(&result.instance_id).await.ok();
    let (def_key, biz_key, system_id) = loaded
        .as_ref()
        .map(|snap| {
            (
                Some(snap.instance.definition_key.clone()),
                snap.instance.business_key.clone(),
                snap.instance.system_id.clone(),
            )
        })
        .unwrap_or((None, None, None));
    let ts = now_rfc3339();
    let events = result
        .open_tasks
        .iter()
        .map(|t| {
            FlowEvent::new(kind, &result.instance_id, ts.clone())
                .definition_key(def_key.clone())
                .business_key(biz_key.clone())
                .system_id(system_id.clone())
                .task(Some(t.id.clone()), Some(t.node_bpmn_id.clone()))
                .assignee(t.assignee.clone())
        })
        .collect();
    publish_events(rt, events).await;
}

/// emit 一条 task.reassigned（转办/委派/加签后新办理人 = to_user）。
///
/// 001 方案 §4.1 前置补齐：**补设 definition_key**（此前 2/6 事件载荷不带，订阅按
/// definitionKey 过滤的前提不成立——借快照一并取 node_bpmn_id）。
async fn emit_reassigned(rt: &FlowRuntime, instance_id: &str, task_id: &str, to_user: &str) {
    // 补 node_bpmn_id + definition_key（借快照找该任务；找不到就不带）。
    let loaded = rt.engine.store().load_snapshot(instance_id).await.ok();
    let (node, def_key, system_id) = loaded
        .as_ref()
        .map(|snap| {
            let node = snap
                .tasks
                .iter()
                .find(|t| t.id == task_id)
                .map(|t| t.node_bpmn_id.clone());
            (node, Some(snap.instance.definition_key.clone()), snap.instance.system_id.clone())
        })
        .unwrap_or((None, None, None));
    publish_event(
        rt,
        FlowEvent::new(FlowEventKind::TaskReassigned, instance_id, now_rfc3339())
            .definition_key(def_key)
            .system_id(system_id)
            .task(Some(task_id.to_string()), node)
            .assignee(Some(to_user.to_string())),
    )
    .await;
}

/// emit 一批 task.canceled（P0：ExecutionResult.canceled_tasks 透出——或签收口/驳回否决/
/// 减签/终止/撤回统一作废口径；payload.reason 供已办「已作废」细分推导）。
async fn emit_task_canceled(rt: &FlowRuntime, result: &cmx_flow_engine::ExecutionResult) {
    if result.canceled_tasks.is_empty() {
        return;
    }
    let loaded = rt.engine.store().load_snapshot(&result.instance_id).await.ok();
    let (def_key, biz_key, system_id) = loaded
        .as_ref()
        .map(|snap| {
            (
                Some(snap.instance.definition_key.clone()),
                snap.instance.business_key.clone(),
                snap.instance.system_id.clone(),
            )
        })
        .unwrap_or((None, None, None));
    let ts = now_rfc3339();
    let events = result
        .canceled_tasks
        .iter()
        .map(|c| {
            FlowEvent::new(FlowEventKind::TaskCanceled, &result.instance_id, ts.clone())
                .definition_key(def_key.clone())
                .business_key(biz_key.clone())
                .system_id(system_id.clone())
                .task(Some(c.task_id.clone()), None)
                .reason(Some(c.reason.as_str().to_string()))
        })
        .collect();
    publish_events(rt, events).await;
}

/// emit 一条 task.assigned（P0 任务监听器最小面：任务落定办理人即发——claim/transfer/
/// delegate/addsign/removesign 五 handler；assignee = 落定后办理人）。
async fn emit_task_assigned(rt: &FlowRuntime, instance_id: &str, task_id: &str, assignee: &str) {
    let loaded = rt.engine.store().load_snapshot(instance_id).await.ok();
    let (node, def_key, biz_key, system_id) = loaded
        .as_ref()
        .map(|snap| {
            let node = snap
                .tasks
                .iter()
                .find(|t| t.id == task_id)
                .map(|t| t.node_bpmn_id.clone());
            (
                node,
                Some(snap.instance.definition_key.clone()),
                snap.instance.business_key.clone(),
                snap.instance.system_id.clone(),
            )
        })
        .unwrap_or((None, None, None, None));
    publish_event(
        rt,
        FlowEvent::new(FlowEventKind::TaskAssigned, instance_id, now_rfc3339())
            .definition_key(def_key)
            .business_key(biz_key)
            .system_id(system_id)
            .task(Some(task_id.to_string()), node)
            .assignee(Some(assignee.to_string())),
    )
    .await;
}

/// P0 auto_pass 留痕合成：任务创建即办结，不进引擎既有 emit 通路——由 app 层依
/// `ExecutionResult.auto_passed` 合成补发 created+completed 各一条，并补写
/// APPROVE_AUTO 意见（引擎不持有 comment 表，对齐 diff-then-emit 模式）：
/// decision='APPROVE_AUTO'，comment 结构化 JSON 分得清自动通过原因、回得出「本应派给谁」。
async fn emit_auto_pass(rt: &FlowRuntime, result: &cmx_flow_engine::ExecutionResult) {
    if result.auto_passed.is_empty() {
        return;
    }
    let loaded = rt.engine.store().load_snapshot(&result.instance_id).await.ok();
    let (def_key, biz_key, system_id, org_source, def_version) = loaded
        .as_ref()
        .map(|snap| {
            (
                Some(snap.instance.definition_key.clone()),
                snap.instance.business_key.clone(),
                snap.instance.system_id.clone(),
                snap.instance.variables.to_json().get("__orgSource").cloned(),
                snap.instance.definition_version,
            )
        })
        .unwrap_or((None, None, None, None, None));
    let ts = now_rfc3339();
    let mut events = Vec::new();
    for ap in &result.auto_passed {
        for kind in [FlowEventKind::TaskCreated, FlowEventKind::TaskCompleted] {
            events.push(
                FlowEvent::new(kind, &result.instance_id, ts.clone())
                    .definition_key(def_key.clone())
                    .business_key(biz_key.clone())
                    .system_id(system_id.clone())
                    .task(Some(ap.task_id.clone()), Some(ap.node_bpmn_id.clone()))
                    .assignee(Some("system".to_string())),
            );
        }
        // 意见补写（失败仅告警 + 计数：意见是审计旁路，不回滚自动通过）。
        let reason_str = match ap.reason {
            cmx_flow_model::AutoPassReason::SelfApproval => "self_approval",
            cmx_flow_model::AutoPassReason::EmptyAuto => "empty_auto",
        };
        let detail = json!({
            "reason": reason_str,
            "resolved": ap.resolved,
            "resolvedFromOrg": ap.resolved_from_org,
            "orgSource": org_source,
            "defVersion": def_version,
        });
        if let Err(e) = crate::biz_link::insert_task_comment(
            rt,
            &result.instance_id,
            &ap.task_id,
            &ap.node_bpmn_id,
            Some("system".to_string()),
            Some("system".to_string()),
            None,
            Some("APPROVE_AUTO".to_string()),
            Some(detail.to_string()),
        )
        .await
        {
            SIDE_EFFECT_ERRORS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::warn!(instance = %result.instance_id, task = %ap.task_id, error = %e, "auto_pass 意见补写失败（自动通过不受影响）");
        }
    }
    publish_events(rt, events).await;
}

// ————————————————————— 错误桥 —————————————————————

/// 旁路写失败计数（009-2 随批次 1 合并改造）：业务成功但旁路留痕/补偿失败（意见留痕、
/// bizLink 回滚补偿）的窗口——不再 `let _ =` 吞错，warn 日志 + 计数（mon 端点暴露，
/// M3 随 013 观测口径归一）。
pub static SIDE_EFFECT_ERRORS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn engine_err(e: cmx_flow_engine::Error) -> FlowError {
    // 技术债 007：并发覆盖冲突 → HTTP 409（fail-fast 语义与 400 同理，R28）——
    // 「实例已被并发推进」是接入方可理解、可重试的明确状态，不淹没在 200+code=1 里。
    // 仅对**未包裹**路径保留 409：CAS 七处的残余冲突已被引擎转分类（见下），不再走到这里。
    if let cmx_flow_engine::Error::Store(cmx_flow_model::StoreError::Conflict(msg)) = &e {
        return FlowError::conflict(format!("CONCURRENCY_CONFLICT: {msg}"));
    }
    // P0：CAS 重试耗尽的残余冲突 → 业务错误（前端统一提示「并发冲突请刷新重试」，
    // 与 409 形态文案对齐；不引入新状态码、不动 cmx-engine-kit）。
    if let cmx_flow_engine::Error::ConcurrentConflict(msg) = &e {
        return crate::resp::biz_err(format!("并发冲突，请刷新后重试（{msg}）"));
    }
    // P0：提交闸未过（主流程/消息启动路径）→ 400，文案一次列全缺失节点。
    if let cmx_flow_engine::Error::ApprovalGateMissing { org, def_key, nodes } = &e {
        return FlowError::bad_request(format!(
            "组织「{org}」尚未配置流程「{def_key}」以下节点的审批定义：{nodes}（请在【流程管理 → 审批定义】工作台配置）"
        ));
    }
    crate::resp::biz_err(e.to_string())
}
fn def_err(e: cmx_flow_def::DefError) -> FlowError {
    crate::resp::biz_err(e.to_string())
}
fn msg_err(msg: String) -> FlowError {
    crate::resp::biz_err(msg)
}

// ═══════════ 授权 helpers（技术债 004 越权面收口，治理方案批次 3） ═══════════

/// 流程运维占位角色（对齐事件订阅域的 `flow-event-admin` 先例）：
/// 持有者可代他人查询/操作（运维台场景）；用户身份越权判定统一豁免。
pub const FLOW_ADMIN_ROLE: &str = "flow-admin";

/// 平台管理员角色：门户超管（admin）持有的角色，视同流程运维（平台管理员
/// 可发布/干预流程是运维共识，不再额外分配 flow-admin）。
pub const PLATFORM_ADMIN_ROLE: &str = "admin";

/// 是否持有流程运维角色（`flow-admin` 或平台 `admin` 任一即可）。
pub fn is_flow_admin() -> bool {
    crate::tenant::current_roles()
        .iter()
        .any(|r| r == FLOW_ADMIN_ROLE || r == PLATFORM_ADMIN_ROLE)
}

/// 委托令牌 fail-close（004/003-3）：请求带了 `X-Delegated-User-Token` 但验签失败时，
/// 涉及用户身份的动作端点一律拒绝——不再静默降级为纯服务身份（那是「key + 坏令牌
/// 可继续发起/取消」的越权残留）。纯查询端点不调用本函数（降级放行）。
fn ensure_delegation_valid() -> Result<()> {
    if crate::tenant::delegation_failed() {
        return Err(FlowError::bad_request(
            "DELEGATION_TOKEN_INVALID: 请求携带的委托用户令牌验签失败，涉及用户身份的操作已拒绝",
        ));
    }
    Ok(())
}

/// 服务端身份优先（004）：解析「本次查询主体」。
/// - 有服务端身份（JWT/委托令牌）：query 自报值与之不一致 → 403（消「传谁查谁」枚举面）；
///   flow-admin 角色豁免（运维台代查）。
/// - 无服务端身份（auth off / 纯服务 key）：沿用 query 值——M2M 场景用户维度本就是路由参数，
///   off 模式是显式 opt-in 的无鉴权形态（批次 0 已 fail-fast）。
pub fn effective_query_user(query_user: Option<&str>) -> Result<Option<String>> {
    let q = query_user.map(str::trim).filter(|s| !s.is_empty());
    match crate::tenant::current_user() {
        Some(server_user) => match q {
            Some(qu) if qu != server_user && !is_flow_admin() => {
                Err(FlowError::forbidden(format!(
                    "IDENTITY_MISMATCH: 服务端身份 {server_user} 与请求自报身份 {qu} 不一致，拒绝代查（运维代查请使用 {FLOW_ADMIN_ROLE} 角色）"
                )))
            }
            // X2-3b（S-08）：admin 显式传 qu = 真代查（此前被静默替换为 admin 自己，
            // 「运维台代查」名不副实）；行为变化面 = 本函数全部 5 个调用点。
            Some(qu) if qu != server_user => Ok(Some(qu.to_string())),
            _ => Ok(Some(server_user)),
        },
        None => Ok(q.map(|s| s.to_string())),
    }
}

/// 操作者身份校验（004）：body 自报的操作者必须等于服务端身份（JWT/委托令牌解出者）。
/// 无服务端身份（off / 纯 key）时放行（同上口径）；flow-admin 豁免。
fn require_actor_matches(body_user: &str, action: &str) -> Result<()> {
    if let Some(su) = crate::tenant::current_user()
        && su != body_user
        && !is_flow_admin()
    {
        return Err(FlowError::forbidden(format!(
            "IDENTITY_MISMATCH: 服务端身份 {su} 无权以 {body_user} 名义执行 {action}"
        )));
    }
    Ok(())
}

/// 实例读取参与方过滤（004，OWASP API Top1 BOLA 标准解）：有用户身份且非运维角色时，
/// 请求者须为该实例参与方（发起人/办理人/候选人/被抄送人）；系统 key（M2M）与 off
/// 形态放行——系统边界由 003 结构化 key 声明治理，此处只收「用户身份横向读取」面。
async fn ensure_instance_participant(rt: &FlowRuntime, instance_id: &str) -> Result<()> {
    let _ = rt;
    // X2-6（S-05，用户拍板收紧）：005 的 system 隔离闭环到详情面——结构化 key 声明了
    // system 时，实例 system_id 不匹配即 403（NULL 存量行放行，两阶段迁移口径）。
    if let Some(sys) = crate::tenant::current_system() {
        match crate::biz_link::instance_system_matches(instance_id, &sys).await {
            Ok(false) => {
                return Err(FlowError::forbidden(format!(
                    "SYSTEM_MISMATCH: 系统 {sys} 的 key 无权读取实例 {instance_id}（跨系统归属）"
                )))
            }
            Ok(true) => {}
            Err(e) => return Err(msg_err(e)),
        }
    }
    let Some(user) = crate::tenant::current_user() else {
        return Ok(());
    };
    if is_flow_admin() {
        return Ok(());
    }
    match crate::biz_link::user_participates(instance_id, &user).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(FlowError::forbidden(format!(
            "NOT_PARTICIPANT: 用户 {user} 不是实例 {instance_id} 的参与方（发起/办理/候选/抄送），拒绝读取"
        ))),
        Err(e) => Err(msg_err(e)),
    }
}

/// 003 定义白名单校验：结构化 key 声明了 `allowedDefinitionKeys` 时，发起的
/// definitionKey 必须命中（精确全等）；legacy key / 空白名单放行（两阶段迁移）。
fn ensure_definition_allowed(definition_key: &str) -> Result<()> {
    let allowed = crate::tenant::current_allowed_definition_keys();
    if !allowed.is_empty() && !allowed.iter().any(|k| k == definition_key) {
        let system = crate::tenant::current_system().unwrap_or_else(|| "-".to_string());
        return Err(FlowError::forbidden(format!(
            "DEFINITION_NOT_ALLOWED: 系统 {system} 的 key 声明不含流程 {definition_key} 的发起权限"
        )));
    }
    Ok(())
}

/// 破坏性干预闸（X2-7，用户拍板本批收紧）：migrate/jump/suspend/resume/retry-incident/
/// dead-letter 处置类动作——用户身份须持 [`FLOW_ADMIN_ROLE`]；系统 key / off 形态放行
/// （两阶段：019 key 轮换 + 结构化拆分后收紧为 system 匹配）。坏委托令牌一律拒绝。
fn ensure_ops_access(action: &str) -> Result<()> {
    ensure_delegation_valid()?;
    if let Some(user) = crate::tenant::current_user()
        && !is_flow_admin()
    {
        return Err(FlowError::forbidden(format!(
            "FLOW_ADMIN_REQUIRED: 动作 {action} 需 {FLOW_ADMIN_ROLE} 角色（当前用户 {user}）"
        )));
    }
    Ok(())
}

/// [`ensure_ops_access`] 的 pub 门（审批定义域 handlers 复用同一运维角色族）。
pub fn ensure_ops_access_pub(action: &str) -> Result<()> {
    ensure_ops_access(action)
}

/// 变量操纵类端点的 system 归属（X2-7）：correlate/set-variables/async-jobs 等「向实例
/// merge 任意变量」的原语——结构化 key 只能操纵本系统实例（X2-6 同口径）。
async fn ensure_instance_system(instance_id: &str, action: &str) -> Result<()> {
    if let Some(sys) = crate::tenant::current_system() {
        match crate::biz_link::instance_system_matches(instance_id, &sys).await {
            Ok(false) => {
                return Err(FlowError::forbidden(format!(
                    "SYSTEM_MISMATCH: 系统 {sys} 的 key 无权对实例 {instance_id} 执行 {action}（跨系统归属）"
                )))
            }
            Ok(true) => {}
            Err(e) => return Err(msg_err(e)),
        }
    }
    Ok(())
}

/// 006 写操作门槛（定义/表单/子流程绑定的发布-删除-改写类动作）：
/// - 用户身份（JWT/委托）：须持 [`FLOW_ADMIN_ROLE`] 角色（流程管理员），否则 403；
/// - 系统身份（结构化 key 声明了 system）：资源 key 必须落在本系统命名空间
///   （`<system>_` 前缀），否则 403——跨系统覆盖定义/撞名互覆的护栏；
/// - 无身份（off / legacy key）：放行（两阶段迁移过渡态；off 是显式 opt-in 形态）。
///
/// 每次放行的写动作打 operator 审计日志。
fn ensure_write_access(resource_key: &str, action: &str) -> Result<()> {
    let system = crate::tenant::current_system();
    if let Some(user) = crate::tenant::current_user() {
        if !is_flow_admin() {
            return Err(FlowError::forbidden(format!(
                "FLOW_ADMIN_REQUIRED: 动作 {action} 需 {FLOW_ADMIN_ROLE} 角色（当前用户 {user}）"
            )));
        }
    } else if let Some(sys) = system {
        let prefix = format!("{sys}_");
        if !resource_key.starts_with(&prefix) {
            return Err(FlowError::forbidden(format!(
                "NAMESPACE_MISMATCH: 系统 {sys} 只能操作 `{prefix}*` 命名空间的资源，拒绝操作 {resource_key}（{action}）"
            )));
        }
    }
    tracing::info!(
        operator = crate::tenant::current_display_user().unwrap_or_else(|| "service".into()),
        system = crate::tenant::current_system(),
        action,
        resource = resource_key,
        "流程定义写操作审计"
    );
    Ok(())
}

/// 载入实例并返回视图信封（多个 handler 共用）。
async fn load_view(rt: &FlowRuntime, instance_id: &str) -> Result<Json<ApiResp<Value>>> {
    let snap = rt
        .engine
        .store()
        .load_snapshot(instance_id)
        .await
        .map_err(|e| msg_err(format!("载入实例失败: {e}")))?;
    Ok(Json(ApiResp::ok(instance_view(&snap))))
}

// ————————————————————— 定义（设计器） —————————————————————

/// 全部流程定义 → 前端画图用的 JSON（每个含节点 + 边）。来源引擎已装载定义（运行态视角）。
/// R4.1：只列各 key 的 active 版本（注册表含在跑 pin 的历史版本，画图列表不重复出）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/definitions/list",
    tag = "定义",
    summary = "引擎已装载定义列表（画图用）",
    request_body(content = Value, description = "无请求体（可省略 body）"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn get_definitions(
) -> Result<Json<ApiResp<Value>>> {
    let rt = flow().await?;
    let defs: Vec<Value> = rt
        .engine
        .active_definitions()
        .iter()
        .map(definition_view)
        .collect();
    Ok(Json(ApiResp::ok(json!({ "definitions": defs }))))
}

/// 设计器用的定义列表 → 来源定义库（草稿 + 已发布全都列，设计态视角）。
/// 与 get_definitions 区别：那个是引擎运行态已装载的；这个是库里所有可编辑的定义。
/// 每条附带版本序列（versions[]，版本号降序，含变更说明），activeVersion=当前生效版本。
#[utoipa::path(
    post,
    path = "/api/flow/v1/design/definitions",
    tag = "定义",
    summary = "设计器定义列表（草稿+已发布，含版本序列）",
    request_body(content = Value, description = "无请求体（可省略 body）"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn list_design_definitions(
) -> Result<Json<ApiResp<Value>>> {
    let rt = flow().await?;
    let recs = rt.def_svc.list().await.map_err(def_err)?;
    // 一次取全部版本，按 def_key 分组（省 N+1）。
    let all_vers = rt.def_svc.list_all_versions().await.map_err(def_err)?;
    // 「哪些定义是子流程」= 被引用为子流程目标的 key 集合（派生，零 schema）：
    //   ① 固定引用：任一 callActivity 的 calledElement（遍历运行态 IR）。
    //   ② 组织路由：任一 subflow_binding.target_definition_key（绑定表）。
    // 被引用者不在主流程列表展示（前端据 isSubflow 过滤）。
    let mut subflow_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    {
        use cmx_flow_model::NodeKind;
        let defs_ir = rt.definitions.read().await;
        for d in defs_ir.iter() {
            for n in &d.nodes {
                if let NodeKind::CallActivity(ca) = &n.kind
                    && !ca.called_element.is_empty()
                {
                    subflow_keys.insert(ca.called_element.clone());
                }
            }
        }
    }
    if let Ok(targets) = rt.binding_store.list_all_target_keys().await {
        subflow_keys.extend(targets);
    }
    let defs: Vec<Value> = recs
        .iter()
        .map(|r| {
            let versions: Vec<Value> = all_vers
                .iter()
                .filter(|v| v.def_key == r.key)
                .map(version_meta_view)
                .collect();
            json!({
                "key": r.key,
                "name": r.name,
                "domain": r.domain,
                "application": r.application,
                "module": r.module,
                "state": r.state.as_str(),
                "activeVersion": r.active_version,
                "versionCount": versions.len(),
                "versions": versions,
                "startable": true,
                "isSubflow": subflow_keys.contains(&r.key),
            })
        })
        .collect();
    Ok(Json(ApiResp::ok(json!({ "definitions": defs }))))
}

/// 单条版本元信息 → 前端 JSON（对齐报表版本字段命名习惯）。
fn version_meta_view(v: &cmx_flow_def::VersionMeta) -> Value {
    json!({
        "version": v.version,
        "note": v.note,
        "publishedAt": v.published_at.to_rfc3339(),
        "publishedBy": v.published_by,
    })
}

/// 设计器：存草稿请求。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SaveDraftReq {
    name: String,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    application: Option<String>,
    #[serde(default)]
    module: Option<String>,
    #[serde(default)]
    category: Option<String>,
    /// 设计器导出的 BPMN 2.0 XML。
    bpmn_xml: String,
    /// 所属流程分组 id（20260902 重构：定义页「在分组下新建」入口透传；可空 = 未分组。
    /// 仅新建时生效——已存在定义保存草稿不改分组，改挂走 /definitions/set-group）。
    #[serde(default)]
    group_id: Option<i64>,
    #[serde(default)]
    updated_by: Option<String>,
    /// 协同 M1 乐观锁：载入草稿时的 updatedAt（RFC3339）。当前草稿更新时间已推进则返回冲突不覆盖。
    #[serde(default)]
    base_updated_at: Option<String>,
}

/// 设计器：存草稿（先试编译挡回非法 BPMN）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/definitions/draft",
    tag = "定义",
    summary = "存草稿（试编译校验）",
    request_body(content = SaveDraftReq, description = "{key, name, domain?, application?, module?, category?, bpmnXml, note?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn save_definition_draft(
    Json(req): Json<SaveDraftReq>,
) -> Result<Json<ApiResp<Value>>> {
    // 006：存草稿是写操作（覆盖既有草稿），与发布同门槛。闸校验对象 = BPMN `<process id>`
    // 派生的真实 key（审查 S-01：按 name 校验可「合规 name + BPMN 写他人命名空间」绕过；
    // validate_bpmn 与 save_draft_checked 内部派生同源同值，双编译毫秒级）。
    let draft_key = cmx_flow_def::validate_bpmn(&req.bpmn_xml).map_err(def_err)?;
    ensure_write_access(&draft_key, "保存流程草稿")?;
    let rt = flow().await?;
    let actor = req
        .updated_by
        .clone()
        .or_else(crate::tenant::current_display_user)
        .filter(|s| !s.is_empty());
    let outcome = rt
        .def_svc
        .save_draft_checked(
            &req.name,
            req.domain,
            req.application,
            req.module,
            req.category,
            &req.bpmn_xml,
            req.group_id,
            actor.clone(),
            req.base_updated_at,
        )
        .await
        .map_err(def_err)?;
    match outcome {
        cmx_flow_def::SaveDraftOutcome::Saved(rec) => {
            let updated_at = rec.updated_at.to_rfc3339();
            // 协同 M1：通知同草稿其他编辑者（谁存了 + 新时间戳，供「载入最新」）。
            crate::collab::publish_draft_saved(&rec.key, actor, &updated_at);
            Ok(Json(ApiResp::ok(json!({
                "key": rec.key,
                "name": rec.name,
                "state": rec.state.as_str(),
                "activeVersion": rec.active_version,
                "updatedAt": updated_at,
                "conflict": false,
            }))))
        }
        cmx_flow_def::SaveDraftOutcome::Conflict {
            current_updated_at,
            updated_by,
        } => Ok(Json(ApiResp::ok(json!({
            "conflict": true,
            "currentUpdatedAt": current_updated_at,
            "updatedBy": updated_by,
        })))),
    }
}

/// 设计器「校验」：只试编译 BPMN（真跑 compile + check_topology），**不落库**。
///
/// 与 save_draft 走同一道编译闸，但纯只读——设计器在保存前就能拿到真实诊断（无 start、
/// 死循环、网关无出口、引擎不支持的元素等），而非假的「有没有 process 字样」。
/// 语法/拓扑非法也回 HTTP 200 + `{valid:false,error}`，便于前端就地渲染，无需 catch。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ValidateDefReq {
    /// 设计器导出的 BPMN 2.0 XML。
    bpmn_xml: String,
}

#[utoipa::path(
    post,
    path = "/api/flow/v1/definitions/validate",
    tag = "定义",
    summary = "校验 BPMN XML（不落库）",
    request_body(content = ValidateDefReq, description = "{xml}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn validate_definition(
    Json(req): Json<ValidateDefReq>,
) -> Result<Json<ApiResp<Value>>> {
    match cmx_flow_def::validate_bpmn(&req.bpmn_xml) {
        Ok(key) => Ok(Json(ApiResp::ok(json!({ "valid": true, "key": key })))),
        Err(e) => Ok(Json(ApiResp::ok(json!({ "valid": false, "error": e.to_string() })))),
    }
}


/// 宽容解析可选 i32：JSON 数字直收；整数字符串 parse（浏览器 select/输入框 value 恒为
/// 字符串，历史页面已按 `version: "3"` 传参——契约层统一收编，新调用方不再 422）。
/// null/空串 → None；其余形态报反序列化错。
fn de_opt_i32_flexible<'de, D>(de: D) -> std::result::Result<Option<i32>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<serde_json::Value>::deserialize(de)?;
    match raw {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Number(n)) => n
            .as_i64()
            .and_then(|v| i32::try_from(v).ok())
            .map(Some)
            .ok_or_else(|| serde::de::Error::custom("必须是 32 位整数")),
        Some(serde_json::Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                return Ok(None);
            }
            t.parse::<i32>()
                .map(Some)
                .map_err(|_| serde::de::Error::custom(format!("非法整数: {s:?}")))
        }
        Some(other) => Err(serde::de::Error::custom(format!(
            "必须是整数或整数字符串，收到: {other}"
        ))),
    }
}

/// 可选 ?version=N：取指定历史版本的 XML（版本切换用），不传则取当前草稿。
/// 定义详情请求：key 定位 + 可选历史版本（缺省看草稿/当前生效）。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DefinitionDetailReq {
    /// 流程定义 key。
    key: String,
    /// 看指定历史版本（缺省 = 草稿；数字/整数字符串均可，浏览器下拉框值是字符串）。
    #[serde(default, deserialize_with = "de_opt_i32_flexible")]
    version: Option<i32>,
}

#[cfg(test)]
mod version_de_tests {
    use super::*;

    fn parse(v: serde_json::Value) -> std::result::Result<Option<i32>, String> {
        serde_json::from_value::<DefinitionDetailReq>(v)
            .map(|r| r.version)
            .map_err(|e| e.to_string())
    }

    #[test]
    fn version_accepts_number_and_digit_string() {
        assert_eq!(parse(serde_json::json!({"key": "k"})).unwrap(), None);
        assert_eq!(
            parse(serde_json::json!({"key": "k", "version": 3})).unwrap(),
            Some(3)
        );
        // 用户报障案例：浏览器下拉框 value 字符串直传。
        assert_eq!(
            parse(serde_json::json!({"key": "k", "version": "3"})).unwrap(),
            Some(3)
        );
        assert_eq!(
            parse(serde_json::json!({"key": "k", "version": null})).unwrap(),
            None
        );
        assert_eq!(parse(serde_json::json!({"key": "k", "version": ""})).unwrap(), None);
        assert_eq!(
            parse(serde_json::json!({"key": "k", "version": " 7 "})).unwrap(),
            Some(7)
        );
    }

    #[test]
    fn version_rejects_non_integer() {
        assert!(parse(serde_json::json!({"key": "k", "version": "abc"})).is_err());
        assert!(parse(serde_json::json!({"key": "k", "version": true})).is_err());
        assert!(parse(serde_json::json!({"key": "k", "version": 3.5})).is_err());
    }
}

/// POST /definitions/detail —— 取定义详情（含 BPMN XML 与版本序列）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/definitions/detail",
    tag = "定义",
    summary = "定义详情（含 BPMN XML 与版本序列；version 看历史）",
    request_body(content = DefinitionDetailReq, description = "{key, version?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn get_definition_detail(
    Json(q): Json<DefinitionDetailReq>,
) -> Result<Json<ApiResp<Value>>> {
    let key = q.key.clone();
    let rt = flow().await?;
    let rec = rt
        .def_svc
        .get(&key)
        .await
        .map_err(def_err)?
        .ok_or_else(|| msg_err(format!("定义不存在: {key}")))?;
    // 版本列表（降序）。
    let versions: Vec<Value> = rt
        .def_svc
        .list_versions(&key)
        .await
        .map_err(def_err)?
        .iter()
        .map(version_meta_view)
        .collect();
    // ?version=N → 取该历史版本 XML；否则用当前草稿。
    let (xml, shown_version) = if let Some(vn) = q.version {
        let ver = rt
            .def_svc
            .get_version(&key, vn)
            .await
            .map_err(def_err)?
            .ok_or_else(|| msg_err(format!("版本不存在: {key}@v{vn}")))?;
        (Some(ver.bpmn_xml), Some(vn))
    } else {
        (rec.draft_xml.clone(), rec.active_version)
    };
    Ok(Json(ApiResp::ok(json!({
        "key": rec.key,
        "name": rec.name,
        "domain": rec.domain,
        "application": rec.application,
        "module": rec.module,
        "category": rec.category,
        "groupId": rec.group_id,
        "state": rec.state.as_str(),
        "activeVersion": rec.active_version,
        "shownVersion": shown_version,
        "versions": versions,
        "bpmnXml": xml,
        "updatedAt": rec.updated_at.to_rfc3339(),
    }))))
}

/// ⑤：取一个定义的变量声明 + 摊平路径列表（设计器下拉的唯一数据源）。`version` 看指定版本。
///
/// `POST /definitions/variables`（body: {key, version?}）
#[utoipa::path(
    post,
    path = "/api/flow/v1/definitions/variables",
    tag = "定义",
    summary = "定义变量声明 + 摊平路径列表（设计器下拉）",
    request_body(content = DefinitionDetailReq, description = "{key, version?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn get_definition_variables(
    Json(q): Json<DefinitionDetailReq>,
) -> Result<Json<ApiResp<Value>>> {
    let key = q.key.clone();
    let rt = flow().await?;
    let rec = rt
        .def_svc
        .get(&key)
        .await
        .map_err(def_err)?
        .ok_or_else(|| msg_err(format!("定义不存在: {key}")))?;
    let xml = if let Some(vn) = q.version {
        rt.def_svc
            .get_version(&key, vn)
            .await
            .map_err(def_err)?
            .map(|v| v.bpmn_xml)
            .ok_or_else(|| msg_err(format!("版本不存在: {key}@v{vn}")))?
    } else {
        rec.draft_xml
            .clone()
            .ok_or_else(|| msg_err(format!("定义 {key} 无草稿 XML")))?
    };
    // 编译取 var_schema（坏 XML → 空 schema，不阻断下拉）。
    let schema = cmx_flow_bpmn::compile(&xml)
        .ok()
        .and_then(|d| d.var_schema)
        .unwrap_or_default();
    let paths: Vec<Value> = schema
        .flatten_paths()
        .iter()
        .map(|p| {
            json!({
                "path": p.path,
                "type": p.var_type.as_str(),
                "label": p.label,
                "description": p.description,
                "required": p.required,
                "isCollection": p.is_collection,
                "enumOptions": p.enum_options,
            })
        })
        .collect();
    Ok(Json(ApiResp::ok(json!({
        "key": key,
        "schema": schema,
        "paths": paths,
    }))))
}

/// ⑤：校验一份变量声明的 shape（设计器保存前用）。body = { schema: [VarDecl...] }。
#[derive(Deserialize, utoipa::ToSchema)]
pub struct ValidateVarsReq {
    /// 内核 VarSchema 不入 schema 树（红线：cmx-flow-model 不加 utoipa 依赖），按通用对象展示。
    #[schema(value_type = Object)]
    schema: cmx_flow_model::VarSchema,
}

#[utoipa::path(
    post,
    path = "/api/flow/v1/definitions/variables/validate",
    tag = "定义",
    summary = "校验变量声明 shape",
    request_body(content = ValidateVarsReq, description = "{schema: VarDecl[]}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn validate_definition_variables(
    Json(req): Json<ValidateVarsReq>,
) -> Result<Json<ApiResp<Value>>> {
    let violations = req.schema.validate_shape();
    let items: Vec<Value> = violations
        .iter()
        .map(|v| json!({ "var": v.var, "code": format!("{:?}", v.code), "message": v.message }))
        .collect();
    Ok(Json(ApiResp::ok(json!({
        "valid": violations.is_empty(),
        "violations": items,
    }))))
}

/// 设计器：发布请求。note = 本次发布的变更说明（可空）。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct PublishReq {
    /// 待发布定义 key。
    key: String,
    /// 本次发布的变更说明（可空）。
    #[serde(default)]
    note: Option<String>,
    /// 发布人（审计留痕，可空）。
    #[serde(default)]
    published_by: Option<String>,
}

/// H1 热装载：取指定版本的 XML → 编译 → deploy_versioned 到运行引擎 + 刷新 rt.definitions。
/// 返回是否成功热装载。任一步失败仅告警不回滚（版本已落库）。publish/activate 共用。
///
/// R4.1 装载协议：回填 def.version 后 `deploy_versioned(promote_active=true)`——热装载的
/// 必是主表现 active 版本（publish/activate 后 mark_published 已指到它），active 槽与
/// pinned[version] 双写。rt.definitions 刷新按 **(key, version) 精确定位**替换，miss 才
/// push——首个 key 命中槽替换在多版本并存时会错刷（如 activate(v1) 时把 [active v2,
/// pinned v1] 刷成 [v1, v1] 丢失 v2 条目）。
pub(crate) async fn hot_load_version(rt: &FlowRuntime, key: &str, version: i32) -> bool {
    match rt.def_svc.get_version(key, version).await {
        Ok(Some(ver)) => match cmx_flow_bpmn::compile(&ver.bpmn_xml) {
            Ok(mut def) => {
                def.version = Some(version);
                if let Err(e) = rt.engine.deploy_versioned(def.clone(), true) {
                    tracing::warn!(key = %key, error = %e, "热装载 deploy 失败");
                    false
                } else {
                    let mut defs = rt.definitions.write().await;
                    match defs
                        .iter_mut()
                        .find(|d| d.key == def.key && d.version == Some(version))
                    {
                        Some(slot) => *slot = def,
                        None => defs.push(def),
                    }
                    tracing::info!(key = %key, version, "已热装载定义版本");
                    true
                }
            }
            Err(e) => {
                tracing::warn!(key = %key, error = %e, "热装载编译失败");
                false
            }
        },
        Ok(None) => {
            tracing::warn!(key = %key, version, "热装载取版本 XML 为空");
            false
        }
        Err(e) => {
            tracing::warn!(key = %key, error = %e, "热装载取版本失败");
            false
        }
    }
}

/// 强校验 D2：对一段 BPMN XML 过发布闸（compile → required×策略检查）。
/// publish / activate 两入口共用；开关关闭时零影响直接放行。
fn ensure_publishable_xml(xml: &str) -> Result<()> {
    if !crate::publish_gate::gate_enabled() {
        return Ok(());
    }
    let def = cmx_flow_bpmn::compile(xml)
        .map_err(|e| FlowError::bad_request(format!("BPMN 编译失败: {e}")))?;
    // R4.2 拓扑闸：可编译但拓扑违规的定义此前能发布成功、却会让任何副本装载必失败
    // （新发起 404 / 失效重装恒败）——发布前置拦截，堵「能发布不能装载」缺口。
    cmx_flow_engine::Engine::<cmx_flow_store_pg::PgRuntimeStore>::check_topology(&def)
        .map_err(|e| FlowError::bad_request(format!("BPMN 拓扑不支持: {e}")))?;
    crate::publish_gate::check_required_needs_strict(
        def.var_schema.as_ref(),
        def.var_validation.as_deref(),
    )
    .map_err(FlowError::bad_request)
}

/// 设计器：发布（草稿 → 版本 +1）。**H1：发布即热装载到运行引擎，无需重启。**
/// `POST /definitions/publish`（body: {key, note?, publishedBy?}）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/definitions/publish",
    tag = "定义",
    summary = "发布（版本+1，热装载即时生效）",
    request_body(content = PublishReq, description = "{key, note?, publishedBy?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn publish_definition(
    Json(req): Json<PublishReq>,
) -> Result<Json<ApiResp<Value>>> {
    let key = req.key.clone();
    let rt = flow().await?;
    // 006 写操作门槛：发布按角色/命名空间守卫 + operator 审计。
    ensure_write_access(&key, "发布流程定义")?;
    // 强校验 D2 发布闸：required×非 strict 拒绝发布（文案带出路）；在落库之前拦截，
    // 历史 lenient+required 版本不回溯、重新发布时受闸。
    {
        let xml = rt
            .def_svc
            .get(&key)
            .await
            .map_err(def_err)?
            .and_then(|r| r.draft_xml)
            .ok_or_else(|| FlowError::bad_request(format!("无可发布的草稿: {key}")))?;
        ensure_publishable_xml(&xml)?;
    }

    let version = rt
        .def_svc
        .publish(&key, req.note, req.published_by)
        .await
        .map_err(def_err)?;

    let hot_loaded = hot_load_version(&rt, &key, version).await;
    // R4.2：跨节点失效广播（本进程已热装载；其余副本按消息/指纹轮询收敛）。
    crate::def_invalidate::notify_invalidate("definition", "upsert", &key, Some(version)).await;

    Ok(Json(ApiResp::ok(json!({
        "key": key,
        "version": version,
        "hotLoaded": hot_loaded,
        "note": if hot_loaded { "已发布并热装载，立即生效" } else { "已发布；热装载失败，重启服务后生效" },
    }))))
}

/// 定义 key 定位请求（版本列表等单定义只读端点共用）。
#[derive(Deserialize, utoipa::ToSchema)]
pub struct DefinitionKeyReq {
    /// 流程定义 key。
    key: String,
}

/// 设计器：列某定义的全部版本（版本号降序）。`POST /definitions/versions/list`。
#[utoipa::path(
    post,
    path = "/api/flow/v1/definitions/versions/list",
    tag = "定义",
    summary = "版本列表（版本号降序）",
    request_body(content = DefinitionKeyReq, description = "{key}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn list_definition_versions(
    Json(req): Json<DefinitionKeyReq>,
) -> Result<Json<ApiResp<Value>>> {
    let key = req.key.clone();
    let rt = flow().await?;
    let rec = rt
        .def_svc
        .get(&key)
        .await
        .map_err(def_err)?
        .ok_or_else(|| msg_err(format!("定义不存在: {key}")))?;
    let versions: Vec<Value> = rt
        .def_svc
        .list_versions(&key)
        .await
        .map_err(def_err)?
        .iter()
        .map(version_meta_view)
        .collect();
    Ok(Json(ApiResp::ok(json!({
        "key": rec.key,
        "activeVersion": rec.active_version,
        "versions": versions,
    }))))
}

/// 定义版本定位请求（activate / delete 共用）。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DefinitionVersionReq {
    /// 流程定义 key。
    key: String,
    /// 版本号。
    version: i32,
}

/// 设计器：激活指定版本为当前生效版本（对标报表「设为默认版本」）。
/// `POST /definitions/versions/activate`（body: {key, version}）。激活即热装载生效。
#[utoipa::path(
    post,
    path = "/api/flow/v1/definitions/versions/activate",
    tag = "定义",
    summary = "激活指定版本（对标报表设默认版本）",
    request_body(content = DefinitionVersionReq, description = "{key, version}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn activate_definition_version(
    Json(req): Json<DefinitionVersionReq>,
) -> Result<Json<ApiResp<Value>>> {
    let (key, version) = (req.key.clone(), req.version);
    // 006：激活历史版本同样影响在跑实例，与发布同门槛。
    ensure_write_access(&key, "激活流程定义版本")?;
    let rt = flow().await?;
    // 强校验 D2：activate 与 publish 同闸——直热装载历史版本不经 publish 校验，
    // 必须在此过闸否则历史 lenient+required 版本可经版本管理回切绕过。
    let ver_xml = rt
        .def_svc
        .get_version(&key, version)
        .await
        .map_err(def_err)?
        .ok_or_else(|| FlowError::not_found(format!("版本不存在: {key}@{version}")))?
        .bpmn_xml;
    ensure_publishable_xml(&ver_xml)?;

    rt.def_svc
        .activate_version(&key, version)
        .await
        .map_err(def_err)?;
    // U3：激活即热装载该版本到运行引擎（与 publish 一致），无需重启。
    let hot_loaded = hot_load_version(&rt, &key, version).await;
    // R4.2：跨节点失效广播（activate 切 active 指针，其余副本须经此感知）。
    crate::def_invalidate::notify_invalidate("definition", "upsert", &key, Some(version)).await;
    Ok(Json(ApiResp::ok(json!({
        "key": key,
        "activeVersion": version,
        "hotLoaded": hot_loaded,
        "note": if hot_loaded { "已设为当前版本并热装载，立即生效" } else { "已设为当前版本；热装载失败，重启后生效" },
    }))))
}

/// 设计器：删除某历史版本（不能删当前生效版本；R4.1 起也不能删在跑实例 pin 的版本）。
/// `POST /definitions/versions/delete`（body: {key, version}）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/definitions/versions/delete",
    tag = "定义",
    summary = "删除历史版本（不能删当前生效版本）",
    request_body(content = DefinitionVersionReq, description = "{key, version}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn delete_definition_version(
    Json(req): Json<DefinitionVersionReq>,
) -> Result<Json<ApiResp<Value>>> {
    let (key, version) = (req.key.clone(), req.version);
    // 006：删除历史版本按角色/命名空间守卫。
    ensure_write_access(&key, "删除流程定义版本")?;
    let rt = flow().await?;
    // R4.1 引用护栏：在跑实例 pin 该版本即拒——删了会让实例推进 DefinitionNotFound 卡死
    // （对齐 FORM_KEY_REFERENCED 模式）。
    let running =
        crate::biz_link::count_running_by_def_version(&key, version)
            .await
            .map_err(msg_err)?;
    if running > 0 {
        return Err(FlowError::bad_request(format!(
            "DEF_VERSION_REFERENCED: 版本 {key}@v{version} 被 {running} 个在跑实例引用，须先推进/迁移终态后再删"
        )));
    }
    rt.def_svc
        .delete_version(&key, version)
        .await
        .map_err(def_err)?;
    Ok(Json(ApiResp::ok(
        json!({ "key": key, "deletedVersion": version }),
    )))
}

// ————————————————————— 实例 —————————————————————

/// 单据引用（F1）：表单产出的业务单据坐标，发起时随实例关联落库。
#[derive(Deserialize, Clone, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BizLinkReq {
    biz_table: String,
    biz_id: String,
    #[serde(default)]
    biz_key: Option<String>,
    #[serde(default)]
    role: Option<String>,
}

/// 启动实例请求（F1 通用化）。
///
/// `variables` 携带任意业务/决策变量对象；`businessKey`/`orgId` 显式入参；
/// 可选 `bizLink` 发起即绑单据。
/// 2026-09-03 R2（014）：旧字段 `applicant/amount/approvers` 兼容垫片与
/// `CR-{applicant}` businessKey 兜底**已下线**——盘点确认仓内零调用方（task-form
/// 走 variables + 显式 businessKey；tests 走引擎 API；demo 自有 StartReq 不经本端点）。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct StartReq {
    #[serde(default)]
    definition_key: Option<String>,
    #[serde(default)]
    business_key: Option<String>,
    #[serde(default)]
    org_id: Option<String>,
    /// 路由维度上下文（RD3）：`dim_key → dim_value`，各挂载点按 cmx:dimKey 取对应维度值路由。
    /// 缺省空；只传 orgId 等价 `{"org": orgId}`（引擎在实例构造时补投影）。
    #[serde(default)]
    dimensions: std::collections::BTreeMap<String, String>,
    /// 通用变量对象（首选）。
    #[serde(default)]
    variables: Value,
    /// 发起即绑业务单据（可选）。
    #[serde(default)]
    biz_link: Option<BizLinkReq>,
}

impl StartReq {
    /// 归一变量：`variables` 对象直接采用（014 垫片下线后无旧字段拼装路径）。
    fn resolve_variables(&self) -> Variables {
        Variables::from_json(self.variables.clone())
    }
}

/// 启动一个流程实例。
#[utoipa::path(
    post,
    path = "/api/flow/v1/instances/start",
    tag = "实例",
    summary = "起实例（definitionKey 必传；可带 bizLink 绑单据）",
    request_body(content = StartReq, description = "{definitionKey, businessKey?, orgId?, dimensions?, variables?, bizLink?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn start_instance(
    Json(req): Json<StartReq>,
) -> Result<Json<ApiResp<Value>>> {
    // 强校验 D1：definitionKey 结构必传——trim 判空一并拦截，不再静默回落 demo 流程
    // credit_approval；拒绝语义为 BadRequest → HTTP 400。放运行时初始化（flow()）
    // 之前，DB 不可达也不影响结构校验先行。
    let def_key = req
        .definition_key
        .clone()
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
        .ok_or_else(|| {
            FlowError::bad_request("缺少 definitionKey（不再回落 demo 流程 credit_approval）")
        })?;
    // 004/003-3 委托令牌 fail-close：发起以委托人身份留痕，坏令牌拒绝（不静默降级）。
    ensure_delegation_valid()?;
    // 003 定义白名单：结构化 key 声明了 allowedDefinitionKeys 时 definitionKey 必须命中。
    ensure_definition_allowed(&def_key)?;
    let rt = flow().await?;

    let mut vars = req.resolve_variables();
    // T0：initiator 缺失时从认证上下文兜底注入——「我发起的」过滤、撤销/取回护栏均按
    // variables.initiator 判定，存量 UI 发起不带它会导致列表失联与授权误判。
    let has_initiator = vars
        .get("initiator")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty());
    if !has_initiator
        && let Some(user) = crate::tenant::current_user()
    {
        vars.set("initiator", json!(user));
    }
    // businessKey 只认显式入参（014 垫片下线，CR-{applicant} 兜底已删）。
    let biz_key = req.business_key.clone();

    // 变量历史：发起初值（vars 随即被 start 消费，先留一份 JSON）。
    let init_vars_json = vars.to_json();
    let result = rt
        .engine
        .start_process_ctx(cmx_flow_engine::StartContext {
            definition_key: def_key,
            variables: vars,
            business_key: biz_key.clone(),
            org_id: req.org_id.clone(),
            dimensions: req.dimensions.clone(),
            // 005：结构化 key 声明的调用方系统落实例归属列；legacy key（None）不过滤。
            system_id: crate::tenant::current_system(),
            parent_instance_id: None,
            parent_token_id: None,
            parent_node_bpmn_id: None,
        })
        .await
        .map_err(engine_err)?;

    // 变量历史：发起初值全部记为新增（old 空；by=发起人；source=start）。失败非致命。
    {
        let by = init_vars_json
            .get("initiator")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(crate::tenant::current_display_user);
        let vh = diff_var_changes(
            &result.instance_id,
            &init_vars_json,
            &Variables::from_json(json!({})),
            "start",
            None,
            by.as_deref(),
        );
        record_var_history(&rt, &vh).await;
    }

    // F1：若带 bizLink，回写单据↔实例关联；失败即取消实例（无孤儿），对客户端表现为发起失败。
    if let Some(link) = &req.biz_link
        && let Err(e) = crate::biz_link::link_biz_to_instance(
            &rt,
            &result.instance_id,
            &link.biz_table,
            &link.biz_id,
            link.biz_key.clone().or_else(|| biz_key.clone()),
            link.role.clone(),
        )
        .await
        {
            // 补偿：取消刚起的实例，避免孤儿实例（009-1：补偿失败必告警——孤儿实例 +
            // 客户端收到「发起成功」假象是最难排查的形态，计数 + error 日志留追查入口）。
            if let Err(ce) = rt
                .engine
                .cancel_process(&result.instance_id, Some("绑定业务单据失败自动回滚".into()))
                .await
            {
                SIDE_EFFECT_ERRORS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tracing::error!(
                    instance = %result.instance_id,
                    link_error = %e,
                    cancel_error = %ce,
                    "bizLink 绑定失败后的补偿取消也失败——存在孤儿实例，须人工处置"
                );
            }
        return Err(msg_err(format!("绑定业务单据失败，已取消实例: {e}")));
    }

    // 出站 webhook：实例已发起 + 每个初始待办任务已创建。
    // P0：auto_pass（空策略/自审）合成的 created+completed 事件与 APPROVE_AUTO 意见补写、
    // 发起段可能的作废任务（罕见：起始段即收口的域）事件。
    emit_instance_event(&rt, FlowEventKind::InstanceStarted, &result.instance_id).await;
    emit_task_events(&rt, FlowEventKind::TaskCreated, &result).await;
    emit_auto_pass(&rt, &result).await;
    emit_task_canceled(&rt, &result).await;

    load_view(&rt, &result.instance_id).await
}

/// 实例 id 定位请求（detail/children/variables/biz/comments/activities/suspend/resume 等
/// 单实例端点共用）。
#[derive(Deserialize, utoipa::ToSchema)]
pub struct InstanceIdReq {
    /// 实例 id。
    id: String,
}

/// POST /instances/detail —— 单实例详情（含轨迹快照）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/instances/detail",
    tag = "实例",
    summary = "实例详情/轨迹",
    request_body(content = InstanceIdReq, description = "{id}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn get_instance(
    Json(req): Json<InstanceIdReq>,
) -> Result<Json<ApiResp<Value>>> {
    let id = req.id.clone();
    let rt = flow().await?;
    // 004 BOLA：用户身份须为实例参与方（系统 key / off / 运维角色豁免）。
    ensure_instance_participant(&rt, &id).await?;
    let snap = rt
        .engine
        .store()
        .load_snapshot(&id)
        .await
        .map_err(|_| msg_err(format!("实例不存在: {id}")))?;
    Ok(Json(ApiResp::ok(instance_view(&snap))))
}

/// POST /instances/children —— 列某实例的子实例（M5.1 子流程）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/instances/children",
    tag = "实例",
    summary = "子实例列表（M5.1）",
    request_body(content = InstanceIdReq, description = "{id}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn get_children(
    Json(req): Json<InstanceIdReq>,
) -> Result<Json<ApiResp<Value>>> {
    let id = req.id.clone();
    let rt = flow().await?;
    // 004 BOLA：主实例参与方才可见其子实例清单。
    ensure_instance_participant(&rt, &id).await?;
    let children = rt
        .engine
        .store()
        .find_child_instances(&id)
        .await
        .map_err(|e| msg_err(format!("查询子实例失败: {e}")))?;
    let mut items = Vec::new();
    for c in &children {
        if let Ok(snap) = rt.engine.store().load_snapshot(&c.id).await {
            items.push(instance_view(&snap));
        }
    }
    Ok(Json(ApiResp::ok(json!({ "children": items }))))
}

/// 取消实例请求。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CancelReq {
    /// 实例 id。
    id: String,
    /// 取消原因（可空）。
    #[serde(default)]
    reason: Option<String>,
}

/// 撤单 / 取消一个流程实例（M3）。
///
/// T0b 授权：有用户身份时须为发起人（variables.initiator，服务端判定）；无身份放行——
/// 覆盖两类合法通道：宿主未挂 auth 中间件（平台内嵌形态，平台 mw_auth 兜底）与纯服务调用
/// （X-API-Key 无委托令牌，运维/业务后端代理）。initiator 缺失的老数据放行 + warn。
#[utoipa::path(
    post,
    path = "/api/flow/v1/instances/cancel",
    tag = "实例",
    summary = "撤单/取消（发起人方可）",
    request_body(content = CancelReq, description = "{id, reason?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn cancel_instance(
    Json(req): Json<CancelReq>,
) -> Result<Json<ApiResp<Value>>> {
    let id = req.id.clone();
    // 004：取消以发起人身份判权，坏委托令牌拒绝。
    ensure_delegation_valid()?;
    let rt = flow().await?;
    if let Some(user) = crate::tenant::current_user() {
        let initiator = instance_initiator(&rt, &id).await?;
        match initiator {
            Some(init) if init != user => {
                return Err(crate::resp::biz_err("无权取消该实例（非发起人）"));
            }
            Some(_) => {}
            None => {
                tracing::warn!(instance = %id, "实例缺少 initiator 变量，取消操作放行（老数据）");
            }
        }
    }
    let exec = rt
        .engine
        .cancel_process(&id, req.reason)
        .await
        .map_err(engine_err)?;
    // 出站 webhook：实例已终止（撤单/取消）+ P0 作废任务（admin）事件。
    emit_instance_event(&rt, FlowEventKind::InstanceTerminated, &id).await;
    emit_task_canceled(&rt, &exec).await;
    load_view(&rt, &id).await
}

/// 撤回 / 取回（④）请求体。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct WithdrawReq {
    /// 实例 id。
    id: String,
    /// 取回发起人（须为流程发起人）。
    user: String,
    #[serde(default)]
    reason: Option<String>,
}

/// 撤回 / 取回一个流程实例（④）——发起人在下游未处理时拉回发起处，可改后重交。
///
/// T0b 授权：以服务端身份为准（`current_user`==`variables.initiator`），body.user 仅作
/// 留痕回退——其来自前端 localStorage，与 JWT sub 可能不同源，不能作为鉴权依据。
/// auth 中间件已生效却拿不到用户身份（纯服务调用/委托令牌验签失败）→ 拒绝（取回是敏感动作）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/instances/withdraw",
    tag = "实例",
    summary = "撤回/取回（发起人拉回发起处重交）",
    request_body(content = WithdrawReq, description = "{id, user, reason?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn withdraw_instance(
    Json(req): Json<WithdrawReq>,
) -> Result<Json<ApiResp<Value>>> {
    let id = req.id.clone();
    ensure_delegation_valid()?;
    let rt = flow().await?;
    let user = match crate::tenant::current_user() {
        Some(user) => {
            let initiator = instance_initiator(&rt, &id).await?;
            if let Some(init) = initiator
                && init != user
            {
                return Err(crate::resp::biz_err("无权取回该实例（非发起人）"));
            }
            user
        }
        None => {
            if crate::auth::auth_middleware_active() {
                return Err(crate::resp::biz_err(
                    "缺少用户身份，不能取回实例（需登录态或有效委托令牌）",
                ));
            }
            // 宿主未挂 auth（内嵌形态）：维持旧口径，以 body.user 为准。
            req.user.clone()
        }
    };
    let result = rt
        .engine
        .withdraw_process(&id, &user, req.reason.as_deref())
        .await
        .map_err(engine_err)?;
    // 取回落点的新任务归发起人 → 发一条 task.reassigned 事件（供待办刷新）。
    emit_task_events(&rt, FlowEventKind::TaskReassigned, &result).await;
    // P0：被撤回作废的任务（withdraw）事件 + 回派任务 assigned。
    emit_task_canceled(&rt, &result).await;
    load_view(&rt, &id).await
}

/// 是否可撤回查询（④）请求体。
#[derive(Deserialize, utoipa::ToSchema)]
pub struct WithdrawableReq {
    /// 实例 id。
    id: String,
    /// 发起人 user_id。
    user: String,
}

/// POST /instances/withdrawable —— 查一个实例是否可被某用户撤回（④，只读），
/// 供前端「取回」按钮点亮/置灰 + 原因提示。
#[utoipa::path(
    post,
    path = "/api/flow/v1/instances/withdrawable",
    tag = "实例",
    summary = "是否可撤回查询（取回按钮点亮/置灰）",
    request_body(content = WithdrawableReq, description = "{id, user}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn get_withdrawable(
    Json(q): Json<WithdrawableReq>,
) -> Result<Json<ApiResp<Value>>> {
    let id = q.id.clone();
    // S-12：user 走 effective_query_user（原「传谁查谁」可枚举他人实例可撤回状态）。
    let user = effective_query_user(Some(q.user.as_str()))?.unwrap_or_default();
    let rt = flow().await?;
    let (ok, reason) = rt
        .engine
        .can_withdraw(&id, &user)
        .await
        .map_err(engine_err)?;
    Ok(Json(ApiResp::ok(json!({ "withdrawable": ok, "reason": reason }))))
}

// ————————————————————— F1：变量 / 单据关联 —————————————————————

/// POST /instances/variables —— 只读取实例变量（表单办理态拉流程上下文用）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/instances/variables",
    tag = "实例",
    summary = "读实例变量（办理态拉流程上下文）",
    request_body(content = InstanceIdReq, description = "{id}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn get_instance_variables(
    Json(req): Json<InstanceIdReq>,
) -> Result<Json<ApiResp<Value>>> {
    let id = req.id.clone();
    let rt = flow().await?;
    // 004 BOLA：variables 是业务系统塞入的任意业务数据，参与方过滤最敏感。
    ensure_instance_participant(&rt, &id).await?;
    let snap = rt
        .engine
        .store()
        .load_snapshot(&id)
        .await
        .map_err(|e| msg_err(format!("载入实例失败: {e}")))?;
    Ok(Json(ApiResp::ok(snap.instance.variables.to_json())))
}

/// 变量变更历史请求。
#[derive(Deserialize, utoipa::ToSchema)]
pub struct VarHistoryReq {
    /// 实例 id。
    id: String,
    /// 返回上限（缺省 500，硬上限 5000）。
    #[serde(default)]
    limit: Option<usize>,
}

/// POST /instances/variables/history —— 变量变更历史（时间正序）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/instances/variables/history",
    tag = "实例",
    summary = "变量变更历史（时间正序）",
    request_body(content = VarHistoryReq, description = "{id, limit?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn get_instance_var_history(
    Json(q): Json<VarHistoryReq>,
) -> Result<Json<ApiResp<Value>>> {
    let id = q.id.clone();
    let rt = flow().await?;
    // 004 BOLA：变量变更历史随实例参与方过滤。
    ensure_instance_participant(&rt, &id).await?;
    let limit = q.limit.unwrap_or(500).min(5000);
    let entries = rt
        .var_history_store
        .list_by_instance(&id, limit)
        .await
        .map_err(msg_err)?;
    let items: Vec<Value> = entries
        .into_iter()
        .map(|e| {
            json!({
                "varName": e.var_name,
                "oldValue": e.old_value,
                "newValue": e.new_value,
                "source": e.source,
                "nodeBpmnId": e.node_bpmn_id,
                "changedBy": e.changed_by,
                "changedAt": e.changed_at,
            })
        })
        .collect();
    Ok(Json(ApiResp::ok(
        json!({ "instanceId": id, "total": items.len(), "history": items }),
    )))
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct SweepReq {
    #[serde(default)]
    days: Option<i64>,
}

/// POST /admin/var-history/sweep —— TTL 归档：删除 days 天前的变量历史（默认 90 天）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/admin/var-history/sweep",
    tag = "实例",
    summary = "变量历史 TTL 归档清理（运维）",
    request_body(content = SweepReq, description = "{days?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn sweep_var_history(Json(req): Json<SweepReq>) -> Result<Json<ApiResp<Value>>> {
    let rt = flow().await?;
    let days = req.days.unwrap_or(90);
    let deleted = rt
        .var_history_store
        .sweep_older_than_days(days)
        .await
        .map_err(msg_err)?;
    Ok(Json(ApiResp::ok(json!({ "days": days, "deleted": deleted }))))
}

// ───────────────────── 身份 / 维度回连端点（⑤ + RD5 服务端） ─────────────────────
//
// 独立部署的 flow-server（无 IAM 库访问）经 HttpAssigneeResolver / HttpDimensionResolver 回连一个
// **有 IAM 访问的提供方**做身份/维度解析。本组端点就是那个提供方：本 flow-server（连着 IAM 库）把
// 既有 PgIamAssigneeResolver / PgSubflowRouter.ancestors 的解析能力经 HTTP 暴露，契约与两个 Http*
// 客户端逐字节对齐（POST /identity/resolve → {userIds}；GET /dimensions/ancestors → {ancestors}）。
// 平台若要 `/api/iam/flow-identity/*` 前缀，反代到这两个端点即可（同一契约）。

#[derive(Deserialize, utoipa::ToSchema)]
pub struct IdentityResolveReq {
    /// 候选类型（USER/ROLE/POSITION/ORG/ORG_LEADER/INITIATOR/INITIATOR_LEADER）。
    kind: String,
    /// 候选值（user_id / role code / position code / org id；关系型可空）。
    #[serde(default)]
    value: String,
    /// 解析上下文：发起人（orgLeader/initiator 类关系型解析用）。
    #[serde(default)]
    initiator: Option<String>,
    #[serde(default, rename = "orgId")]
    org_id: Option<String>,
}

/// POST /identity/resolve —— 回连身份解析（镜像 AssigneeResolver）。{kind,value,ctx} → {userIds}。
/// **返回裸 JSON**（`{userIds:[..]}`，无 {code,msg,data} 信封）——契约对齐 HttpAssigneeResolver 期望的
/// 外部身份服务响应体，故不能用 ApiResp 包裹。
#[utoipa::path(
    post,
    path = "/api/flow/v1/identity/resolve",
    tag = "子流程路由",
    summary = "身份解析（②→user/group→user 展开）",
    request_body(content = IdentityResolveReq, description = "{kind, value?, initiator?, orgId?…}"),
    responses(
        (status = 200, description = "裸 JSON 祖先链（HttpDimensionResolver 契约）", body = Value),
    )
)]
pub async fn resolve_identity(Json(req): Json<IdentityResolveReq>) -> Result<Json<Value>> {
    let _rt = flow().await?;
    let kind: CandidateKind = serde_json::from_value(json!(req.kind))
        .map_err(|_| crate::resp::biz_err(format!("未知候选类型: {}", req.kind)))?;
    let candidate = CandidateRef {
        kind,
        value: req.value.clone(),
    };
    let ctx = ResolveContext {
        initiator: req.initiator.clone(),
        org_id: req.org_id.clone(),
    };
    let resolver = PgIamAssigneeResolver::new(current_iam_db_id());
    let user_ids = resolver
        .resolve_with(&candidate, &ctx)
        .await
        .map_err(|e| msg_err(format!("身份解析失败: {e}")))?;
    Ok(Json(json!({ "userIds": user_ids })))
}

#[derive(Deserialize, utoipa::ToSchema)]
pub struct DimAncestorsQuery {
    /// 路由维度 key（缺省 org）。
    #[serde(rename = "dimKey", default)]
    dim_key: Option<String>,
    /// 维度取值（如组织 id）。
    #[serde(rename = "dimValue", default)]
    dim_value: String,
}

/// POST /dimensions/ancestors（body: {dimKey?, dimValue}）—— 回连维度层级（RD5）。
/// 返回祖先链（由近及远）。**返回裸 JSON**（`{ancestors:[..]}`，无信封）——契约对齐
/// HttpDimensionResolver 期望。
#[utoipa::path(
    post,
    path = "/api/flow/v1/dimensions/ancestors",
    tag = "子流程路由",
    summary = "维度层级祖先链（裸 JSON，HttpDimensionResolver 契约）",
    request_body(content = DimAncestorsQuery, description = "{dimKey?, dimValue}"),
    responses(
        (status = 200, description = "裸 JSON 祖先链（HttpDimensionResolver 契约）", body = Value),
    )
)]
pub async fn get_dimension_ancestors(Json(q): Json<DimAncestorsQuery>) -> Result<Json<Value>> {
    let rt = flow().await?;
    let dim_key = q.dim_key.clone().unwrap_or_else(|| "org".to_string());
    let mut router = PgSubflowRouter::new(current_iam_db_id());
    for d in rt.dimension_specs.iter() {
        router.register_dim(d.dim_key.clone(), d.spec.clone());
    }
    let anc = router
        .ancestors(&dim_key, &q.dim_value)
        .await
        .map_err(|e| msg_err(format!("维度祖先解析失败: {e}")))?;
    Ok(Json(json!({ "ancestors": anc })))
}

/// 正向：实例 → 绑的业务单据。
/// POST /instances/biz —— 实例绑定的单据坐标列表。
#[utoipa::path(
    post,
    path = "/api/flow/v1/instances/biz",
    tag = "实例",
    summary = "实例绑定的单据坐标",
    request_body(content = InstanceIdReq, description = "{id}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn get_instance_biz(
    Json(req): Json<InstanceIdReq>,
) -> Result<Json<ApiResp<Value>>> {
    let id = req.id.clone();
    let rt = flow().await?;
    ensure_instance_participant(&rt, &id).await?;
    let links = crate::biz_link::biz_of_instance(&id).await.map_err(msg_err)?;
    Ok(Json(ApiResp::ok(json!({ "links": links }))))
}

/// 单据坐标请求（单据 → 实例列表）。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct BizInstancesReq {
    /// 业务表名（如 cv_mdm_apply）。
    biz_table: String,
    /// 业务行 id。
    biz_id: String,
}

/// POST /biz/instances —— 反向：业务单据 → 关联的流程实例（业务列表页显示「审批中」用）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/biz/instances",
    tag = "实例",
    summary = "业务单据 → 关联实例（业务列表页显示审批中）",
    request_body(content = BizInstancesReq, description = "{bizTable, bizId}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn get_biz_instances(
    Json(req): Json<BizInstancesReq>,
) -> Result<Json<ApiResp<Value>>> {
    let (biz_table, biz_id) = (req.biz_table.clone(), req.biz_id.clone());
    // S-12：按任意 table/id 探测实例——用户身份挂参与方过滤（key/off 维持 M2M 路由语义）。
    let _rt = flow().await?;
    let mut instances = crate::biz_link::instances_of_biz(&biz_table, &biz_id)
        .await
        .map_err(msg_err)?;
    if let Some(user) = crate::tenant::current_user()
        && !is_flow_admin()
    {
        let mut filtered = Vec::with_capacity(instances.len());
        for inst in instances.iter() {
            let iid = inst.get("instanceId").and_then(|v| v.as_str()).unwrap_or_default();
            if crate::biz_link::user_participates(iid, &user).await.unwrap_or(false) {
                filtered.push(inst.clone());
            }
        }
        instances = filtered;
    }
    Ok(Json(ApiResp::ok(json!({ "instances": instances }))))
}

/// POST /instances/comments —— F3：某实例的审批意见历史（表单审批区展示）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/instances/comments",
    tag = "实例",
    summary = "审批意见历史（表单审批区）",
    request_body(content = InstanceIdReq, description = "{id}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn get_instance_comments(
    Json(req): Json<InstanceIdReq>,
) -> Result<Json<ApiResp<Value>>> {
    let id = req.id.clone();
    let rt = flow().await?;
    // 004 BOLA：审批意见是参与方可见的审计数据。
    ensure_instance_participant(&rt, &id).await?;
    let comments = crate::biz_link::comments_of_instance(&id)
        .await
        .map_err(msg_err)?;
    Ok(Json(ApiResp::ok(json!({ "comments": comments }))))
}

// ————————————————————— F4：表单注册表 + 发起态 —————————————————————

/// POST /forms/query —— 列全部表单绑定（设计器选 formKey、待办中心解析用，无参）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/forms/query",
    tag = "表单",
    summary = "表单绑定列表（设计器选 formKey）",
    request_body(content = Value, description = "无请求体（可省略 body）"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn list_form_bindings(
) -> Result<Json<ApiResp<Value>>> {
    let _rt = flow().await?;
    let items = crate::biz_link::list_form_bindings().await.map_err(msg_err)?;
    Ok(Json(ApiResp::ok(json!({ "bindings": items }))))
}

/// 表单 key 定位请求。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct FormKeyReq {
    /// 表单 key。
    form_key: String,
}

/// POST /forms/detail —— 取单条表单绑定（待办打开表单时解析 formKey → 页坐标）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/forms/detail",
    tag = "表单",
    summary = "取单条表单绑定（formKey → 页坐标）",
    request_body(content = FormKeyReq, description = "{formKey}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn get_form_binding(
    Json(req): Json<FormKeyReq>,
) -> Result<Json<ApiResp<Value>>> {
    let _rt = flow().await?;
    let b = crate::biz_link::get_form_binding(&req.form_key)
        .await
        .map_err(msg_err)?;
    Ok(Json(ApiResp::ok(b.unwrap_or(Value::Null))))
}

/// upsert 表单绑定请求（管理面/设计器保存用）。字段与 cmx_flow_form_binding 行一一对应。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct FormBindingReq {
    /// 表单 key（userTask formKey 引用）。
    form_key: String,
    /// 绑定类型：workspace（门户节点）/ html（设计器页）/ native（原生页）。
    #[serde(default = "default_native")]
    kind: String,
    #[serde(default)]
    native_page: Option<String>,
    #[serde(default)]
    native_view: Option<String>,
    #[serde(default)]
    html_page: Option<String>,
    #[serde(default)]
    biz_table: Option<String>,
    #[serde(default)]
    domain: Option<String>,
    #[serde(default)]
    application: Option<String>,
    #[serde(default)]
    module: Option<String>,
    #[serde(default)]
    file: Option<String>,
    #[serde(default)]
    pk_field: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    workspace_node: Option<String>,
    /// property 区审批控制台归属：platform（默认）/ none（表单自带审批操作，不挂平台控制台）。
    #[serde(default)]
    console: Option<String>,
}
fn default_native() -> String {
    "native".to_string()
}

/// POST /forms/save —— upsert 一条表单绑定（body: FormBindingReq）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/forms/save",
    tag = "表单",
    summary = "upsert 表单绑定（写闸 + kind 校验）",
    request_body(content = FormBindingReq, description = "{formKey, kind, nativePage?, nativeView?, htmlPage?, bizTable?, workspaceNode?, console?…}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn save_form_binding(
    Json(req): Json<FormBindingReq>,
) -> Result<Json<ApiResp<Value>>> {
    // 006：表单绑定注册/覆盖是写操作——撞名即静默互覆，须门槛 + 命名空间守卫。
    ensure_write_access(&req.form_key, "保存表单绑定")?;
    // kind 枚举校验：非法值在消费端被 `b.kind || 'native'` 兜底掩盖，写入层直接拒绝。
    if !matches!(req.kind.as_str(), "workspace" | "html" | "native") {
        return Err(msg_err(format!(
            "kind 非法: {}（仅 workspace/html/native）",
            req.kind
        )));
    }
    let form_key = req.form_key.clone();
    crate::biz_link::upsert_form_binding(crate::biz_link::FormBinding {
        form_key: req.form_key,
        kind: req.kind,
        native_page: req.native_page,
        native_view: req.native_view,
        html_page: req.html_page,
        biz_table: req.biz_table,
        domain: req.domain,
        application: req.application,
        module: req.module,
        file: req.file,
        pk_field: req.pk_field,
        title: req.title,
        workspace_node: req.workspace_node,
        console: req.console,
    })
    .await
    .map_err(msg_err)?;
    Ok(Json(ApiResp::ok(json!({ "formKey": form_key }))))
}

/// 删除表单绑定请求。幂等：不存在也返回成功（deleted=0）。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DeleteFormBindingReq {
    /// 表单 key。
    form_key: String,
}

#[utoipa::path(
    post,
    path = "/api/flow/v1/forms/delete",
    tag = "表单",
    summary = "删除表单绑定（被定义引用则拒绝）",
    request_body(content = DeleteFormBindingReq, description = "{formKey}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn delete_form_binding(
    Json(req): Json<DeleteFormBindingReq>,
) -> Result<Json<ApiResp<Value>>> {
    // 006：删除绑定是写操作（引用检查需要读定义快照，见下）。
    ensure_write_access(&req.form_key, "删除表单绑定")?;
    // 006 form_key 护栏：删除前查运行态定义引用——被任何已装载定义的 userTask/formKey
    // 引用即拒绝（否则待办打开错表单/找不到表单），须先改定义再删绑定。
    {
        let rt = flow().await?;
        let defs = rt.definitions.read().await;
        // formKey 引用源 = 流程定义 IR 的 userTask.form_key（表单是定义级配置）。
        let referencing: Vec<String> = defs
            .iter()
            .filter(|d| {
                d.nodes.iter().any(|n| matches!(
                    &n.kind,
                    cmx_flow_model::NodeKind::UserTask(ut)
                        if ut.form_key.as_deref() == Some(req.form_key.as_str())
                ))
            })
            .map(|d| d.key.clone())
            .collect();
        if !referencing.is_empty() {
            return Err(FlowError::bad_request(format!(
                "FORM_KEY_REFERENCED: 表单 {} 仍被流程定义引用: {}；请先解除定义中的表单绑定",
                req.form_key,
                referencing.join(", ")
            )));
        }
    }
    let deleted = crate::biz_link::delete_form_binding(&req.form_key)
        .await
        .map_err(msg_err)?;
    Ok(Json(ApiResp::ok(json!({ "formKey": req.form_key, "deleted": deleted }))))
}

/// POST /startable —— 可发起流程列表（发起态）：引擎已装载定义 + 其 startFormKey（无参）。
/// R4.1：发起走 active 语义——只列各 key 的 active 版本。
#[utoipa::path(
    post,
    path = "/api/flow/v1/startable",
    tag = "表单",
    summary = "可发起流程列表（含 startFormKey）",
    request_body(content = Value, description = "无请求体（可省略 body）"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn list_startable_definitions(
) -> Result<Json<ApiResp<Value>>> {
    let rt = flow().await?;
    let defs = rt.engine.active_definitions();
    let items: Vec<Value> = defs
        .iter()
        .map(|d| {
            json!({
                "key": d.key,
                "name": d.name,
                "startFormKey": d.start_form_key,
            })
        })
        .collect();
    Ok(Json(ApiResp::ok(json!({ "definitions": items }))))
}

// ————————————————————— 任务 —————————————————————

/// 办结任务请求。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CompleteReq {
    /// 任务 id。
    task_id: String,
    /// 宿主实例 id。
    instance_id: String,
    /// 通用变量对象（F1 首选）：办结时 merge 进实例变量，驱动后续网关。
    #[serde(default)]
    variables: Value,
    /// 向后兼容：单独传 decision 时并入 variables.lastDecision。
    #[serde(default)]
    decision: Option<String>,
    /// 审批意见（F3）：非空则随办结落意见留痕表 + 并入变量 comment。
    #[serde(default)]
    comment: Option<String>,
    /// 办理人（谁办结的）：落审计留痕 `comment.user_id`。委托令牌模式下由平台注入登录用户；
    /// 独立直连时由调用方传入。留空则留痕 user_id 为空（历史行为）。
    #[serde(default)]
    operator: Option<String>,
}

/// 办结一个任务。
///
/// T0：`operator` 留空时兜底取认证用户（`tenant::current_user()`），审批留痕不缺办理人。
/// T0b 授权：有用户身份时须为该任务的 assignee 或候选（物化候选表）；auth 中间件已生效却
/// 拿不到身份（纯服务调用/委托令牌验签失败）→ 拒绝——审批动作不允许无身份代办。
/// 宿主未挂 auth（平台内嵌形态）→ 放行（平台 mw_auth 兜底，现状兼容）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/tasks/complete",
    tag = "待办",
    summary = "办结任务（变量合并 + 意见留痕 + 事件）",
    request_body(content = CompleteReq, description = "{taskId, instanceId, variables?, decision?, comment?, operator?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn complete_task(
    Json(req): Json<CompleteReq>,
) -> Result<Json<ApiResp<Value>>> {
    let task_id = req.task_id.clone();
    // 004：坏委托令牌拒绝办结（办结留痕带办理人身份）；自报 operator 与服务端身份不一致拒绝。
    ensure_delegation_valid()?;
    if let Some(op) = req.operator.as_deref().filter(|s| !s.trim().is_empty()) {
        require_actor_matches(op, "办结（operator 自报）")?;
    }
    let rt = flow().await?;
    match crate::tenant::current_user() {
        Some(user) => {
            let assignee = crate::biz_link::task_assignee(&rt, &req.instance_id, &task_id).await;
            // T0b 授权：assignee 可能存 user_id（物化派单）或 username（定义按名派单，如 s5_voucher→"admin"），
            // 故与「当前用户 id」及「展示名 username」双比对；再退候选表（物化 resolved_user_id）。
            let display = crate::tenant::current_display_user();
            let allowed = assignee.as_deref() == Some(user.as_str())
                || matches!((assignee.as_deref(), display.as_deref()), (Some(a), Some(d)) if a == d)
                || crate::biz_link::task_has_candidate(&rt, &task_id, &user).await;
            if !allowed {
                return Err(crate::resp::biz_err(
                    "无权办理该任务：既非办理人也非候选",
                ));
            }
        }
        None => {
            if crate::auth::auth_middleware_active() {
                return Err(crate::resp::biz_err(
                    "缺少用户身份，不能办理任务（需登录态或有效委托令牌）",
                ));
            }
        }
    }
    // 兜底用展示名（username 优先、id 兜底）——审批留痕是给人看的人名列。
    let operator = req.operator.clone().or_else(crate::tenant::current_display_user);
    let mut vars = Variables::from_json(req.variables.clone());
    if let Some(d) = &req.decision {
        vars.set("lastDecision", json!(d));
    }
    if let Some(c) = &req.comment {
        vars.set("comment", json!(c));
    }
    // 办结前取该任务的节点 bpmn_id（写意见留痕用），失败不阻断办结。
    let node_bpmn_id = crate::biz_link::task_node_bpmn_id(&rt, &req.instance_id, &task_id)
        .await
        .unwrap_or_default();
    // 变量历史：办结前取旧值（办理携带的变量 req.variables 相对旧值算变更）。
    let old_vars = rt
        .engine
        .store()
        .load_snapshot(&req.instance_id)
        .await
        .map(|s| s.instance.variables)
        .unwrap_or_else(|_| Variables::from_json(json!({})));
    let exec = rt
        .engine
        .complete_task(&req.instance_id, &task_id, vars)
        .await
        .map_err(engine_err)?;
    // 变量历史：办理携带的变量变更（不含 comment/decision 留痕，那走意见表）。
    let vh = diff_var_changes(
        &req.instance_id,
        &req.variables,
        &old_vars,
        "complete",
        if node_bpmn_id.is_empty() {
            None
        } else {
            Some(node_bpmn_id.as_str())
        },
        operator.as_deref(),
    );
    record_var_history(&rt, &vh).await;
    // F3：意见留痕（有意见/决策/办理人才记）。失败仅告警，不影响办结结果。
    // user_name/nick_name 为办理人姓名快照（写入时点定版，人员改名不影响历史展示）。
    if req.comment.is_some() || req.decision.is_some() || operator.is_some() {
        // 009-2：意见留痕失败不再 `let _ =` 吞错——审批历史缺意见是审计事故，warn + 计数留追查入口。
        if let Err(e) = crate::biz_link::insert_task_comment(
            &rt,
            &req.instance_id,
            &task_id,
            &node_bpmn_id,
            operator,
            crate::tenant::current_display_user(),
            crate::tenant::current_display_nickname(),
            req.decision.clone(),
            req.comment.clone(),
        )
        .await
        {
            SIDE_EFFECT_ERRORS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::warn!(instance = %req.instance_id, task = %task_id, error = %e, "意见留痕写入失败（办结结果不受影响，审批历史将缺本条意见）");
        }
    }
    // 生命周期事件（webhook + SSE 双发）：该任务已办结；若实例随之完成发 instance.completed，
    // 否则为新产生的待办发 task.created。
    {
        // 借快照补 definitionKey（001 前置修复：TaskCompleted 此前不带，订阅过滤前提不成立）
        // 并筛出新待办（009-3 修复：快照 tasks 含已办结历史行，只对本轮**新开**任务 emit）。
        let snap = rt.engine.store().load_snapshot(&req.instance_id).await.ok();
        let def_key = snap.as_ref().map(|s| s.instance.definition_key.clone());
        let biz_key = snap.as_ref().and_then(|s| s.instance.business_key.clone());
        let system_id = snap.as_ref().and_then(|s| s.instance.system_id.clone());
        // P0：并发双击幂等成功（他人已真实办结）不重发 task.completed（防订阅方重复计数）。
        if !exec.idempotent_replay {
            publish_event(
                &rt,
                FlowEvent::new(FlowEventKind::TaskCompleted, &req.instance_id, now_rfc3339())
                    .definition_key(def_key.clone())
                    .business_key(biz_key.clone())
                    .system_id(system_id.clone())
                    .task(Some(task_id.clone()), Some(node_bpmn_id.clone())),
            )
            .await;
        }
        // P0：auto_pass 合成事件 + APPROVE_AUTO 意见；本段作废任务（或签收口连带等）事件。
        emit_auto_pass(&rt, &exec).await;
        emit_task_canceled(&rt, &exec).await;
        if let Some(snap) = snap {
            use cmx_flow_model::InstanceState;
            if snap.instance.state == InstanceState::Completed {
                emit_instance_event(&rt, FlowEventKind::InstanceCompleted, &req.instance_id).await;
            } else {
                // 新开的待办（办结推进后可能产生下一环节任务）。009-3：只 emit **未办结**且
                // 非刚办结本身的任务——历史已办结行随快照返回，旧代码会把它们误当"新建"重复 emit。
                let ts = now_rfc3339();
                let events = snap
                    .tasks
                    .iter()
                    .filter(|t| !t.completed && t.id != task_id)
                    .map(|t| {
                        FlowEvent::new(FlowEventKind::TaskCreated, &req.instance_id, ts.clone())
                            .definition_key(def_key.clone())
                            .business_key(biz_key.clone())
                            .system_id(system_id.clone())
                            .task(Some(t.id.clone()), Some(t.node_bpmn_id.clone()))
                            .assignee(t.assignee.clone())
                    })
                    .collect();
                publish_events(&rt, events).await;
            }
        }
    }
    load_view(&rt, &req.instance_id).await
}

/// 认领任务请求（M4.1）。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ClaimReq {
    /// 任务 id。
    task_id: String,
    /// 宿主实例 id。
    instance_id: String,
    /// 认领人 user_id（须与服务端身份一致）。
    user_id: String,
}

/// POST /tasks/claim —— 认领一个候选任务（M4.1）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/tasks/claim",
    tag = "待办",
    summary = "认领候选任务",
    request_body(content = ClaimReq, description = "{taskId, instanceId, userId}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn claim_task(
    Json(req): Json<ClaimReq>,
) -> Result<Json<ApiResp<Value>>> {
    let task_id = req.task_id.clone();
    // 004：认领人必须等于服务端身份（防替任意用户认领任意任务）；坏委托令牌拒绝。
    ensure_delegation_valid()?;
    require_actor_matches(&req.user_id, "认领")?;
    let rt = flow().await?;
    rt.engine
        .claim_task(&req.instance_id, &task_id, &req.user_id)
        .await
        .map_err(engine_err)?;
    // P0：task.assigned（任务监听器最小面）——落定办理人即发。
    emit_task_assigned(&rt, &req.instance_id, &task_id, &req.user_id).await;
    load_view(&rt, &req.instance_id).await
}

/// 转办/委派请求（M4.3，transfer 与 delegate 共用）。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct TransferReq {
    /// 任务 id。
    task_id: String,
    /// 宿主实例 id。
    instance_id: String,
    /// 转出人（须与服务端身份一致）。
    from_user: String,
    /// 转入人。
    to_user: String,
    /// 原因（可空）。
    #[serde(default)]
    reason: Option<String>,
}

/// POST /tasks/transfer —— 转办（M4.3）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/tasks/transfer",
    tag = "待办",
    summary = "转办",
    request_body(content = TransferReq, description = "{taskId, instanceId, fromUser, toUser, reason?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn transfer_task(
    Json(req): Json<TransferReq>,
) -> Result<Json<ApiResp<Value>>> {
    let task_id = req.task_id.clone();
    // 004：转办人必须等于服务端身份（转签台账 from_user 才可信）；坏委托令牌拒绝。
    ensure_delegation_valid()?;
    require_actor_matches(&req.from_user, "转办")?;
    let rt = flow().await?;
    rt.engine
        .transfer_task(
            &req.instance_id,
            &task_id,
            &req.from_user,
            &req.to_user,
            req.reason.as_deref(),
        )
        .await
        .map_err(engine_err)?;
    emit_reassigned(&rt, &req.instance_id, &task_id, &req.to_user).await;
    // P0：task.assigned（转办落定新办理人）。
    emit_task_assigned(&rt, &req.instance_id, &task_id, &req.to_user).await;
    load_view(&rt, &req.instance_id).await
}

/// 退回 / 驳回（P6）请求体。camelCase（对齐前端 instanceId 等）。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RejectReq {
    /// 任务 id。
    task_id: String,
    /// 宿主实例 id。
    instance_id: String,
    #[serde(default)]
    from_user: Option<String>,
    /// 退回目标节点 bpmn id（可空 = 回退到直接前驱用户任务）。
    #[serde(default)]
    target_bpmn_id: Option<String>,
    /// 驳回意见。
    #[serde(default)]
    reason: Option<String>,
    /// 附带变量（如驳回原因码），办结前 merge 进实例。
    #[serde(default)]
    variables: Value,
}

/// POST /tasks/reject —— 退回 / 驳回（P6）：把待办打回之前的节点重新办理。
#[utoipa::path(
    post,
    path = "/api/flow/v1/tasks/reject",
    tag = "待办",
    summary = "退回/驳回（可指定目标节点）",
    request_body(content = RejectReq, description = "{taskId, instanceId, fromUser?, targetBpmnId?, reason?, variables?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn reject_task(
    Json(req): Json<RejectReq>,
) -> Result<Json<ApiResp<Value>>> {
    let task_id = req.task_id.clone();
    // 004/S-11：退回人以服务端身份为准（自报不一致拒绝）；坏委托令牌拒绝。对齐
    // complete 的 T0b 口径：auth 中间件已生效却无用户身份（纯 key 调 JWT-only 部署）也拒绝；
    // from_user 缺省时兜底服务端身份并校验（原「不传即跳过校验」是绕过面）。
    ensure_delegation_valid()?;
    if crate::auth::auth_middleware_active() && crate::tenant::current_user().is_none() {
        return Err(FlowError::bad_request(
            "MISSING_USER_IDENTITY: 退回需要用户身份（auth 已生效但未解出用户）",
        ));
    }
    let effective_from = req
        .from_user
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(crate::tenant::current_display_user);
    if let Some(fu) = effective_from.as_deref() {
        require_actor_matches(fu, "退回")?;
    }
    let rt = flow().await?;
    let vars = Variables::from_json(req.variables.clone());
    // 退回前取节点 bpmn_id（意见留痕用），失败不阻断。
    let node_bpmn_id = crate::biz_link::task_node_bpmn_id(&rt, &req.instance_id, &task_id)
        .await
        .unwrap_or_default();
    let exec = rt
        .engine
        .reject_task(
            &req.instance_id,
            &task_id,
            req.from_user.as_deref().unwrap_or(""),
            req.target_bpmn_id.as_deref(),
            req.reason.as_deref(),
            vars,
        )
        .await
        .map_err(engine_err)?;
    // P0：域内一票否决连带作废的任务（reject_veto）事件透出。
    emit_task_canceled(&rt, &exec).await;
    // 意见留痕（与 complete 对称）：退回意见/办理人也进 cmx_flow_task_comment，
    // 否则审批历史缺退回环节（业务封装端点 return 的 reason 在此落库）。
    if req.reason.is_some() || req.from_user.is_some() {
        // 009-2：退回留痕失败不再吞错（同 complete_task 口径）。
        if let Err(e) = crate::biz_link::insert_task_comment(
            &rt,
            &req.instance_id,
            &task_id,
            &node_bpmn_id,
            req.from_user.clone(),
            crate::tenant::current_display_user(),
            crate::tenant::current_display_nickname(),
            Some("return".to_string()),
            req.reason.clone(),
        )
        .await
        {
            SIDE_EFFECT_ERRORS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::warn!(instance = %req.instance_id, task = %task_id, error = %e, "退回意见留痕写入失败（退回结果不受影响，审批历史将缺退回环节）");
        }
    }
    load_view(&rt, &req.instance_id).await
}

/// 退回可选目标查询请求（③）。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RejectTargetsReq {
    /// 任务 id。
    task_id: String,
    /// 宿主实例 id。
    instance_id: String,
}

/// POST /tasks/reject-targets —— 列举一个任务的全部合法退回目标（③，只读），
/// 供前端「退回到…」选择器。
#[utoipa::path(
    post,
    path = "/api/flow/v1/tasks/reject-targets",
    tag = "待办",
    summary = "合法退回目标列表（③ 退回到…选择器）",
    request_body(content = RejectTargetsReq, description = "{taskId, instanceId}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn get_reject_targets(
    Json(q): Json<RejectTargetsReq>,
) -> Result<Json<ApiResp<Value>>> {
    let task_id = q.task_id.clone();
    let rt = flow().await?;
    let info = rt
        .engine
        .reject_targets(&q.instance_id, &task_id)
        .await
        .map_err(engine_err)?;
    let targets: Vec<Value> = info
        .targets
        .iter()
        .map(|t| {
            json!({
                "bpmnId": t.bpmn_id,
                "name": t.name,
                "isDirectPredecessor": t.is_direct_predecessor,
                "distance": t.distance,
            })
        })
        .collect();
    Ok(Json(ApiResp::ok(json!({
        "taskId": info.task_id,
        "currentNode": info.current_node,
        "rejectable": info.rejectable,
        "defaultTarget": info.default_target,
        "targets": targets,
    }))))
}

/// 重试 incident（H2）请求体。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RetryIncidentReq {
    /// 实例 id。
    id: String,
    /// 重试前 merge 的修正变量（可空）。
    #[serde(default)]
    variables: Value,
}

/// 运维改变量（H4）请求体。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SetVarsReq {
    /// 实例 id。
    id: String,
    /// 要 merge 进实例的变量对象。
    variables: Value,
}

/// 运维干预：改实例变量（H4）——修数据后可再 retry-incident。
/// 变量历史：从「送入的变量对象」相对旧值算出变更条目（未变的 key 跳过，避免噪声）。
fn diff_var_changes(
    instance_id: &str,
    incoming: &Value,
    old: &Variables,
    source: &str,
    node: Option<&str>,
    by: Option<&str>,
) -> Vec<cmx_flow_store_pg::VarChange> {
    let mut out = Vec::new();
    if let Value::Object(m) = incoming {
        for (k, v) in m {
            let old_v = old.get(k).map(|x| x.to_string());
            let new_v = Some(v.to_string());
            if old_v == new_v {
                continue;
            }
            out.push(cmx_flow_store_pg::VarChange {
                instance_id: instance_id.to_string(),
                var_name: k.clone(),
                old_value: old_v,
                new_value: new_v,
                source: source.to_string(),
                node_bpmn_id: node.map(str::to_string),
                changed_by: by.map(str::to_string),
            });
        }
    }
    out
}

/// 记录变量历史（fire-and-forget，非致命：失败仅告警，不阻断主流程）。
async fn record_var_history(rt: &FlowRuntime, changes: &[cmx_flow_store_pg::VarChange]) {
    if changes.is_empty() {
        return;
    }
    if let Err(e) = rt.var_history_store.record(changes).await {
        tracing::warn!(error = %e, "记录变量历史失败");
    }
}

/// POST /instances/set-variables —— 运维干预：改实例变量（H4，修数据后可再 retry-incident）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/instances/set-variables",
    tag = "实例",
    summary = "运维改变量（修数据后可再 retry-incident）",
    request_body(content = SetVarsReq, description = "{id, variables}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn set_instance_variables(
    Json(req): Json<SetVarsReq>,
) -> Result<Json<ApiResp<Value>>> {
    let instance_id = req.id.clone();
    // 004/X2-7：改变量是干预动作且留痕 changed_by——补 system 归属（结构化 key 只能改本系统实例）。
    ensure_delegation_valid()?;
    ensure_instance_system(&instance_id, "修改变量").await?;
    let rt = flow().await?;
    let vars = Variables::from_json(req.variables.clone());
    // 变量历史：改动前取旧值 + 当前节点上下文。
    let (old, node) = match rt.engine.store().load_snapshot(&instance_id).await {
        Ok(s) => (
            s.instance.variables.clone(),
            s.tokens.first().map(|t| t.node_bpmn_id.clone()),
        ),
        Err(_) => (Variables::from_json(json!({})), None),
    };
    rt.engine
        .set_variables(&instance_id, vars)
        .await
        .map_err(engine_err)?;
    let by = crate::tenant::current_user();
    let changes = diff_var_changes(
        &instance_id,
        &req.variables,
        &old,
        "set-variables",
        node.as_deref(),
        by.as_deref(),
    );
    record_var_history(&rt, &changes).await;
    load_view(&rt, &instance_id).await
}

/// POST /instances/suspend —— 挂起实例（A7）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/instances/suspend",
    tag = "实例",
    summary = "挂起实例（运维闸）",
    request_body(content = InstanceIdReq, description = "{id}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn suspend_instance(
    Json(req): Json<InstanceIdReq>,
) -> Result<Json<ApiResp<Value>>> {
    let instance_id = req.id.clone();
    ensure_ops_access("挂起实例")?;
    ensure_instance_system(&instance_id, "挂起实例").await?;
    let rt = flow().await?;
    rt.engine.suspend_process(&instance_id).await.map_err(engine_err)?;
    load_view(&rt, &instance_id).await
}

/// POST /instances/resume —— 恢复实例（A7）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/instances/resume",
    tag = "实例",
    summary = "恢复实例（运维闸）",
    request_body(content = InstanceIdReq, description = "{id}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn resume_instance(
    Json(req): Json<InstanceIdReq>,
) -> Result<Json<ApiResp<Value>>> {
    let instance_id = req.id.clone();
    ensure_ops_access("恢复实例")?;
    ensure_instance_system(&instance_id, "恢复实例").await?;
    let rt = flow().await?;
    rt.engine.resume_process(&instance_id).await.map_err(engine_err)?;
    load_view(&rt, &instance_id).await
}

/// 自由跳转（A7）请求体。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct JumpReq {
    /// 实例 id。
    id: String,
    /// 目标用户任务节点 bpmn id。
    target_bpmn_id: String,
    #[serde(default)]
    reason: Option<String>,
}

/// POST /instances/jump —— 自由跳转（A7）：把实例令牌强制移到指定用户任务节点。
#[utoipa::path(
    post,
    path = "/api/flow/v1/instances/jump",
    tag = "实例",
    summary = "自由跳转（令牌强制移到指定节点；运维闸）",
    request_body(content = JumpReq, description = "{id, targetBpmnId, reason?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn jump_instance(
    Json(req): Json<JumpReq>,
) -> Result<Json<ApiResp<Value>>> {
    let instance_id = req.id.clone();
    // 004/X2-7：跳转是管理员级干预（直接改令牌位置）——升级为 flow-admin 闸 + system 归属。
    ensure_ops_access("跳转实例")?;
    ensure_instance_system(&instance_id, "跳转实例").await?;
    let rt = flow().await?;
    let exec = rt
        .engine
        .jump_to(&instance_id, &req.target_bpmn_id, req.reason.as_deref())
        .await
        .map_err(engine_err)?;
    // P0：被跳过作废的任务（admin）事件透出。
    emit_task_canceled(&rt, &exec).await;
    load_view(&rt, &instance_id).await
}

/// 催办（A7）请求体。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UrgeReq {
    /// 任务 id。
    task_id: String,
    /// 宿主实例 id。
    instance_id: String,
    #[serde(default)]
    from_user: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

/// POST /tasks/urge —— 催办（A7）：对待办任务当前办理人发催办知会。
#[utoipa::path(
    post,
    path = "/api/flow/v1/tasks/urge",
    tag = "待办",
    summary = "催办当前办理人",
    request_body(content = UrgeReq, description = "{taskId, instanceId, fromUser?, message?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn urge_task(
    Json(req): Json<UrgeReq>,
) -> Result<Json<ApiResp<Value>>> {
    let task_id = req.task_id.clone();
    // X2-7：催办以 from_user 名义发提醒——delegation 拒坏令牌 + 操作者身份校验。
    ensure_delegation_valid()?;
    if let Some(fu) = req.from_user.as_deref().filter(|s| !s.trim().is_empty()) {
        require_actor_matches(fu, "催办")?;
    }
    let rt = flow().await?;
    rt.engine
        .urge_task(
            &req.instance_id,
            &task_id,
            req.from_user.as_deref().unwrap_or(""),
            req.message.as_deref(),
        )
        .await
        .map_err(engine_err)?;
    load_view(&rt, &req.instance_id).await
}

/// 相关消息（A4）请求体——外部系统投递消息唤醒等待中的流程。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CorrelateReq {
    /// 消息名（对齐 BPMN message name / messageRef）。
    message_name: String,
    /// 目标实例 id（点对点回调；给了则只在该实例内找）。
    #[serde(default)]
    instance_id: Option<String>,
    /// 相关键（跨实例路由：匹配实例 correlation_var 变量值）。
    #[serde(default)]
    correlation_key: Option<String>,
    /// 随消息带入的变量（merge 进实例）。
    #[serde(default)]
    variables: Value,
}

/// 相关消息（A4）——外部系统回调唤醒停在消息中间捕获事件的流程。
///
/// `POST /flow/messages/correlate`：按消息名 + (实例 id | 相关键) 定位等待令牌，merge 变量后继续。
#[utoipa::path(
    post,
    path = "/api/flow/v1/messages/correlate",
    tag = "待办",
    summary = "相关消息（外部回调唤醒等待中的流程，A4）",
    request_body(content = CorrelateReq, description = "{messageName, instanceId?, correlationKey?, variables?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn correlate_message(
    Json(req): Json<CorrelateReq>,
) -> Result<Json<ApiResp<Value>>> {
    // X2-7：correlate 可向实例 merge 任意变量（变量驱动网关走向）——delegation 拒坏令牌
    // + 指定实例时校验 system 归属。
    ensure_delegation_valid()?;
    if let Some(iid) = req.instance_id.as_deref().filter(|s| !s.is_empty()) {
        ensure_instance_system(iid, "消息相关").await?;
    }
    let rt = flow().await?;
    let vars = Variables::from_json(req.variables.clone());
    let result = rt
        .engine
        .correlate_message(
            req.instance_id.as_deref(),
            &req.message_name,
            req.correlation_key.as_deref(),
            vars,
        )
        .await
        .map_err(engine_err)?;
    // 用返回的实例视图。
    load_view(&rt, &result.instance_id).await
}

/// POST /instances/retry-incident —— 重试 incident（H2）：把实例内所有异常挂起(Incident)令牌重新激活重跑。
///
/// **不参与多副本租约抢占**（R4.5 声明）：抢占只约束 auto-retry poller 的跨副本并发
/// （防 delegate 副作用被多副本重复执行）；手动重试是人工语义、天然低频，走 store 层
/// CAS 兜并发（冲突 409），且可能带着修好的绑定/变量——优先于自动重试合理。
#[utoipa::path(
    post,
    path = "/api/flow/v1/instances/retry-incident",
    tag = "实例",
    summary = "重试 incident（异常令牌重激活）",
    request_body(content = RetryIncidentReq, description = "{id, variables?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn retry_incident(
    Json(req): Json<RetryIncidentReq>,
) -> Result<Json<ApiResp<Value>>> {
    let instance_id = req.id.clone();
    // X2-7（S-10/O-17）：重试 = 重新推进实例 + merge 请求变量——干预闸 + system 归属。
    ensure_ops_access("重试 incident")?;
    ensure_instance_system(&instance_id, "重试 incident").await?;
    let rt = flow().await?;
    let vars = Variables::from_json(req.variables.clone());
    rt.engine
        .retry_incident(&instance_id, vars)
        .await
        .map_err(engine_err)?;
    load_view(&rt, &instance_id).await
}

// ————————————————————— 实例迁移（A9）—————————————————————

/// 实例迁移（A9）请求体（migrate 与 migrate/validate 共用）。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MigrateReq {
    /// 待迁移实例 id。
    instance_id: String,
    /// 目标流程定义 key。
    target_definition_key: String,
    /// 活动节点映射：源节点 bpmn_id → 目标节点 bpmn_id。
    #[serde(default)]
    activity_mappings: std::collections::BTreeMap<String, String>,
}

fn migrate_plan(req: &MigrateReq) -> cmx_flow_engine::MigrationPlan {
    cmx_flow_engine::MigrationPlan {
        target_definition_key: req.target_definition_key.clone(),
        activity_mappings: req.activity_mappings.clone(),
    }
}

fn migration_validation_json(v: &cmx_flow_engine::MigrationValidation) -> Value {
    let vios: Vec<Value> = v
        .violations
        .iter()
        .map(|vi| {
            json!({
                "code": format!("{:?}", vi.code),
                "nodeBpmnId": vi.node_bpmn_id,
                "message": vi.message,
            })
        })
        .collect();
    json!({ "ok": v.ok, "violations": vios })
}

/// POST /instances/migrate/validate —— 校验迁移计划（A9 干运行）。返回违规明细，不改数据。
#[utoipa::path(
    post,
    path = "/api/flow/v1/instances/migrate/validate",
    tag = "实例",
    summary = "迁移计划干运行校验（A9，不改数据）",
    request_body(content = MigrateReq, description = "{instanceId, targetDefinitionKey, activityMappings?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn validate_migration(
    Json(req): Json<MigrateReq>,
) -> Result<Json<ApiResp<Value>>> {
    let instance_id = req.instance_id.clone();
    let rt = flow().await?;
    let plan = migrate_plan(&req);
    let v = rt
        .engine
        .validate_migration(&instance_id, &plan)
        .await
        .map_err(engine_err)?;
    Ok(Json(ApiResp::ok(migration_validation_json(&v))))
}

/// POST /instances/migrate —— 执行实例迁移（A9）。校验通过则重写令牌位置 + 改定义指向。
#[utoipa::path(
    post,
    path = "/api/flow/v1/instances/migrate",
    tag = "实例",
    summary = "执行实例迁移（A9：节点映射迁到新定义版本）",
    request_body(content = MigrateReq, description = "{instanceId, targetDefinitionKey, activityMappings?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn migrate_instance(
    Json(req): Json<MigrateReq>,
) -> Result<Json<ApiResp<Value>>> {
    let instance_id = req.instance_id.clone();
    let rt = flow().await?;
    let plan = migrate_plan(&req);
    rt.engine
        .migrate_instance(&instance_id, &plan)
        .await
        .map_err(engine_err)?;
    load_view(&rt, &instance_id).await
}


/// POST /tasks/delegate —— 委派（M4.3）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/tasks/delegate",
    tag = "待办",
    summary = "委派",
    request_body(content = TransferReq, description = "{taskId, instanceId, fromUser, toUser, reason?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn delegate_task(
    Json(req): Json<TransferReq>,
) -> Result<Json<ApiResp<Value>>> {
    let task_id = req.task_id.clone();
    // 004：委派人必须等于服务端身份；坏委托令牌拒绝。
    ensure_delegation_valid()?;
    require_actor_matches(&req.from_user, "委派")?;
    let rt = flow().await?;
    rt.engine
        .delegate_task(
            &req.instance_id,
            &task_id,
            &req.from_user,
            &req.to_user,
            req.reason.as_deref(),
        )
        .await
        .map_err(engine_err)?;
    emit_reassigned(&rt, &req.instance_id, &task_id, &req.to_user).await;
    // P0：task.assigned（委派落定代理人）。
    emit_task_assigned(&rt, &req.instance_id, &task_id, &req.to_user).await;
    load_view(&rt, &req.instance_id).await
}

/// 加签请求（M4.3）。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AddSignReq {
    /// 任务 id。
    task_id: String,
    /// 宿主实例 id。
    instance_id: String,
    /// 加签发起人（须与服务端身份一致）。
    from_user: String,
    /// 被加签人。
    to_user: String,
    /// 前/后加签（缺省前加签）。
    #[serde(default = "default_true")]
    before: bool,
    /// 原因（可空）。
    #[serde(default)]
    reason: Option<String>,
}
fn default_true() -> bool {
    true
}

/// POST /tasks/addsign —— 加签（M4.3）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/tasks/addsign",
    tag = "待办",
    summary = "加签（前/后）",
    request_body(content = AddSignReq, description = "{taskId, instanceId, fromUser, toUser, before?, reason?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn add_sign_task(
    Json(req): Json<AddSignReq>,
) -> Result<Json<ApiResp<Value>>> {
    let task_id = req.task_id.clone();
    // 004：加签人必须等于服务端身份；坏委托令牌拒绝。
    ensure_delegation_valid()?;
    require_actor_matches(&req.from_user, "加签")?;
    let rt = flow().await?;
    rt.engine
        .add_sign(
            &req.instance_id,
            &task_id,
            &req.from_user,
            &req.to_user,
            req.before,
            req.reason.as_deref(),
        )
        .await
        .map_err(engine_err)?;
    emit_reassigned(&rt, &req.instance_id, &task_id, &req.to_user).await;
    // P0：task.assigned（加签临时任务落定被加签人）。
    emit_task_assigned(&rt, &req.instance_id, &task_id, &req.to_user).await;
    load_view(&rt, &req.instance_id).await
}

/// 减签请求（P0/D5）。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RemoveSignReq {
    /// 任务 id（加签链的根：原任务或链上任一任务）。
    task_id: String,
    /// 宿主实例 id。
    instance_id: String,
    /// 操作人（减签发起人；须与服务端身份一致，或为加签台账加签人/原任务办理人）。
    from_user: String,
    /// 被减签人。
    to_user: String,
    /// 减签原因（**必填**）。
    reason: String,
}

/// POST /tasks/removesign —— 减签（P0，D5）：减某人 + 连带其下游加签链，恢复被挂起任务。
///
/// 权限：操作人 = 服务端身份（或运维豁免）；坏委托令牌拒绝。作废的任务收
/// task.canceled[remove_sign] 事件 + CANCELED 标记（在途已办列表「已作废」可见，D8）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/tasks/removesign",
    tag = "任务",
    summary = "减签（P0/D5：减某人+连带其下游，恢复被挂起任务；reason 必填）",
    request_body(content = RemoveSignReq, description = "{taskId, instanceId, fromUser, toUser, reason}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn remove_sign_task(
    Json(req): Json<RemoveSignReq>,
) -> Result<Json<ApiResp<Value>>> {
    let task_id = req.task_id.clone();
    ensure_delegation_valid()?;
    require_actor_matches(&req.from_user, "减签")?;
    let rt = flow().await?;
    let exec = rt
        .engine
        .remove_sign(
            &req.instance_id,
            &task_id,
            &req.from_user,
            &req.to_user,
            Some(req.reason.as_str()),
        )
        .await
        .map_err(engine_err)?;
    // 台账/事件：被作废任务逐条 task.canceled[remove_sign]；原办理人恢复 → task.assigned + reassigned。
    emit_task_canceled(&rt, &exec).await;
    emit_reassigned(&rt, &req.instance_id, &task_id, &req.from_user).await;
    emit_task_assigned(&rt, &req.instance_id, &task_id, &req.from_user).await;
    load_view(&rt, &req.instance_id).await
}

// ————————————————————— F2：我的待办（跨实例） —————————————————————

/// 我的待办查询请求（POST body；原 Query 参数收编）。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct MyTasksQuery {
    /// 办理人 user_id（F3 应来自登录态；F2 允许显式传值便于 curl 验证）。
    assignee: String,
    /// todo（待我办，直派）| claimable（待我认领）| all（两者）。
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    keyword: Option<String>,
    #[serde(default)]
    definition_key: Option<String>,
    #[serde(default)]
    node_bpmn_id: Option<String>,
    #[serde(default)]
    page: Option<i64>,
    #[serde(default)]
    page_size: Option<i64>,
}

impl MyTasksQuery {
    fn to_filter(&self) -> crate::biz_link::TodoFilter {
        crate::biz_link::TodoFilter {
            keyword: self.keyword.clone(),
            definition_key: self.definition_key.clone(),
            node_bpmn_id: self.node_bpmn_id.clone(),
            state: None,
            initiator: None,
            // 005：结构化 key 声明的系统下，任务/实例清单只见本系统数据。
            system_id: crate::tenant::current_system(),
            page: self.page.unwrap_or(1),
            page_size: self.page_size.unwrap_or(20),
        }
    }
}

/// 我的待办：跨所有实例聚合当前用户的待办，每条带 formKey + 业务引用。
///
/// POST /tasks/my —— 我的待办：跨所有实例聚合当前用户的待办，每条带 formKey + 业务引用。
///
/// formKey/formMode 靠 (definition_key, node_bpmn_id) 反查内存定义得来（不冗余进任务表）；
/// bizTable/bizId 从实例变量投影（F1 塞入）。数据源走已有复合索引。
#[utoipa::path(
    post,
    path = "/api/flow/v1/tasks/my",
    tag = "待办",
    summary = "我的待办（todo/claimable/all，跨实例聚合）",
    request_body(content = MyTasksQuery, description = "{assignee, kind?(todo|claimable|all), keyword?, definitionKey?, nodeBpmnId?, page?, pageSize?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn get_my_tasks(
    Json(q): Json<MyTasksQuery>,
) -> Result<Json<ApiResp<Value>>> {
    let rt = flow().await?;
    // 004：服务端身份优先——assignee 仅在无身份（off/纯 key）时生效，防「传谁查谁」。
    let assignee = effective_query_user(Some(&q.assignee))?
        .ok_or_else(|| FlowError::bad_request("缺少 assignee（无服务端身份时必传）"))?;
    let kind = q.kind.as_deref().unwrap_or("todo");
    let filter = q.to_filter();

    // 分页在 DB 层做（每类独立分页）。all = 直派 + 可认领 的并集。
    let page = match kind {
        "claimable" => crate::biz_link::claimable_tasks_by_user(&assignee, &filter)
            .await
            .map_err(msg_err)?,
        "all" => {
            // 「两者」：直派待办 ∪ 可认领（候选池）。二者天然不相交（池任务 assignee=None），
            // 拼接 + 合计总数；仍按 task_id 轻量去重防御。
            let mut direct = crate::biz_link::open_tasks_by_assignee(&assignee, &filter)
                .await
                .map_err(msg_err)?;
            let claim = crate::biz_link::claimable_tasks_by_user(&assignee, &filter)
                .await
                .map_err(msg_err)?;
            let seen: std::collections::HashSet<String> =
                direct.rows.iter().map(|r| r.task_id.clone()).collect();
            for r in claim.rows {
                if !seen.contains(&r.task_id) {
                    direct.rows.push(r);
                }
            }
            direct.total += claim.total;
            direct
        }
        _ => crate::biz_link::open_tasks_by_assignee(&assignee, &filter)
            .await
            .map_err(msg_err)?,
    };
    let raws = page.rows;

    // 表单读流程定义（IR 节点属性），按页批量解析（FormMap）；定义名同源。
    // R4.1：定义名/表单均按 (key, 实例 pin 版本) 取——发布新版本后，在跑实例待办仍按 pin 版本归属。
    let defs = rt.definitions.read().await;
    let forms = form_map_for_page(&defs, &raws);
    let tasks: Vec<Value> = raws
        .iter()
        .map(|t| {
            let def_name = find_def_for_task(&defs, &t.definition_key, t.definition_version)
                .and_then(|d| d.name.clone());
            let form_key0 = t.node_bpmn_id.clone();
            let (form_key, form_mode, form_fields) = forms
                .get(&(t.definition_key.clone(), form_key0))
                .cloned()
                .unwrap_or((None, None, vec![]));
            let vars: Value = t
                .variables_json
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or(Value::Null);
            let vget = |k: &str| vars.get(k).cloned().unwrap_or(Value::Null);
            json!({
                "taskId": t.task_id,
                "instanceId": t.instance_id,
                "nodeBpmnId": t.node_bpmn_id,
                "nodeName": t.name,
                "definitionKey": t.definition_key,
                "definitionName": def_name,
                "businessKey": t.business_key,
                "formKey": form_key,
                "formMode": form_mode.unwrap_or_else(|| "approve".to_string()),
                "formFields": form_fields,
                "bizTable": vget("bizTable"),
                "bizId": vget("bizId"),
                "applicant": vget("applicant"),
                "amount": vget("amount"),
                "elementValue": t
                    .element_value
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .unwrap_or(Value::Null),
                "claimable": t.claimable,
                "orgId": t.org_id,
                "createdAt": t.created_at,
            })
        })
        .collect();

    let (pno, psize) = filter.norm();
    Ok(Json(ApiResp::ok(json!({
        "tasks": tasks,
        "total": page.total,
        "page": pno,
        "pageSize": psize,
    }))))
}

/// 按 (definition_key, definition_version) 精确匹配定义（R4.1：待办表单按实例 pin 版本取数）。
///
/// 确定性三段 fallback：① `(key, Some(v))` 精确命中（在跑实例 pin 版本由启动装载扩展保证
/// 在集合内）；② 该 key 下 `version==None` 的条目（裸装载——测试直 deploy）；③ 该 key 的
/// 首个条目（终态行 pin 版本不在装载集合 → 退 active 近似，文档声明；装载序 active 先入，
/// 首个即 active）。pub：app 集成测试（r4_pin_app）直测三段链。
pub fn find_def_for_task<'a>(
    defs: &'a [cmx_flow_model::ProcessDefinition],
    key: &str,
    version: Option<i32>,
) -> Option<&'a cmx_flow_model::ProcessDefinition> {
    if let Some(v) = version {
        if let Some(d) = defs.iter().find(|d| d.key == key && d.version == Some(v)) {
            return Some(d);
        }
        if let Some(d) = defs.iter().find(|d| d.key == key && d.version.is_none()) {
            return Some(d);
        }
    }
    defs.iter().find(|d| d.key == key)
}

/// 页级表单投影——key = (def_key, node_bpmn_id) → (formKey, formMode, formFields)。
/// 表单是**流程定义**的一部分（userTask `cmx:formKey/formMode/formFields` → IR）：
/// 按 (key, 实例 pin 版本) 反查装载集合（R4：发布新版本后，在跑实例待办表单不错版）。
/// 按页内 distinct 键批量解析（防 N+1；页大小有界）。
pub type FormMap = HashMap<(String, String), (Option<String>, Option<String>, Vec<String>)>;

/// 批量解析一页行的表单投影（同步、纯读装载集合；pub 供集成测试钉行为）。
pub fn form_map_for_page(
    defs: &[cmx_flow_model::ProcessDefinition],
    rows: &[crate::biz_link::RawTodo],
) -> FormMap {
    let mut map = FormMap::new();
    for t in rows {
        let node = t
            .current_node
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| t.node_bpmn_id.clone());
        let k = (t.definition_key.clone(), node.clone());
        if map.contains_key(&k) {
            continue;
        }
        let triple = find_def_for_task(defs, &t.definition_key, t.definition_version)
            .and_then(|d| d.node_by_bpmn(&node))
            .map(|n| match &n.kind {
                cmx_flow_model::NodeKind::UserTask(ut) => {
                    (ut.form_key.clone(), ut.form_mode.clone(), ut.form_fields.clone())
                }
                _ => (None, None, Vec::new()),
            })
            .unwrap_or((None, None, Vec::new()));
        map.insert(k, triple);
    }
    map
}

/// [`form_map_for_page`] 的 pub 门（ops.rs 实例列表复用同一投影）。
pub async fn form_map_pub(rt: &FlowRuntime, rows: &[crate::biz_link::RawTodo]) -> FormMap {
    let defs = rt.definitions.read().await;
    form_map_for_page(&defs, rows)
}

/// 分页列表通用请求体（我发起的/抄送我的/我已办共用；原 Query 参数收编为 POST body）。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ListQuery {
    #[serde(default)]
    user: Option<String>,
    #[serde(default)]
    keyword: Option<String>,
    #[serde(default)]
    definition_key: Option<String>,
    #[serde(default)]
    node_bpmn_id: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    page: Option<i64>,
    #[serde(default)]
    page_size: Option<i64>,
}
impl ListQuery {
    fn to_filter(&self) -> crate::biz_link::TodoFilter {
        crate::biz_link::TodoFilter {
            keyword: self.keyword.clone(),
            definition_key: self.definition_key.clone(),
            node_bpmn_id: self.node_bpmn_id.clone(),
            state: self.state.clone(),
            initiator: None,
            system_id: crate::tenant::current_system(),
            page: self.page.unwrap_or(1),
            page_size: self.page_size.unwrap_or(20),
        }
    }
}

/// 把 RawTodo 投影成前端待办 JSON（含变量投影 + 状态/申请人）。用于实例/抄送/已办列表。
/// 表单由 [`FormMap`] 提供（流程定义 IR 投影，[`form_map_for_page`] 批量预解析）。
pub fn raw_todo_json(
    t: &crate::biz_link::RawTodo,
    defs: &[cmx_flow_model::ProcessDefinition],
    forms: &FormMap,
) -> Value {
    let vars: Value = t
        .variables_json
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);
    let vget = |k: &str| vars.get(k).cloned().unwrap_or(Value::Null);
    // 表单键：(def, node)。cc/done 的 current_node = 真实节点；initiated = 当前活动令牌节点。
    let node_for_form = t
        .current_node
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(&t.node_bpmn_id)
        .to_string();
    let (form_key, form_mode, _ff) = forms
        .get(&(t.definition_key.clone(), node_for_form))
        .cloned()
        .unwrap_or((None, None, vec![]));
    // 定义名（展示用）仍按 (key, pin 版本) 从装载集合取。
    let def_name = find_def_for_task(defs, &t.definition_key, t.definition_version)
        .and_then(|d| d.name.clone());
    json!({
        "taskId": t.task_id,
        "instanceId": t.instance_id,
        "nodeBpmnId": t.node_bpmn_id,
        "nodeName": t.name,
        "definitionKey": t.definition_key,
        "definitionName": def_name,
        "businessKey": t.business_key,
        "state": t.node_bpmn_id, // 实例列表复用 node 位存状态
        "currentNode": t.current_node,
        "orgId": t.org_id,
        "canceled": t.delegation_state.as_deref() == Some("CANCELED"),
        "formKey": form_key,
        "formMode": form_mode.unwrap_or_else(|| "approve".to_string()),
        "bizTable": vget("bizTable"),
        "bizId": vget("bizId"),
        "applicant": vget("applicant"),
        "amount": vget("amount"),
        "createdAt": t.created_at,
    })
}

async fn page_resp(
    _rt: &FlowRuntime,
    page: crate::biz_link::TodoPage,
    f: &crate::biz_link::TodoFilter,
    defs: &[cmx_flow_model::ProcessDefinition],
) -> Json<ApiResp<Value>> {
    let forms = form_map_for_page(defs, &page.rows);
    let items: Vec<Value> = page.rows.iter().map(|t| raw_todo_json(t, defs, &forms)).collect();
    let (pno, psize) = f.norm();
    Json(ApiResp::ok(json!({
        "tasks": items, "total": page.total, "page": pno, "pageSize": psize,
    })))
}

/// 我发起的（分页过滤）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/todos/initiated",
    tag = "待办",
    summary = "我发起的（分页）",
    request_body(content = ListQuery, description = "{user?, keyword?, definitionKey?, nodeBpmnId?, state?, page?, pageSize?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn get_initiated(
    Json(q): Json<ListQuery>,
) -> Result<Json<ApiResp<Value>>> {
    let rt = flow().await?;
    // 004：服务端身份优先。
    let mut f = q.to_filter();
    // 「我发起的」= 按发起人过滤（缺陷修复：此前 user 入参被忽略，返回全部实例）。
    f.initiator = effective_query_user(q.user.as_deref())?
        .filter(|s| !s.trim().is_empty());
    let page = crate::biz_link::list_instances_paged(&f)
        .await
        .map_err(msg_err)?;
    let defs = rt.definitions.read().await;
    Ok(page_resp(&rt, page, &f, &defs).await)
}

/// 抄送我的（分页过滤）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/todos/cc",
    tag = "待办",
    summary = "抄送我的（分页）",
    request_body(content = ListQuery, description = "{user?, keyword?, definitionKey?, nodeBpmnId?, state?, page?, pageSize?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn get_cc_todos(
    Json(q): Json<ListQuery>,
) -> Result<Json<ApiResp<Value>>> {
    let rt = flow().await?;
    let f = q.to_filter();
    let user = effective_query_user(q.user.as_deref())?.unwrap_or_default();
    let page = crate::biz_link::list_cc_paged(&user, &f)
        .await
        .map_err(msg_err)?;
    let defs = rt.definitions.read().await;
    Ok(page_resp(&rt, page, &f, &defs).await)
}

/// 我已办（历史任务，分页过滤）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/todos/done",
    tag = "待办",
    summary = "我已办（分页）",
    request_body(content = ListQuery, description = "{user?, keyword?, definitionKey?, nodeBpmnId?, state?, page?, pageSize?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn get_done_todos(
    Json(q): Json<ListQuery>,
) -> Result<Json<ApiResp<Value>>> {
    let rt = flow().await?;
    let f = q.to_filter();
    let user = effective_query_user(q.user.as_deref())?.unwrap_or_default();
    let page = crate::biz_link::list_done_paged(&user, &f)
        .await
        .map_err(msg_err)?;
    let defs = rt.definitions.read().await;
    Ok(page_resp(&rt, page, &f, &defs).await)
}

/// 过滤选项源：流程下拉（已有实例的定义）+ 已装载定义（含名称/节点）。
/// R4.1：只列各 key 的 active 版本（注册表含在跑 pin 的历史版本，下拉不重复出）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/todos/filters",
    tag = "待办",
    summary = "待办中心筛选器选项（定义/状态聚合）",
    request_body(content = Value, description = "无请求体（可省略 body）"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn get_todo_filters(
) -> Result<Json<ApiResp<Value>>> {
    let rt = flow().await?;
    let defs = rt.engine.active_definitions();
    // 每个定义 → { key, name, nodes:[{id,name}] }（userTask 节点，供「按环节」下拉）。
    let definitions: Vec<Value> = defs
        .iter()
        .map(|d| {
            use cmx_flow_model::NodeKind;
            let nodes: Vec<Value> = d
                .nodes
                .iter()
                .filter(|n| matches!(n.kind, NodeKind::UserTask(_)))
                .map(|n| json!({ "id": n.bpmn_id, "name": n.name }))
                .collect();
            json!({ "key": d.key, "name": d.name, "nodes": nodes })
        })
        .collect();
    Ok(Json(ApiResp::ok(json!({ "definitions": definitions }))))
}

// ————————————————————— 抄送 / 定时器 / 用户 —————————————————————

/// 手动「立即检查到期定时器」（M2.5）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/timers/trigger",
    tag = "实例",
    summary = "手动立即检查到期定时器（M2.5）",
    request_body(content = Value, description = "无请求体（可省略 body）"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn trigger_timers(
) -> Result<Json<ApiResp<Value>>> {
    let rt = flow().await?;
    let fired = rt
        .engine
        .trigger_due_timers(100)
        .await
        .map_err(engine_err)?;
    let items: Vec<Value> = fired
        .iter()
        .map(|f| {
            json!({
                "instanceId": f.instance_id,
                "boundaryBpmnId": f.boundary_bpmn_id,
                "cancelActivity": f.cancel_activity,
                "instanceState": instance_state_str(f.instance_state),
            })
        })
        .collect();
    Ok(Json(ApiResp::ok(
        json!({ "firedCount": fired.len(), "fired": items }),
    )))
}

// ————————————————————— 外部 worker：异步 Job 执行器（P1）—————————————————————

/// 作业抢占请求。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct AcquireAsyncReq {
    /// worker 唯一标识（锁持有者；崩溃后锁到期可被他人重抢）。
    worker_id: String,
    /// A7 外部 Worker 主题过滤：省略/null = 取进程内作业（topic 为空）；给定 = 取该 topic 外部作业。
    #[serde(default)]
    topic: Option<String>,
    /// 锁定时长秒数（缺省 60）。delegate 应远快于此；超时未回调则作业可被重抢。
    #[serde(default = "default_lock_secs")]
    lock_secs: i64,
    /// 单次最多抢占多少个（缺省 10）。
    #[serde(default = "default_acquire_limit")]
    limit: usize,
}
fn default_lock_secs() -> i64 {
    60
}
fn default_acquire_limit() -> usize {
    10
}

/// 外部 worker 抢占一批异步作业（P1/A7）：`POST /async-jobs/acquire`。
///
/// SKIP LOCKED 集群安全：多 worker 并发抢占拿到互不相交的作业集。`topic` 省略 = 进程内作业，
/// 给定 = 该 topic 外部作业。返回每个作业的令牌坐标 + delegate/topic + 实例变量快照。
#[utoipa::path(
    post,
    path = "/api/flow/v1/async-jobs/acquire",
    tag = "异步作业",
    summary = "worker 抢占一批异步作业（SKIP LOCKED 集群安全）",
    request_body(content = AcquireAsyncReq, description = "{workerId, topic?, lockSecs?, limit?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn acquire_async_jobs(
    Json(req): Json<AcquireAsyncReq>,
) -> Result<Json<ApiResp<Value>>> {
    let rt = flow().await?;
    let jobs = rt
        .engine
        .acquire_async_jobs(&req.worker_id, req.topic.as_deref(), req.lock_secs, req.limit)
        .await
        .map_err(engine_err)?;
    // 附上每个作业宿主实例的当前变量快照，省 worker 再拉一次实例。
    let mut items: Vec<Value> = Vec::with_capacity(jobs.len());
    for j in &jobs {
        let variables = rt
            .engine
            .store()
            .load_snapshot(&j.instance_id)
            .await
            .ok()
            .map(|s| s.instance.variables.to_json())
            .unwrap_or(Value::Null);
        items.push(json!({
            "id": j.id,
            "instanceId": j.instance_id,
            "tokenId": j.token_id,
            "nodeBpmnId": j.node_bpmn_id,
            "delegateKey": j.delegate_key,
            "topic": j.topic,
            "retries": j.retries,
            "maxRetries": j.max_retries,
            "lockExpiresAt": j.lock_expires_at.map(|t| t.to_rfc3339()),
            "variables": variables,
        }));
    }
    Ok(Json(ApiResp::ok(
        json!({ "acquiredCount": jobs.len(), "jobs": items }),
    )))
}

/// A7 外部 Worker 按 topic 拉取作业：`POST /external-worker/jobs/acquire`。
///
/// 与 `/async-jobs/acquire` 同实现，但**要求 topic 非空**（外部 worker 语义必须指定主题）。
/// 语义清晰的专用端点——外部集成方按 `flowable:type="external-worker"` 的 topic 订阅拉取。
#[utoipa::path(
    post,
    path = "/api/flow/v1/external-worker/jobs/acquire",
    tag = "异步作业",
    summary = "外部 Worker 按 topic 拉取（A7；topic 必传）",
    request_body(content = AcquireAsyncReq, description = "{workerId, topic, lockSecs?, limit?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn acquire_external_worker_jobs(
    Json(req): Json<AcquireAsyncReq>,
) -> Result<Json<ApiResp<Value>>> {
    let topic = match req.topic.as_deref().filter(|s| !s.is_empty()) {
        Some(t) => t.to_string(),
        None => return Err(crate::resp::biz_err("external-worker 拉取必须指定 topic")),
    };
    let rt = flow().await?;
    let jobs = rt
        .engine
        .acquire_async_jobs(&req.worker_id, Some(&topic), req.lock_secs, req.limit)
        .await
        .map_err(engine_err)?;
    let mut items: Vec<Value> = Vec::with_capacity(jobs.len());
    for j in &jobs {
        let variables = rt
            .engine
            .store()
            .load_snapshot(&j.instance_id)
            .await
            .ok()
            .map(|s| s.instance.variables.to_json())
            .unwrap_or(Value::Null);
        items.push(json!({
            "id": j.id,
            "instanceId": j.instance_id,
            "tokenId": j.token_id,
            "nodeBpmnId": j.node_bpmn_id,
            "topic": j.topic,
            "retries": j.retries,
            "maxRetries": j.max_retries,
            "lockExpiresAt": j.lock_expires_at.map(|t| t.to_rfc3339()),
            "variables": variables,
        }));
    }
    Ok(Json(ApiResp::ok(
        json!({ "topic": topic, "acquiredCount": jobs.len(), "jobs": items }),
    )))
}

/// 作业完成回调请求。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CompleteAsyncReq {
    /// 异步作业 id。
    job_id: String,
    /// worker 执行 delegate 后写回的变量（合并进实例变量）。缺省不写回。
    #[serde(default)]
    variables: Value,
}

/// 外部 worker 完成一个异步作业（P1）：`POST /async-jobs/complete`（body: {jobId, variables?}）。
/// 引擎删作业、合并变量、把令牌从 WaitingAsync 转 Active 沿出边推进。
#[utoipa::path(
    post,
    path = "/api/flow/v1/async-jobs/complete",
    tag = "异步作业",
    summary = "作业完成回调（写回变量，推进令牌）",
    request_body(content = CompleteAsyncReq, description = "{jobId, variables?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn complete_async_job(
    Json(req): Json<CompleteAsyncReq>,
) -> Result<Json<ApiResp<Value>>> {
    let job_id = req.job_id.clone();
    // X2-7：worker 回调可 merge 任意变量——坏委托令牌拒绝（key 通道两阶段维持）。
    ensure_delegation_valid()?;
    let rt = flow().await?;
    let vars = if req.variables.is_null() {
        Variables::new()
    } else {
        Variables::from_json(req.variables.clone())
    };
    let result = rt
        .engine
        .complete_async_job(&job_id, vars)
        .await
        .map_err(engine_err)?;
    match result {
        // 作业存在并已推进 → 回宿主实例最新视图（与其它办理端点一致）。
        Some(exec) => load_view(&rt, &exec.instance_id).await,
        // 作业不存在（已完成/已死信）→ 幂等成功。
        None => Ok(Json(ApiResp::ok(
            json!({ "completed": false, "reason": "作业不存在或已处理" }),
        ))),
    }
}

/// 作业失败回调请求。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct FailAsyncReq {
    /// 异步作业 id。
    job_id: String,
    /// 失败原因（记入 incident；供运维台展示）。
    #[serde(default)]
    error: Option<String>,
}

/// 外部 worker 标记一个异步作业失败（P1）：`POST /async-jobs/fail`（body: {jobId, error?}）。
/// 重试次数 -1 并释放锁（可被重抢）；耗尽则令牌转 Incident（可经 retry-incident 重发）。
/// 返回 `retryable`：true = 仍可重试，false = 已耗尽死信。
#[utoipa::path(
    post,
    path = "/api/flow/v1/async-jobs/fail",
    tag = "异步作业",
    summary = "作业失败回调（重试-1；耗尽转 Incident）",
    request_body(content = FailAsyncReq, description = "{jobId, error?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn fail_async_job(
    Json(req): Json<FailAsyncReq>,
) -> Result<Json<ApiResp<Value>>> {
    let job_id = req.job_id.clone();
    ensure_delegation_valid()?;
    let rt = flow().await?;
    let error = req.error.as_deref().unwrap_or("外部 worker 未提供失败原因");
    let retryable = rt
        .engine
        .fail_async_job(&job_id, error)
        .await
        .map_err(engine_err)?;
    Ok(Json(ApiResp::ok(json!({ "retryable": retryable }))))
}

// ————————————————————— 死信队列（P2）—————————————————————

/// 列出死信作业（P2 运维台）：`POST /dead-letter-jobs/list`（无参，上限 200 条）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/dead-letter-jobs/list",
    tag = "异步作业",
    summary = "死信作业列表（上限 200）",
    request_body(content = Value, description = "无请求体（可省略 body）"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn list_dead_letter_jobs() -> Result<Json<ApiResp<Value>>> {
    let rt = flow().await?;
    let jobs = rt
        .engine
        .list_dead_letter_jobs(200)
        .await
        .map_err(engine_err)?;
    let items: Vec<Value> = jobs
        .iter()
        .map(|j| {
            json!({
                "id": j.id,
                "instanceId": j.instance_id,
                "tokenId": j.token_id,
                "nodeBpmnId": j.node_bpmn_id,
                "delegateKey": j.delegate_key,
                "maxRetries": j.max_retries,
                "error": j.error,
                "originalCreatedAt": j.original_created_at.to_rfc3339(),
                "deadLetteredAt": j.dead_lettered_at.to_rfc3339(),
            })
        })
        .collect();
    Ok(Json(ApiResp::ok(
        json!({ "count": jobs.len(), "jobs": items }),
    )))
}

/// 作业 id 定位请求（死信重投/丢弃、异步作业回调已并入各自 Req，此结构供纯 id 端点共用）。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct JobIdReq {
    /// 异步作业 id。
    job_id: String,
}

/// 重投一条死信作业（P2）：`POST /dead-letter-jobs/retry`（body: {jobId}）。
/// 重建 AsyncJob + 令牌回 WaitingAsync + 删死信行；worker 下一轮重抢执行。
#[utoipa::path(
    post,
    path = "/api/flow/v1/dead-letter-jobs/retry",
    tag = "异步作业",
    summary = "重投一条死信作业（运维闸）",
    request_body(content = JobIdReq, description = "{jobId}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn retry_dead_letter_job(Json(req): Json<JobIdReq>) -> Result<Json<ApiResp<Value>>> {
    let job_id = req.job_id.clone();
    // X2-7：死信重投重建作业推进实例——运维处置闸。
    ensure_ops_access("死信重投")?;
    let rt = flow().await?;
    let retried = rt
        .engine
        .retry_dead_letter_job(&job_id)
        .await
        .map_err(engine_err)?;
    Ok(Json(ApiResp::ok(json!({ "retried": retried }))))
}

/// 丢弃一条死信作业（P2）：`POST /dead-letter-jobs/discard`（body: {jobId}）。令牌保持 Incident。
#[utoipa::path(
    post,
    path = "/api/flow/v1/dead-letter-jobs/discard",
    tag = "异步作业",
    summary = "丢弃一条死信作业（令牌保持 Incident；运维闸）",
    request_body(content = JobIdReq, description = "{jobId}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn discard_dead_letter_job(Json(req): Json<JobIdReq>) -> Result<Json<ApiResp<Value>>> {
    let job_id = req.job_id.clone();
    ensure_ops_access("死信丢弃")?;
    let rt = flow().await?;
    rt.engine
        .discard_dead_letter_job(&job_id)
        .await
        .map_err(engine_err)?;
    Ok(Json(ApiResp::ok(json!({ "discarded": true }))))
}

// ————————————————————— 活动历史（A6）—————————————————————

/// 某实例的活动历史（A6 运维台/SLA）：`POST /instances/activities`（body: {id}）。
/// 每条 = 令牌在一个节点的停留时段（enter/exit/duration + 类型/办理人），按进入时刻升序。
#[utoipa::path(
    post,
    path = "/api/flow/v1/instances/activities",
    tag = "实例",
    summary = "活动历史（A6：节点停留时段，升序）",
    request_body(content = InstanceIdReq, description = "{id}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn get_instance_activities(
    Json(req): Json<InstanceIdReq>,
) -> Result<Json<ApiResp<Value>>> {
    let instance_id = req.id.clone();
    let rt = flow().await?;
    let acts = rt
        .engine
        .store()
        .list_activities_by_instance(&instance_id)
        .await
        .map_err(|e| crate::resp::biz_err(format!("查询活动历史失败: {e}")))?;
    let items: Vec<Value> = acts
        .iter()
        .map(|a| {
            json!({
                "id": a.id,
                "tokenId": a.token_id,
                "activityBpmnId": a.activity_bpmn_id,
                "activityName": a.activity_name,
                "activityType": a.activity_type,
                "enteredAt": a.entered_at.to_rfc3339(),
                "exitedAt": a.exited_at.to_rfc3339(),
                "durationMs": a.duration_ms,
                "assignee": a.assignee,
            })
        })
        .collect();
    Ok(Json(ApiResp::ok(
        json!({ "count": acts.len(), "activities": items }),
    )))
}

/// 用户查询请求（004 收敛：keyword 搜索 + 行数上限，防全量通讯录枚举）。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UsersQuery {
    /// 按用户名/昵称模糊搜索（可空 = 返回前 limit 条）。
    #[serde(default)]
    keyword: Option<String>,
    /// 返回上限（缺省 50，硬上限 200）。
    #[serde(default)]
    limit: Option<usize>,
}

/// 列出 IAM 库用户（id → 昵称/用户名），供前端把候选人 id 显示成友好名字。
/// 004 收敛：不再无条件全量吐 200 条——keyword 过滤 + 默认 LIMIT 50。
#[utoipa::path(
    post,
    path = "/api/flow/v1/users",
    tag = "待办",
    summary = "IAM 用户搜索（keyword + limit，防通讯录枚举）",
    request_body(content = UsersQuery, description = "{keyword?, limit?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn list_users(
    Json(q): Json<UsersQuery>,
) -> Result<Json<ApiResp<Value>>> {
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    // 参数化 + LIKE 通配符转义（017 纪律）。
    let (sql, params) = match q.keyword.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(kw) => {
            let esc = kw
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            (
                "SELECT id, username, nickname FROM cmx_user                  WHERE archived = 0 AND (username LIKE $1 ESCAPE '\\' OR nickname LIKE $1 ESCAPE '\\')                  ORDER BY create_time LIMIT $2"
                    .to_string(),
                cmx_database_pg::SqlParams::DataValues(vec![
                    cmx_core::model::cell::DataValue::String(format!("%{esc}%")),
                    cmx_core::model::cell::DataValue::Int(limit as i64),
                ]),
            )
        }
        None => (
            "SELECT id, username, nickname FROM cmx_user WHERE archived = 0 ORDER BY create_time LIMIT $1"
                .to_string(),
            cmx_database_pg::SqlParams::DataValues(vec![cmx_core::model::cell::DataValue::Int(
                limit as i64,
            )]),
        ),
    };
    let ds = cmx_database_pg::query_sql_with_params(
        &current_iam_db_id(),
        None,
        &sql,
        params,
        "flow_list_users",
    )
    .await
    .map_err(|e| msg_err(format!("查询用户失败: {e}")))?;
    let schema = ds.schema.as_ref();
    let get = |row: &cmx_core::model::data::dataset::Row, col: &str| -> Option<String> {
        match row.get_by_name(schema, col) {
            Some(cmx_core::model::cell::DataValue::String(s)) => Some(s.clone()),
            _ => None,
        }
    };
    let users: Vec<Value> = ds
        .iter()
        .map(|row| {
            let id = get(row, "id").unwrap_or_default();
            let name = get(row, "nickname")
                .filter(|s| !s.is_empty())
                .or_else(|| get(row, "username"))
                .unwrap_or_else(|| id.clone());
            json!({ "id": id, "name": name })
        })
        .collect();
    Ok(Json(ApiResp::ok(json!({ "users": users }))))
}

/// 抄送列表请求。
#[derive(Deserialize, utoipa::ToSchema)]
pub struct CcQuery {
    /// 接收人 user_id（服务端身份优先）。
    user: String,
    /// 只看未读（缺省全部）。
    #[serde(default)]
    unread: bool,
}

/// POST /cc —— 「抄送我的」列表（M4.2）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/cc",
    tag = "待办",
    summary = "抄送我的列表（unread 过滤）",
    request_body(content = CcQuery, description = "{user, unread?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn list_cc(
    Json(q): Json<CcQuery>,
) -> Result<Json<ApiResp<Value>>> {
    let rt = flow().await?;
    // 004：服务端身份优先。
    let user = effective_query_user(Some(&q.user))?
        .ok_or_else(|| FlowError::bad_request("缺少 user（无服务端身份时必传）"))?;
    let items = rt
        .engine
        .cc_for_user(&user, q.unread, 100)
        .await
        .map_err(engine_err)?;
    let cc: Vec<Value> = items
        .iter()
        .map(|c| {
            json!({
                "id": c.id,
                "instanceId": c.instance_id,
                "businessKey": c.business_key,
                "definitionKey": c.definition_key,
                "nodeBpmnId": c.node_bpmn_id,
                "reason": c.reason,
                "read": c.read,
                "createdAt": c.created_at.to_rfc3339(),
            })
        })
        .collect();
    Ok(Json(ApiResp::ok(json!({ "cc": cc }))))
}

/// 抄送 id 定位请求。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct CcIdReq {
    /// 抄送行 id。
    cc_id: String,
}

/// POST /cc/read —— 标记一条抄送已读（M4.2）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/cc/read",
    tag = "待办",
    summary = "标记一条抄送已读",
    request_body(content = CcIdReq, description = "{ccId}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn mark_cc_read(
    Json(req): Json<CcIdReq>,
) -> Result<Json<ApiResp<Value>>> {
    let cc_id = req.cc_id.clone();
    // S-12：防代标记他人已读（干扰他人未读计数）——有用户身份时校验抄送归属。
    if let Some(user) = crate::tenant::current_user() {
        match crate::biz_link::cc_owner(&cc_id).await {
            Ok(Some(owner)) if owner != user && !is_flow_admin() => {
                return Err(FlowError::forbidden(format!(
                    "NOT_CC_OWNER: 用户 {user} 不是抄送 {cc_id} 的接收人，拒绝标记已读"
                )))
            }
            Ok(_) => {}
            Err(e) => return Err(msg_err(e)),
        }
    }
    let rt = flow().await?;
    let ok = rt.engine.mark_cc_read(&cc_id).await.map_err(engine_err)?;
    Ok(Json(ApiResp::ok(json!({ "ok": ok }))))
}

// ————————————————————— 子流程路由（绑定管理 + 维度） —————————————————————

/// POST /orgs —— 组织树（设计器组织维度选择器）。扁平表 + path，前端建树（无参）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/orgs",
    tag = "子流程路由",
    summary = "组织树（设计器维度选择器）",
    request_body(content = Value, description = "无请求体（可省略 body）"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn list_orgs(
) -> Result<Json<ApiResp<Value>>> {
    let rt = flow().await?;
    let orgs = rt.binding_store.list_orgs().await.map_err(msg_err)?;
    let items: Vec<Value> = orgs
        .iter()
        .map(|o| {
            json!({
                "id": o.id,
                "name": o.name,
                "parentId": o.parent_id,
                "path": o.path,
            })
        })
        .collect();
    Ok(Json(ApiResp::ok(json!({ "orgs": items }))))
}

/// 列可选路由维度（RD2）：内建「组织机构(org)」+ 运行时已注册的自分级维度字典。
/// 前端维度选择器数据源；org 置顶（推荐默认，向后兼容）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/dimensions",
    tag = "子流程路由",
    summary = "可选路由维度（内建 org + 注册维度）",
    request_body(content = Value, description = "无请求体（可省略 body）"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn list_dimensions() -> Result<Json<ApiResp<Value>>> {
    // POST /dimensions（无参）。
    let rt = flow().await?;
    let mut dims = vec![json!({
        "dimKey": "org", "name": "组织机构", "selfHierarchy": true, "builtin": true,
    })];
    for d in rt.dimension_specs.iter() {
        dims.push(json!({
            "dimKey": d.dim_key, "name": d.name,
            "selfHierarchy": d.self_hierarchy, "builtin": false,
        }));
    }
    Ok(Json(ApiResp::ok(json!({ "dimensions": dims }))))
}

/// 维度 key 定位请求。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DimEntriesReq {
    /// 路由维度 key（org / 注册的自定义维度）。
    dim_key: String,
}

/// POST /dimensions/entries —— 列某维度字典的条目（RD2，维度条目选择器）。
/// org → 组织树；其余 → 按注册的 DimSpec 直读。
#[utoipa::path(
    post,
    path = "/api/flow/v1/dimensions/entries",
    tag = "子流程路由",
    summary = "某维度条目列表（维度值选择器）",
    request_body(content = DimEntriesReq, description = "{dimKey}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn list_dimension_entries(
    Json(req): Json<DimEntriesReq>,
) -> Result<Json<ApiResp<Value>>> {
    let dim_key = req.dim_key.clone();
    let rt = flow().await?;
    let entries = if dim_key == "org" {
        rt.binding_store.list_orgs().await.map_err(msg_err)?
    } else {
        let reg = rt
            .dimension_specs
            .iter()
            .find(|d| d.dim_key == dim_key)
            .ok_or_else(|| crate::resp::biz_err(format!("未注册的路由维度: {dim_key}")))?;
        rt.binding_store
            .list_dim_entries(&reg.spec, &reg.name_col, reg.parent_col.as_deref())
            .await
            .map_err(msg_err)?
    };
    let items: Vec<Value> = entries
        .iter()
        .map(|o| json!({ "id": o.id, "name": o.name, "parentId": o.parent_id, "path": o.path }))
        .collect();
    Ok(Json(ApiResp::ok(json!({ "dimKey": dim_key, "entries": items }))))
}

/// 子流程绑定列表请求。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SubflowBindingsReq {
    /// 逻辑子流程 key（= callActivity cmx:calledKey）。
    called_key: String,
}

/// POST /subflow-bindings/list —— 列某逻辑子流程 key 的全部维度绑定（含默认兜底），带维度取值展示名。
#[utoipa::path(
    post,
    path = "/api/flow/v1/subflow-bindings/list",
    tag = "子流程路由",
    summary = "某逻辑子流程 key 的全部维度绑定",
    request_body(content = SubflowBindingsReq, description = "{calledKey}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn list_subflow_bindings(
    Json(req): Json<SubflowBindingsReq>,
) -> Result<Json<ApiResp<Value>>> {
    let called_key = req.called_key.clone();
    let rt = flow().await?;
    let list = rt
        .binding_store
        .list_by_key(&called_key)
        .await
        .map_err(msg_err)?;
    let items: Vec<Value> = list.iter().map(binding_view).collect();
    Ok(Json(ApiResp::ok(
        json!({ "calledKey": called_key, "bindings": items }),
    )))
}

fn binding_view(b: &cmx_flow_store_pg::SubflowBinding) -> Value {
    json!({
        "id": b.id,
        "calledKey": b.called_key,
        "dimKey": b.dim_key,
        "dimValue": b.dim_value,
        "dimValueName": b.dim_value_name,
        // 兼容旧前端：org 维度仍暴露 orgId/orgName 别名。
        "orgId": if b.dim_key == "org" { b.dim_value.clone() } else { None },
        "orgName": if b.dim_key == "org" { b.dim_value_name.clone() } else { None },
        "targetKey": b.target_definition_key,
        "enabled": b.enabled,
        "remark": b.remark,
        "isDefault": b.dim_value.is_none(),
    })
}

/// upsert 绑定请求。dimValue 为空/缺省 = 该维度默认兜底绑定。兼容旧 orgId 字段。
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct UpsertBindingReq {
    /// 逻辑子流程 key（= callActivity cmx:calledKey）。
    called_key: String,
    /// 路由维度 key（缺省 "org"，向后兼容）。
    #[serde(default)]
    dim_key: Option<String>,
    /// 维度取值（None/空 → 该维度默认兜底绑定）。
    #[serde(default)]
    dim_value: Option<String>,
    /// 【兼容】旧字段：等价 dim_key="org" 时的 dim_value。
    #[serde(default)]
    org_id: Option<String>,
    /// 目标子流程定义 key。
    target_key: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    remark: Option<String>,
}

/// POST /subflow-bindings/save —— upsert 一条维度绑定（同 called_key+dim_key+dim_value 视为一条）。
/// id 派生自三元组（幂等）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/subflow-bindings/save",
    tag = "子流程路由",
    summary = "upsert 维度绑定（called_key+dim_key+dim_value 幂等）",
    request_body(content = UpsertBindingReq, description = "{calledKey, dimKey?, dimValue?, orgId?, targetKey, enabled?, remark?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn upsert_subflow_binding(
    Json(req): Json<UpsertBindingReq>,
) -> Result<Json<ApiResp<Value>>> {
    // X2-4（S-06）：绑定决定 called_key 路由到哪个 target——是影响运行路由的写操作，
    // 与定义/表单同门槛（006）；called_key 与 target_key 双资源校验（两者都可撞名互覆）。
    ensure_write_access(&req.called_key, "保存子流程绑定")?;
    ensure_write_access(&req.target_key, "保存子流程绑定")?;
    let rt = flow().await?;
    let dim_key = req.dim_key.as_deref().filter(|s| !s.is_empty()).unwrap_or("org");
    // 维度取值：优先 dimValue；缺省回退旧 orgId（仅 org 维度语义）。空串归一为 None（兜底）。
    let dim_value = req
        .dim_value
        .as_deref()
        .or(req.org_id.as_deref())
        .filter(|s| !s.is_empty());
    let id = binding_id(&req.called_key, dim_key, dim_value);
    rt.binding_store
        .upsert(
            &id,
            &req.called_key,
            dim_key,
            dim_value,
            &req.target_key,
            req.enabled,
            req.remark.as_deref(),
        )
        .await
        .map_err(msg_err)?;
    Ok(Json(ApiResp::ok(json!({ "id": id }))))
}

/// 从 called_key + dim_key + dim_value 派生稳定绑定 id（非加密，仅去重定位用）。
fn binding_id(called_key: &str, dim_key: &str, dim_value: Option<&str>) -> String {
    let raw = format!("{called_key}|{dim_key}|{}", dim_value.unwrap_or("__default__"));
    // 简单 FNV-1a，避免引 uuid/sha 依赖；碰撞面为同库同 key，可忽略。
    let mut h: u64 = 0xcbf29ce484222325;
    for byte in raw.as_bytes() {
        h ^= *byte as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("sb_{h:016x}")
}

/// 绑定删除请求。
#[derive(Deserialize, utoipa::ToSchema)]
pub struct BindingIdReq {
    /// 绑定 id（sb_ 前缀派生散列）。
    id: String,
}

/// POST /subflow-bindings/delete —— 删除一条绑定（按 id）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/subflow-bindings/delete",
    tag = "子流程路由",
    summary = "删除一条绑定（运维闸）",
    request_body(content = BindingIdReq, description = "{id}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn delete_subflow_binding(
    Json(req): Json<BindingIdReq>,
) -> Result<Json<ApiResp<Value>>> {
    let id = req.id.clone();
    // X2-4（S-06）：绑定 id 是派生散列无法反解资源键——删除挂干预闸（用户须 flow-admin；
    // upsert 侧已有 called_key/target_key 双资源闸，删除不能再制造跨系统路由）。
    ensure_ops_access("删除子流程绑定")?;
    let rt = flow().await?;
    rt.binding_store.delete(&id).await.map_err(msg_err)?;
    Ok(Json(ApiResp::ok(json!({ "deleted": id }))))
}

// ————————————————————— 授权闸单测（018） —————————————————————
// 纯函数矩阵：tenant::scope 注入身份，无 DB / 无服务器（HTTP 拒绝路径另见 tests/http_guard_test.rs）。

#[cfg(test)]
mod authz_tests {
    use super::*;
    use crate::tenant::{self, TenantCtx};

    fn ctx(user: Option<&str>, roles: &[&str]) -> TenantCtx {
        let mut c =
            TenantCtx::new("default").with_roles(roles.iter().map(|s| s.to_string()).collect());
        c.user = user.map(str::to_string);
        c
    }

    fn err_msg<T: std::fmt::Debug>(r: Result<T>) -> String {
        r.err().map(|e| e.to_string()).unwrap_or_default()
    }

    /// ensure_write_access 三态：用户身份须 flow-admin；系统身份须落 `<system>_` 命名空间；
    /// 无身份（off / legacy key）放行（两阶段过渡）。
    #[tokio::test]
    async fn write_access_matrix() {
        // 无角色用户 → FLOW_ADMIN_REQUIRED
        let r = tenant::scope(ctx(Some("u1"), &[]), async {
            ensure_write_access("mdm_cr", "保存流程草稿")
        })
        .await;
        assert!(err_msg(r).contains("FLOW_ADMIN_REQUIRED"));

        // flow-admin 用户 → 放行（资源 key 不受命名空间约束——用户走角色闸）
        let r = tenant::scope(ctx(Some("u1"), &["flow-admin"]), async {
            ensure_write_access("任意key", "保存流程草稿")
        })
        .await;
        assert!(r.is_ok(), "{}", err_msg(r));

        // 系统身份 + key 不带 `<system>_` 前缀 → NAMESPACE_MISMATCH（跨系统撞名护栏）
        let c = ctx(None, &["service"]).with_system(Some("mdm".into()));
        let r = tenant::scope(c, async { ensure_write_access("other_cr", "发布流程定义") }).await;
        assert!(err_msg(r).contains("NAMESPACE_MISMATCH"));

        // 系统身份 + 前缀匹配 → 放行
        let c = ctx(None, &["service"]).with_system(Some("mdm".into()));
        let r = tenant::scope(c, async { ensure_write_access("mdm_cr", "发布流程定义") }).await;
        assert!(r.is_ok(), "{}", err_msg(r));

        // 无身份 → 放行
        let r = tenant::scope(ctx(None, &[]), async {
            ensure_write_access("x", "删除流程定义版本")
        })
        .await;
        assert!(r.is_ok(), "{}", err_msg(r));
    }

    /// effective_query_user：服务端身份优先——不一致拒绝（非 admin）；flow-admin 真代查；
    /// 无服务身份沿用 query 自报（off / 纯 key 显式形态）。
    #[tokio::test]
    async fn effective_query_user_matrix() {
        // 无服务身份：query 缺省 → None；有值 → 原样
        let r = tenant::scope(ctx(None, &[]), async { effective_query_user(None) }).await;
        assert_eq!(r.unwrap(), None);
        let r = tenant::scope(ctx(None, &[]), async { effective_query_user(Some("u2")) }).await;
        assert_eq!(r.unwrap().as_deref(), Some("u2"));

        // 服务身份 u1：query 一致 / 缺省 → u1
        let r =
            tenant::scope(ctx(Some("u1"), &[]), async { effective_query_user(Some("u1")) }).await;
        assert_eq!(r.unwrap().as_deref(), Some("u1"));
        let r = tenant::scope(ctx(Some("u1"), &[]), async { effective_query_user(None) }).await;
        assert_eq!(r.unwrap().as_deref(), Some("u1"));

        // 服务身份 u1 + query u2（非 admin）→ IDENTITY_MISMATCH（消「传谁查谁」枚举面）
        let r =
            tenant::scope(ctx(Some("u1"), &[]), async { effective_query_user(Some("u2")) }).await;
        assert!(err_msg(r).contains("IDENTITY_MISMATCH"));

        // flow-admin + query u2 → 真代查（X2-3b）
        let r = tenant::scope(ctx(Some("boss"), &["flow-admin"]), async {
            effective_query_user(Some("u2"))
        })
        .await;
        assert_eq!(r.unwrap().as_deref(), Some("u2"));
    }

    /// ensure_definition_allowed：结构化 key 声明白名单后发起必须命中；空白名单不限。
    #[tokio::test]
    async fn definition_allowed_matrix() {
        let c = ctx(None, &["service"]).with_allowed_definition_keys(vec!["mdm_cr".into()]);
        let r = tenant::scope(c.clone(), async { ensure_definition_allowed("mdm_cr") }).await;
        assert!(r.is_ok(), "{}", err_msg(r));
        let r = tenant::scope(c, async { ensure_definition_allowed("other") }).await;
        assert!(err_msg(r).contains("DEFINITION_NOT_ALLOWED"));
        // legacy key（空白名单）→ 不限
        let r = tenant::scope(ctx(None, &[]), async { ensure_definition_allowed("any") }).await;
        assert!(r.is_ok(), "{}", err_msg(r));
    }

    /// require_actor_matches / ensure_delegation_valid：body 冒名拒绝（admin 豁免、无身份放行）；
    /// 坏委托令牌 fail-close。
    #[tokio::test]
    async fn actor_and_delegation_gates() {
        // 服务身份 u1 以 u2 名义执行 → IDENTITY_MISMATCH
        let r = tenant::scope(ctx(Some("u1"), &[]), async {
            require_actor_matches("u2", "审批")
        })
        .await;
        assert!(err_msg(r).contains("IDENTITY_MISMATCH"));
        // flow-admin 豁免；无身份放行
        let r = tenant::scope(ctx(Some("boss"), &["flow-admin"]), async {
            require_actor_matches("u2", "审批")
        })
        .await;
        assert!(r.is_ok(), "{}", err_msg(r));
        let r =
            tenant::scope(ctx(None, &[]), async { require_actor_matches("u2", "审批") }).await;
        assert!(r.is_ok(), "{}", err_msg(r));

        // 坏委托令牌 → DELEGATION_TOKEN_INVALID（动作端点 fail-close）
        let mut c = ctx(Some("u1"), &[]);
        c.delegation_failed = true;
        let r = tenant::scope(c, async { ensure_delegation_valid() }).await;
        assert!(err_msg(r).contains("DELEGATION_TOKEN_INVALID"));
        let r = tenant::scope(ctx(Some("u1"), &[]), async { ensure_delegation_valid() }).await;
        assert!(r.is_ok(), "{}", err_msg(r));
    }
}
