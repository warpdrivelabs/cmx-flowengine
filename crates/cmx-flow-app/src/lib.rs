//! cmx-flow-app —— cmx-flow 流程引擎的**平台中立应用层**（抽核，方案 §5「一芯」）。
//!
//! 聚合：引擎单例（[`engine`]）+ 业务集成表（[`biz_link`]）+ 视图组装（[`views`]）+
//! 响应信封（[`resp`]，自持不借 cmx-api）+ 全部 axum handler（[`handlers`]）+ 路由表
//! [`route_defs`]。
//!
//! **一芯三壳**：本 crate 是「芯」。handler 丢弃了原来绑定不用的
//! `State/CmxSvrContext` 两提取器，故与宿主 AppState 类型无关——[`flow_routes::<S>()`] 对
//! 任意 state 泛型 `S` 成立：
//!   - 平台壳 `cmx-flow-api`（cmx-container 内）：`flow_routes::<cmx_api::CmxAppState>()`；
//!   - 独立壳 `cmx-flow-server`（本 workspace）：`flow_routes::<()>()`。
//! 两壳复用同一 handler + 同一路由表，**零业务漂移**。
//!
//! # 路由契约（R3 · 技术债 016 全量收敛）
//!
//! 全部路由出自 [`route_defs`] 单一真源（路由注册与 [`openapi`] 派生共用，不再两套手工
//! 维护），并满足硬约束（`api_contract` 单测常驻守护）：
//!   - **零可变路径段**——资源标识一律走 body（`POST + JSON body`）；
//!   - **零 DELETE / PUT / PATCH**——删除也是 `POST /资源/delete`；
//!   - **GET 例外清单**——仅 `/metrics`（Prometheus 惯例）与 SSE 端点 `/events`、
//!     `/design/collab`（EventSource 只能 GET，技术限制）。

pub mod approval;
pub mod auth;
pub mod ops;
pub mod biz_link;
pub mod collab;
pub mod conditions;
pub mod dashboard;
pub mod decisions;
pub mod def_invalidate;
pub mod engine;
pub mod events;
pub mod event_admin;
pub mod event_outbox;
pub mod event_store;
pub mod handlers;
pub mod identity;
pub mod module;
pub mod observe;
pub mod openapi;
pub mod publish_gate;
pub mod resp;
pub mod simulate;
pub mod sse;
pub mod stats;
pub mod tenancy;
pub mod tenant;
pub mod views;

pub use auth::auth as auth_middleware;
/// 004 小项 fail-fast：启动期预热认证配置（auth.mode 缺失/非法即在启动阶段 panic）。
pub use auth::auth_config_warmup;
pub use observe::observe as observe_middleware;
pub use engine::{
    FLOW_DB_ID, default_flow_db_id, FlowRuntime, IAM_DB_ID, current_flow_db_id, flow, flow_for_tenant,
    spawn_async_job_poller, spawn_delivery_retention, spawn_event_delivery_poller,
    spawn_incident_retry, spawn_timer_poller,
};
pub use resp::{ApiResp, FlowError, Result};
pub use tenant::{TenantCtx, current_tenant, current_user, identity_snapshot};
// 路由装配契约与组合器（真源 cmx-engine-kit；bin 组合根经本 crate 引用，免加依赖）。
pub use cmx_engine_kit::routes::{ModuleRoutes, ModuleSet};
pub use module::{FlowCoreModule, FlowV1Module};

use axum::Router;
use axum::routing::{get, post, MethodRouter};

/// 流程模块全部路由，**旧前缀 `/flow/*`**（兼容既有前端/平台壳，零回归）。
///
/// 对任意 state 泛型 `S`（`Clone + Send + Sync + 'static`）成立，故平台壳（`S = CmxAppState`）
/// 与独立壳（`S = ()`）复用同一份路由 + handler。
pub fn flow_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new().nest("/flow", flow_routes_inner::<S>())
}

/// 流程模块全部路由，**v1 正式契约前缀 `/flow/v1/*`**（S3 headless）。
///
/// 与 [`flow_routes`] 同一张路由表 + handler，只是前缀不同——第三方据此稳定集成，破坏性变更进 v2。
/// 额外挂 v1 专属端点（SSE 事件流 / 票据 / 设计器协同，见 [`v1_extra_defs`]）。
pub fn flow_routes_v1<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    // v1 专属端点（SSE/票据/协同）须与主表同挂 /flow/v1 前缀下——merge 进 inner 后整体 nest，
    // 不能 merge 到外层根（否则挂成 /events、/design/* 顶层路径——E2E 调用面验证抓出过的层级 bug）。
    Router::new().nest("/flow/v1", flow_routes_inner::<S>().merge(v1_extras::<S>()))
}

/// 单条路由定义——**路由表与 OpenAPI 文档的唯一真源**（R3：路由注册与文档派生共用一份
/// 数据，杜绝两套手工维护漂移）。
pub struct RouteDef<S> {
    /// HTTP 方法（枚举无 Delete/Put/Patch——结构性排除，见 `api_contract` 单测）。
    pub method: RouteMethod,
    /// 路径（相对 `/flow` 或 `/flow/v1` 前缀；零可变段）。
    pub path: &'static str,
    /// OpenAPI tag（模块分组，中文名）。
    pub tag: &'static str,
    /// 一句话摘要（OpenAPI summary；详细行为见各 handler 文档注释）。
    pub summary: &'static str,
    /// 请求体字段提示（camelCase 字段名；空串 = 无 body 端点）。OpenAPI requestBody 描述呈现。
    pub body: &'static str,
    /// 方法路由（handler 绑定）。
    pub mr: MethodRouter<S>,
}

/// 路由方法（无 Delete/Put/Patch 变体——收敛后接口面结构性排除）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RouteMethod {
    /// 读端点（仅例外清单允许：/metrics 与 SSE）。
    Get,
    /// 全部业务端点（读写在 POST + JSON body 上统一）。
    Post,
}

/// 路由表本体（路径相对前缀，不含 `/flow`）。由 [`flow_routes`]/[`flow_routes_v1`] 各自 nest 加前缀。
///
/// 命名规范：`资源/动作`（list=全量列表 / query=过滤分页 / detail=单条 / save=upsert /
/// delete=删除 / 其余为领域动词）；资源标识与过滤参数一律进 body 结构体。
fn route_defs<S>() -> Vec<RouteDef<S>>
where
    S: Clone + Send + Sync + 'static,
{
    use handlers as h;
    vec![
        // —— 审批定义（P0：组织 × 流程维度配置；全族 ops 权限） ——
        RouteDef { method: RouteMethod::Post, path: "/approval-defs/orgs", tag: "审批定义", summary: "组织扁平行列表（组树用）", mr: post(crate::approval::list_approval_orgs), body: "" },
        RouteDef { method: RouteMethod::Post, path: "/approval-defs/flows", tag: "审批定义", summary: "已发布流程列表（关键字过滤 + 任一组织配置徽标）", mr: post(crate::approval::list_approval_flows), body: "{keyword?}" },
        RouteDef { method: RouteMethod::Post, path: "/approval-defs/detail", tag: "审批定义", summary: "取 (defKey, orgId) 激活（或指定历史）版本内容", mr: post(crate::approval::approval_detail), body: "{defKey, orgId, version?}" },
        RouteDef { method: RouteMethod::Post, path: "/approval-defs/coverage", tag: "审批定义", summary: "继承解析预览：每节点生效配置来自哪个组织", mr: post(crate::approval::approval_coverage), body: "{defKey, orgId}" },
        RouteDef { method: RouteMethod::Post, path: "/approval-defs/startable", tag: "审批定义", summary: "发起预览（双口径：orgId→逐节点 / 缺省→任一组织 EXISTS）", mr: post(crate::approval::approval_startable), body: "{defKey, orgId?}" },
        RouteDef { method: RouteMethod::Post, path: "/approval-defs/save", tag: "审批定义", summary: "保存（整体新版本+激活；服务端身份审计）", mr: post(crate::approval::approval_save), body: "{defKey, orgId, content:{nodes}, note?}" },
        RouteDef { method: RouteMethod::Post, path: "/approval-defs/versions/list", tag: "审批定义", summary: "修改记录（版本列表即审计视图）", mr: post(crate::approval::approval_versions_list), body: "{defKey, orgId}" },
        RouteDef { method: RouteMethod::Post, path: "/approval-defs/versions/activate", tag: "审批定义", summary: "激活历史版本（回滚）", mr: post(crate::approval::approval_activate_version), body: "{defKey, orgId, version}" },
        RouteDef { method: RouteMethod::Post, path: "/approval-defs/delete", tag: "审批定义", summary: "删除该组织对该流程的审批定义", mr: post(crate::approval::approval_delete), body: "{defKey, orgId}" },
        RouteDef { method: RouteMethod::Post, path: "/approval-defs/dangling", tag: "审批定义", summary: "悬空对账（组织树已删除但配置残留）", mr: post(crate::approval::approval_dangling), body: "" },
        RouteDef { method: RouteMethod::Post, path: "/tasks/removesign", tag: "任务", summary: "减签（P0/D5：减某人+连带其下游，恢复被挂起任务；reason 必填）", mr: post(h::remove_sign_task), body: "{taskId, instanceId, fromUser, toUser, reason}" },
        // —— 定义（设计器：草稿/发布/装载） ——
        RouteDef { method: RouteMethod::Post, path: "/definitions/list", tag: "定义", summary: "引擎已装载定义列表（画图用）", mr: post(h::get_definitions), body: "" },
        RouteDef { method: RouteMethod::Post, path: "/design/definitions", tag: "定义", summary: "设计器定义列表（草稿+已发布，含版本序列）", mr: post(h::list_design_definitions), body: "" },
        RouteDef { method: RouteMethod::Post, path: "/definitions/draft", tag: "定义", summary: "存草稿（试编译校验）", mr: post(h::save_definition_draft), body: "{key, name, domain?, application?, module?, category?, bpmnXml, note?}" },
        RouteDef { method: RouteMethod::Post, path: "/definitions/validate", tag: "定义", summary: "校验 BPMN XML（不落库）", mr: post(h::validate_definition), body: "{xml}" },
        RouteDef { method: RouteMethod::Post, path: "/definitions/simulate", tag: "定义", summary: "设计态模拟试跑（路径/分支/办理人/决策，无持久实例）", mr: post(simulate::simulate_definition), body: "{bpmnXml? | key?+version?, variables?, decisionInputs?…}" },
        RouteDef { method: RouteMethod::Post, path: "/definitions/detail", tag: "定义", summary: "定义详情（含 BPMN XML 与版本序列；version 看历史）", mr: post(h::get_definition_detail), body: "{key, version?}" },
        RouteDef { method: RouteMethod::Post, path: "/definitions/variables", tag: "定义", summary: "定义变量声明 + 摊平路径列表（设计器下拉）", mr: post(h::get_definition_variables), body: "{key, version?}" },
        RouteDef { method: RouteMethod::Post, path: "/definitions/variables/validate", tag: "定义", summary: "校验变量声明 shape", mr: post(h::validate_definition_variables), body: "{schema: VarDecl[]}" },
        RouteDef { method: RouteMethod::Post, path: "/definitions/publish", tag: "定义", summary: "发布（版本+1，热装载即时生效）", mr: post(h::publish_definition), body: "{key, note?, publishedBy?}" },
        RouteDef { method: RouteMethod::Post, path: "/definitions/versions/list", tag: "定义", summary: "版本列表（版本号降序）", mr: post(h::list_definition_versions), body: "{key}" },
        RouteDef { method: RouteMethod::Post, path: "/definitions/versions/activate", tag: "定义", summary: "激活指定版本（对标报表设默认版本）", mr: post(h::activate_definition_version), body: "{key, version}" },
        RouteDef { method: RouteMethod::Post, path: "/definitions/versions/delete", tag: "定义", summary: "删除历史版本（不能删当前生效版本）", mr: post(h::delete_definition_version), body: "{key, version}" },
        // —— 实例（运行态） ——
        RouteDef { method: RouteMethod::Post, path: "/instances/start", tag: "实例", summary: "起实例（definitionKey 必传；可带 bizLink 绑单据）", mr: post(h::start_instance), body: "{definitionKey, businessKey?, orgId?, dimensions?, variables?, bizLink?}" },
        RouteDef { method: RouteMethod::Post, path: "/instances/query", tag: "实例", summary: "实例清单分页查询（过滤/分页；服务端身份口径）", mr: post(ops::query_instances), body: "{definitionKey?, state?, initiator?, keyword?, page?, pageSize?}" },
        RouteDef { method: RouteMethod::Post, path: "/instances/detail", tag: "实例", summary: "实例详情/轨迹", mr: post(h::get_instance), body: "{id}" },
        RouteDef { method: RouteMethod::Post, path: "/instances/children", tag: "实例", summary: "子实例列表（M5.1）", mr: post(h::get_children), body: "{id}" },
        RouteDef { method: RouteMethod::Post, path: "/instances/activities", tag: "实例", summary: "活动历史（A6：节点停留时段，升序）", mr: post(h::get_instance_activities), body: "{id}" },
        RouteDef { method: RouteMethod::Post, path: "/instances/cancel", tag: "实例", summary: "撤单/取消（发起人方可）", mr: post(h::cancel_instance), body: "{id, reason?}" },
        RouteDef { method: RouteMethod::Post, path: "/instances/withdraw", tag: "实例", summary: "撤回/取回（发起人拉回发起处重交）", mr: post(h::withdraw_instance), body: "{id, user, reason?}" },
        RouteDef { method: RouteMethod::Post, path: "/instances/withdrawable", tag: "实例", summary: "是否可撤回查询（取回按钮点亮/置灰）", mr: post(h::get_withdrawable), body: "{id, user}" },
        RouteDef { method: RouteMethod::Post, path: "/instances/retry-incident", tag: "实例", summary: "重试 incident（异常令牌重激活）", mr: post(h::retry_incident), body: "{id, variables?}" },
        RouteDef { method: RouteMethod::Post, path: "/instances/set-variables", tag: "实例", summary: "运维改变量（修数据后可再 retry-incident）", mr: post(h::set_instance_variables), body: "{id, variables}" },
        RouteDef { method: RouteMethod::Post, path: "/instances/suspend", tag: "实例", summary: "挂起实例（运维闸）", mr: post(h::suspend_instance), body: "{id}" },
        RouteDef { method: RouteMethod::Post, path: "/instances/resume", tag: "实例", summary: "恢复实例（运维闸）", mr: post(h::resume_instance), body: "{id}" },
        RouteDef { method: RouteMethod::Post, path: "/instances/jump", tag: "实例", summary: "自由跳转（令牌强制移到指定节点；运维闸）", mr: post(h::jump_instance), body: "{id, targetBpmnId, reason?}" },
        RouteDef { method: RouteMethod::Post, path: "/instances/migrate", tag: "实例", summary: "执行实例迁移（A9：节点映射迁到新定义版本）", mr: post(h::migrate_instance), body: "{instanceId, targetDefinitionKey, activityMappings?}" },
        RouteDef { method: RouteMethod::Post, path: "/instances/migrate/validate", tag: "实例", summary: "迁移计划干运行校验（A9，不改数据）", mr: post(h::validate_migration), body: "{instanceId, targetDefinitionKey, activityMappings?}" },
        RouteDef { method: RouteMethod::Post, path: "/instances/variables", tag: "实例", summary: "读实例变量（办理态拉流程上下文）", mr: post(h::get_instance_variables), body: "{id}" },
        RouteDef { method: RouteMethod::Post, path: "/instances/variables/history", tag: "实例", summary: "变量变更历史（时间正序）", mr: post(h::get_instance_var_history), body: "{id, limit?}" },
        RouteDef { method: RouteMethod::Post, path: "/instances/biz", tag: "实例", summary: "实例绑定的单据坐标", mr: post(h::get_instance_biz), body: "{id}" },
        RouteDef { method: RouteMethod::Post, path: "/instances/comments", tag: "实例", summary: "审批意见历史（表单审批区）", mr: post(h::get_instance_comments), body: "{id}" },
        RouteDef { method: RouteMethod::Post, path: "/biz/instances", tag: "实例", summary: "业务单据 → 关联实例（业务列表页显示审批中）", mr: post(h::get_biz_instances), body: "{bizTable, bizId}" },
        RouteDef { method: RouteMethod::Post, path: "/admin/var-history/sweep", tag: "实例", summary: "变量历史 TTL 归档清理（运维）", mr: post(h::sweep_var_history), body: "{days?}" },
        // —— 表单注册表 + 发起态（F4） ——
        RouteDef { method: RouteMethod::Post, path: "/forms/query", tag: "表单", summary: "表单绑定列表（设计器选 formKey）", mr: post(h::list_form_bindings), body: "" },
        RouteDef { method: RouteMethod::Post, path: "/forms/save", tag: "表单", summary: "upsert 表单绑定（写闸 + kind 校验）", mr: post(h::save_form_binding), body: "{formKey, kind, nativePage?, nativeView?, htmlPage?, bizTable?, workspaceNode?, console?…}" },
        RouteDef { method: RouteMethod::Post, path: "/forms/detail", tag: "表单", summary: "取单条表单绑定（formKey → 页坐标）", mr: post(h::get_form_binding), body: "{formKey}" },
        RouteDef { method: RouteMethod::Post, path: "/forms/delete", tag: "表单", summary: "删除表单绑定（被定义引用则拒绝）", mr: post(h::delete_form_binding), body: "{formKey}" },
        RouteDef { method: RouteMethod::Post, path: "/startable", tag: "表单", summary: "可发起流程列表（含 startFormKey）", mr: post(h::list_startable_definitions), body: "" },
        // —— 任务 + 待办中心 ——
        RouteDef { method: RouteMethod::Post, path: "/tasks/my", tag: "待办", summary: "我的待办（todo/claimable/all，跨实例聚合）", mr: post(h::get_my_tasks), body: "{assignee, kind?(todo|claimable|all), keyword?, definitionKey?, nodeBpmnId?, page?, pageSize?}" },
        RouteDef { method: RouteMethod::Post, path: "/todos/initiated", tag: "待办", summary: "我发起的（分页）", mr: post(h::get_initiated), body: "{user?, keyword?, definitionKey?, nodeBpmnId?, state?, page?, pageSize?}" },
        RouteDef { method: RouteMethod::Post, path: "/todos/cc", tag: "待办", summary: "抄送我的（分页）", mr: post(h::get_cc_todos), body: "{user?, keyword?, definitionKey?, nodeBpmnId?, state?, page?, pageSize?}" },
        RouteDef { method: RouteMethod::Post, path: "/todos/done", tag: "待办", summary: "我已办（分页）", mr: post(h::get_done_todos), body: "{user?, keyword?, definitionKey?, nodeBpmnId?, state?, page?, pageSize?}" },
        RouteDef { method: RouteMethod::Post, path: "/todos/filters", tag: "待办", summary: "待办中心筛选器选项（定义/状态聚合）", mr: post(h::get_todo_filters), body: "" },
        RouteDef { method: RouteMethod::Post, path: "/tasks/complete", tag: "待办", summary: "办结任务（变量合并 + 意见留痕 + 事件）", mr: post(h::complete_task), body: "{taskId, instanceId, variables?, decision?, comment?, operator?}" },
        RouteDef { method: RouteMethod::Post, path: "/tasks/reject", tag: "待办", summary: "退回/驳回（可指定目标节点）", mr: post(h::reject_task), body: "{taskId, instanceId, fromUser?, targetBpmnId?, reason?, variables?}" },
        RouteDef { method: RouteMethod::Post, path: "/tasks/reject-targets", tag: "待办", summary: "合法退回目标列表（③ 退回到…选择器）", mr: post(h::get_reject_targets), body: "{taskId, instanceId}" },
        RouteDef { method: RouteMethod::Post, path: "/tasks/claim", tag: "待办", summary: "认领候选任务", mr: post(h::claim_task), body: "{taskId, instanceId, userId}" },
        RouteDef { method: RouteMethod::Post, path: "/tasks/transfer", tag: "待办", summary: "转办", mr: post(h::transfer_task), body: "{taskId, instanceId, fromUser, toUser, reason?}" },
        RouteDef { method: RouteMethod::Post, path: "/tasks/delegate", tag: "待办", summary: "委派", mr: post(h::delegate_task), body: "{taskId, instanceId, fromUser, toUser, reason?}" },
        RouteDef { method: RouteMethod::Post, path: "/tasks/addsign", tag: "待办", summary: "加签（前/后）", mr: post(h::add_sign_task), body: "{taskId, instanceId, fromUser, toUser, before?, reason?}" },
        RouteDef { method: RouteMethod::Post, path: "/tasks/urge", tag: "待办", summary: "催办当前办理人", mr: post(h::urge_task), body: "{taskId, instanceId, fromUser?, message?}" },
        RouteDef { method: RouteMethod::Post, path: "/messages/correlate", tag: "待办", summary: "相关消息（外部回调唤醒等待中的流程，A4）", mr: post(h::correlate_message), body: "{messageName, instanceId?, correlationKey?, variables?}" },
        // —— 抄送 / 定时器 / 用户 ——
        RouteDef { method: RouteMethod::Post, path: "/cc", tag: "待办", summary: "抄送我的列表（unread 过滤）", mr: post(h::list_cc), body: "{user, unread?}" },
        RouteDef { method: RouteMethod::Post, path: "/cc/read", tag: "待办", summary: "标记一条抄送已读", mr: post(h::mark_cc_read), body: "{ccId}" },
        RouteDef { method: RouteMethod::Post, path: "/users", tag: "待办", summary: "IAM 用户搜索（keyword + limit，防通讯录枚举）", mr: post(h::list_users), body: "{keyword?, limit?}" },
        RouteDef { method: RouteMethod::Post, path: "/timers/trigger", tag: "实例", summary: "手动立即检查到期定时器（M2.5）", mr: post(h::trigger_timers), body: "" },
        // —— 外部 worker：异步 Job 执行器（P1；SKIP LOCKED 集群安全） ——
        RouteDef { method: RouteMethod::Post, path: "/async-jobs/acquire", tag: "异步作业", summary: "worker 抢占一批异步作业（SKIP LOCKED 集群安全）", mr: post(h::acquire_async_jobs), body: "{workerId, topic?, lockSecs?, limit?}" },
        RouteDef { method: RouteMethod::Post, path: "/async-jobs/complete", tag: "异步作业", summary: "作业完成回调（写回变量，推进令牌）", mr: post(h::complete_async_job), body: "{jobId, variables?}" },
        RouteDef { method: RouteMethod::Post, path: "/async-jobs/fail", tag: "异步作业", summary: "作业失败回调（重试-1；耗尽转 Incident）", mr: post(h::fail_async_job), body: "{jobId, error?}" },
        RouteDef { method: RouteMethod::Post, path: "/external-worker/jobs/acquire", tag: "异步作业", summary: "外部 Worker 按 topic 拉取（A7；topic 必传）", mr: post(h::acquire_external_worker_jobs), body: "{workerId, topic, lockSecs?, limit?}" },
        // —— 死信队列（P2；Job 重试耗尽的托底，运维台可见可重投可删除） ——
        RouteDef { method: RouteMethod::Post, path: "/dead-letter-jobs/list", tag: "异步作业", summary: "死信作业列表（上限 200）", mr: post(h::list_dead_letter_jobs), body: "" },
        RouteDef { method: RouteMethod::Post, path: "/dead-letter-jobs/retry", tag: "异步作业", summary: "重投一条死信作业（运维闸）", mr: post(h::retry_dead_letter_job), body: "{jobId}" },
        RouteDef { method: RouteMethod::Post, path: "/dead-letter-jobs/discard", tag: "异步作业", summary: "丢弃一条死信作业（令牌保持 Incident；运维闸）", mr: post(h::discard_dead_letter_job), body: "{jobId}" },
        // —— 子流程路由（绑定管理 + 维度/条目；RD2 泛化，org 为内建维度） ——
        RouteDef { method: RouteMethod::Post, path: "/orgs", tag: "子流程路由", summary: "组织树（设计器维度选择器）", mr: post(h::list_orgs), body: "" },
        RouteDef { method: RouteMethod::Post, path: "/dimensions", tag: "子流程路由", summary: "可选路由维度（内建 org + 注册维度）", mr: post(h::list_dimensions), body: "" },
        RouteDef { method: RouteMethod::Post, path: "/dimensions/entries", tag: "子流程路由", summary: "某维度条目列表（维度值选择器）", mr: post(h::list_dimension_entries), body: "{dimKey}" },
        RouteDef { method: RouteMethod::Post, path: "/dimensions/ancestors", tag: "子流程路由", summary: "维度层级祖先链（裸 JSON，HttpDimensionResolver 契约）", mr: post(h::get_dimension_ancestors), body: "{dimKey?, dimValue}" },
        RouteDef { method: RouteMethod::Post, path: "/identity/resolve", tag: "子流程路由", summary: "身份解析（②→user/group→user 展开）", mr: post(h::resolve_identity), body: "{kind, value?, initiator?, orgId?…}" },
        RouteDef { method: RouteMethod::Post, path: "/subflow-bindings/save", tag: "子流程路由", summary: "upsert 维度绑定（called_key+dim_key+dim_value 幂等）", mr: post(h::upsert_subflow_binding), body: "{calledKey, dimKey?, dimValue?, orgId?, targetKey, enabled?, remark?}" },
        RouteDef { method: RouteMethod::Post, path: "/subflow-bindings/list", tag: "子流程路由", summary: "某逻辑子流程 key 的全部维度绑定", mr: post(h::list_subflow_bindings), body: "{calledKey}" },
        RouteDef { method: RouteMethod::Post, path: "/subflow-bindings/delete", tag: "子流程路由", summary: "删除一条绑定（运维闸）", mr: post(h::delete_subflow_binding), body: "{id}" },
        // —— 分支条件（可视化构造器后端：求值/语法校验/函数目录，纯函数） ——
        RouteDef { method: RouteMethod::Post, path: "/conditions/eval", tag: "条件", summary: "条件表达式试算（纯函数）", mr: post(conditions::eval), body: "{expr, variables?}" },
        RouteDef { method: RouteMethod::Post, path: "/conditions/validate", tag: "条件", summary: "条件表达式语法校验（纯函数）", mr: post(conditions::validate), body: "{expr}" },
        RouteDef { method: RouteMethod::Post, path: "/conditions/functions", tag: "条件", summary: "内置函数目录（契约驱动前端下拉）", mr: post(conditions::functions), body: "" },
        // —— A3：决策表（注册 + 试算，businessRuleTask 引用） ——
        RouteDef { method: RouteMethod::Post, path: "/decisions/register", tag: "决策", summary: "注册/更新决策表（落库 + 热注册引擎）", mr: post(decisions::register_decision), body: "{table, updatedBy?}" },
        RouteDef { method: RouteMethod::Post, path: "/decisions/list", tag: "决策", summary: "已落库决策表元数据列表", mr: post(decisions::list_decisions), body: "" },
        RouteDef { method: RouteMethod::Post, path: "/decisions/detail", tag: "决策", summary: "取单张决策表全表（查看器渲染网格）", mr: post(decisions::get_decision), body: "{key}" },
        RouteDef { method: RouteMethod::Post, path: "/decisions/delete", tag: "决策", summary: "删除决策表（删库 + 注销内存注册）", mr: post(decisions::delete_decision), body: "{key}" },
        RouteDef { method: RouteMethod::Post, path: "/decisions/evaluate", tag: "决策", summary: "试算：决策表 + 变量 → 命中规则 + 输出", mr: post(decisions::evaluate_decision), body: "{table, variables?}" },
        // —— 内建身份主数据（P0-c：仅 local 模式可写；external 只读/闲置） ——
        RouteDef { method: RouteMethod::Post, path: "/identity/mode", tag: "身份", summary: "探测身份模式（local/external）", mr: post(identity::get_mode), body: "" },
        RouteDef { method: RouteMethod::Post, path: "/identity/list", tag: "身份", summary: "内建身份实体列表（orgs/roles/positions/users）", mr: post(identity::list), body: "{entity}" },
        RouteDef { method: RouteMethod::Post, path: "/identity/upsert", tag: "身份", summary: "upsert 内建身份实体（仅 local 可写）", mr: post(identity::upsert), body: "{entity, data}" },
        RouteDef { method: RouteMethod::Post, path: "/identity/delete", tag: "身份", summary: "软删除内建身份实体（仅 local 可写）", mr: post(identity::delete), body: "{entity, id}" },
        RouteDef { method: RouteMethod::Post, path: "/identity/users/roles", tag: "身份", summary: "设置用户角色集合（全量覆盖）", mr: post(identity::set_user_roles), body: "{userId, roleIds?}" },
        // —— 监控大盘数据源（引擎全状态聚合，根路径大盘轮询） ——
        RouteDef { method: RouteMethod::Post, path: "/stats", tag: "监控", summary: "引擎全状态聚合（大盘数据源）", mr: post(stats::flow_stats), body: "" },
        RouteDef { method: RouteMethod::Post, path: "/analytics/node-timing", tag: "监控", summary: "节点耗时/瓶颈/SLA 分析（A6，基于 hi_task）", mr: post(stats::node_timing), body: "{definitionKey?, slaSecs?}" },
        RouteDef { method: RouteMethod::Post, path: "/stats/detail", tag: "监控", summary: "大盘明细下钻（按维度返回明细行）", mr: post(stats::stats_detail), body: "{dim, key?, limit?}" },
        RouteDef { method: RouteMethod::Post, path: "/clients", tag: "监控", summary: "客户端连接监控（cmx-web-monitor 通用遥测）", mr: post(observe::client_stats), body: "" },
        // —— 事件订阅管理（20260902 重构方案 §五：19 端点） ——
        //    订阅者 9（含 rules/preview 与 rebuild）+ 投递 5（含 stats）+ 分组 3 + 定义分组 2。
        RouteDef { method: RouteMethod::Post, path: "/event-subscribers/query", tag: "事件订阅", summary: "订阅者分页列表（secret 掩码 + 健康度投影）", mr: post(event_admin::query_subscribers), body: "{page?, pageSize?, name?, channel?, active?…}" },
        RouteDef { method: RouteMethod::Post, path: "/event-subscribers/detail", tag: "事件订阅", summary: "订阅者详情（secret 掩码）", mr: post(event_admin::get_subscriber_detail), body: "{id}" },
        RouteDef { method: RouteMethod::Post, path: "/event-subscribers/save", tag: "事件订阅", summary: "新建/更新订阅者（rules 整体校验；掩码回传=沿用旧值）", mr: post(event_admin::save_subscriber), body: "{id?, name, description?, channel, channelConfig, rules, retryMax?, active?…}" },
        RouteDef { method: RouteMethod::Post, path: "/event-subscribers/delete", tag: "事件订阅", summary: "删除订阅者（仅停用态且无待投/死信行可删）", mr: post(event_admin::delete_subscriber), body: "{id}" },
        RouteDef { method: RouteMethod::Post, path: "/event-subscribers/set-active", tag: "事件订阅", summary: "启停订阅者（停用即不再生成投递行）", mr: post(event_admin::set_subscriber_active), body: "{id, active}" },
        RouteDef { method: RouteMethod::Post, path: "/event-subscribers/test", tag: "事件订阅", summary: "测试投递（验证连通与签名；1 分钟 3 次限流）", mr: post(event_admin::test_subscriber), body: "{id}" },
        RouteDef { method: RouteMethod::Post, path: "/event-subscribers/channels", tag: "事件订阅", summary: "可用通道及 channel_config schema", mr: post(event_admin::list_channels), body: "" },
        RouteDef { method: RouteMethod::Post, path: "/event-subscribers/rules/preview", tag: "事件订阅", summary: "规则预演：规则集 → 命中定义清单 + 样例事件命中", mr: post(event_admin::preview_rules), body: "{rules, sampleEvents?…}" },
        RouteDef { method: RouteMethod::Post, path: "/event-subscribers/rebuild", tag: "事件订阅", summary: "缺行补发：终态实例事件按规则重放进投递管线（幂等）", mr: post(event_admin::rebuild_subscriber), body: "{sinceDays?, subscriberIds?…}" },
        RouteDef { method: RouteMethod::Post, path: "/event-deliveries/query", tag: "事件订阅", summary: "投递流水分页（订阅者/状态/定义key/命中规则过滤）", mr: post(event_admin::query_deliveries), body: "{page?, pageSize?, subscriberId?, state?, channel?, definitionKey?, matchedRule?}" },
        RouteDef { method: RouteMethod::Post, path: "/event-deliveries/stats", tag: "事件订阅", summary: "投递统计 KPI（时间窗 + emit 口径成功率）", mr: post(event_admin::delivery_stats), body: "{sinceDays?, subscriberId?…}" },
        RouteDef { method: RouteMethod::Post, path: "/event-deliveries/retry", tag: "事件订阅", summary: "死信重发（DEAD/租约过期 → PENDING）", mr: post(event_admin::retry_deliveries), body: "{ids | filter…}" },
        RouteDef { method: RouteMethod::Post, path: "/event-deliveries/skip", tag: "事件订阅", summary: "死信处置（→ SKIPPED 留痕）", mr: post(event_admin::skip_deliveries), body: "{ids | filter…}" },
        RouteDef { method: RouteMethod::Post, path: "/event-deliveries/purge", tag: "事件订阅", summary: "清理 DONE/SKIPPED 行（beforeDays 默认 7）", mr: post(event_admin::purge_deliveries), body: "{beforeDays?…}" },
        RouteDef { method: RouteMethod::Post, path: "/definition-groups", tag: "事件订阅", summary: "流程分组列表（含每组定义数）", mr: post(event_admin::list_groups), body: "" },
        RouteDef { method: RouteMethod::Post, path: "/definition-groups/save", tag: "事件订阅", summary: "新建/更新分组（排序即改 sortNo）", mr: post(event_admin::save_group), body: "{id?, name, sortNo?, active?…}" },
        RouteDef { method: RouteMethod::Post, path: "/definition-groups/delete", tag: "事件订阅", summary: "删除分组（组内有定义 → 400）", mr: post(event_admin::delete_group), body: "{id}" },
        RouteDef { method: RouteMethod::Post, path: "/definitions/query", tag: "事件订阅", summary: "定义分页列表（key/name/state/groupId 过滤；附分组名）", mr: post(event_admin::query_definitions), body: "{page?, pageSize?, key?, name?, state?, groupId?, ungrouped?…}" },
        RouteDef { method: RouteMethod::Post, path: "/definitions/set-group", tag: "事件订阅", summary: "批量设置定义分组（groupId null = 移出分组）", mr: post(event_admin::set_definition_group), body: "{keys, groupId?}" },
        // —— 运维面（技术债 012/013，批次 6）：jobs/incidents 清单 + Prometheus 指标 ——
        RouteDef { method: RouteMethod::Post, path: "/jobs/query", tag: "运维", summary: "定时器作业清单（跨实例，含租约占用方）", mr: post(ops::query_jobs), body: "{instanceId?, definitionKey?, state?…, page?, pageSize?}" },
        RouteDef { method: RouteMethod::Post, path: "/incidents/query", tag: "运维", summary: "跨实例故障清单（OPEN/RESOLVED 过滤）", mr: post(ops::query_incidents), body: "{state?, instanceId?…, page?, pageSize?}" },
        RouteDef { method: RouteMethod::Get, path: "/metrics", tag: "运维", summary: "Prometheus text 指标（GET 例外：Prometheus 惯例）", mr: get(ops::metrics_endpoint), body: "" },
    ]
}

/// v1 专属端点（仅 `/flow/v1` 前缀挂载）：SSE 事件流 / 一次性票据 / 设计器协同。
fn v1_extra_defs<S>() -> Vec<RouteDef<S>>
where
    S: Clone + Send + Sync + 'static,
{
    vec![
        // SSE 实时事件流（GET 例外：EventSource 无法带 header/只能 GET）。
        RouteDef { method: RouteMethod::Get, path: "/events", tag: "实时", summary: "SSE 生命周期事件流（第三方 UI 增量刷新替轮询）", mr: get(events::sse_events), body: "" },
        // SSE 一次性票据（jwt 模式下 EventSource 无法带 header 的解法；POST 带 header 正常验签）。
        RouteDef { method: RouteMethod::Post, path: "/sse/ticket", tag: "实时", summary: "SSE 一次性票据（EventSource 无法带 header 的解法）", mr: post(sse::issue_ticket), body: "" },
        // 设计器协同 M1（感知层）：协同 SSE + presence（仅 v1）。
        RouteDef { method: RouteMethod::Get, path: "/design/collab", tag: "实时", summary: "设计器协同 SSE（GET 例外：EventSource 限制）", mr: get(collab::collab_sse), body: "" },
        RouteDef { method: RouteMethod::Post, path: "/design/presence/join", tag: "实时", summary: "协同加入（presence 感知）", mr: post(collab::presence_join), body: "{defKey, user}" },
        RouteDef { method: RouteMethod::Post, path: "/design/presence/heartbeat", tag: "实时", summary: "协同心跳续期", mr: post(collab::presence_heartbeat), body: "{defKey, user}" },
        RouteDef { method: RouteMethod::Post, path: "/design/presence/select", tag: "实时", summary: "协同选中上报（他人视角高亮）", mr: post(collab::presence_select), body: "{defKey, user, nodeIds?}" },
        RouteDef { method: RouteMethod::Post, path: "/design/presence/leave", tag: "实时", summary: "协同离开", mr: post(collab::presence_leave), body: "{defKey, user}" },
        RouteDef { method: RouteMethod::Post, path: "/design/op", tag: "实时", summary: "协同操作广播（op 序列化传播）", mr: post(collab::presence_op), body: "{defKey, user, op…}" },
    ]
}

/// 由路由定义表构建 Router（flow 两前缀共用）。
fn defs_to_router<S>(defs: Vec<RouteDef<S>>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    defs.into_iter().fold(Router::new(), |router, d| router.route(d.path, d.mr))
}

/// 主路由表（不含 v1 专属端点）。
fn flow_routes_inner<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    defs_to_router(route_defs::<S>())
}

/// v1 专属端点 Router。
fn v1_extras<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    defs_to_router(v1_extra_defs::<S>())
}

/// 路由契约常驻守护（R3 · 技术债 016 验收标准固化为单测）：
/// ① 零可变路径段（`{`/`}`）；② GET 仅例外清单（/metrics + SSE /events、/design/collab）；
/// ③ 路径唯一（重复注册 axum 会 panic，这里显式断言防患）。
#[cfg(test)]
mod api_contract {
    use super::*;

    /// GET 例外清单（R3 拍板：Prometheus 惯例 + EventSource 技术限制）。
    const GET_ALLOWLIST: &[&str] = &["/metrics", "/events", "/design/collab"];

    #[test]
    fn no_path_variables_and_get_allowlisted() {
        let defs = route_defs::<()>();
        let extras = v1_extra_defs::<()>();
        let mut seen = std::collections::HashSet::new();
        for d in defs.iter().chain(extras.iter()) {
            assert!(!d.path.contains('{') && !d.path.contains('}'),
                "可变路径段违规: {}", d.path);
            assert!(!d.path.ends_with('/'), "路径不能以 / 结尾: {}", d.path);
            assert!(seen.insert((d.method, d.path)), "重复路由: {:?} {}", d.method, d.path);
            if d.method == RouteMethod::Get {
                assert!(GET_ALLOWLIST.contains(&d.path),
                    "GET 例外清单外违规: {}（例外: {:?}）", d.path, GET_ALLOWLIST);
            }
        }
        // 例外清单里的路径确实存在且为 GET（防清单漂移成摆设）。
        for p in GET_ALLOWLIST {
            let hit = defs.iter().chain(extras.iter())
                .find(|d| d.path == *p && d.method == RouteMethod::Get);
            assert!(hit.is_some(), "例外清单路径实际不存在或非 GET: {p}");
        }
    }

    /// OpenAPI 文档必须覆盖路由表全部端点（防新增路由漏登文档）。
    #[test]
    fn openapi_covers_all_routes() {
        let doc = openapi::flow_openapi();
        let defs = route_defs::<()>();
        let extras = v1_extra_defs::<()>();
        let total = defs.len() + extras.len();
        let mut covered = 0usize;
        for d in defs.iter().chain(extras.iter()) {
            let key = format!("/api/flow/v1{}", d.path);
            if doc.paths.paths.iter().any(|(p, _)| *p == key) {
                covered += 1;
            } else {
                panic!("OpenAPI 未覆盖路由: {key}");
            }
        }
        assert_eq!(covered, total, "OpenAPI 端点数与路由表不一致");
    }
}
