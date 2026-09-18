//! cmx-flow-app —— cmx-flow 流程引擎的**平台中立应用层**（抽核，方案 §5「一芯」）。
//!
//! 聚合：引擎单例（[`engine`]）+ 业务集成表（[`biz_link`]）+ 视图组装（[`views`]）+
//! 响应信封（[`resp`]，自持不借 cmx-api）+ 全部 axum handler（[`handlers`]）+ 业务域
//! 路由子表（本文件底部 `*_routes` 系列）。
//!
//! **一芯三壳**：本 crate 是「芯」。handler 丢弃了原来绑定不用的
//! `State/CmxSvrContext` 两提取器，故与宿主 AppState 类型无关——[`flow_routes::<S>()`] 对
//! 任意 state 泛型 `S` 成立：
//!   - 平台壳 `cmx-flow-api`（cmx-container 内）：`flow_routes::<cmx_api::CmxAppState>()`；
//!   - 独立壳 `cmx-flow-server`（本 workspace）：`flow_routes::<()>()`。
//! 两壳复用同一 handler + 同一路由，**零业务漂移**。
//!
//! # 路由契约（R3 · 技术债 016 收敛 → 20260918 注解范式）
//!
//! 路由按业务域拆为经典链式子表（[`flow_routes_inner`] 合并 13 域；[`v1_extras`] 仅挂
//! v1 前缀），handler 侧 `#[utoipa::path]` 注解 + [`openapi`] 的 `#[derive(OpenApi)]`
//! 切片聚合出契约文档，`openapi::api_contract` 单测常驻守护「路由 ↔ 文档」双向一致。
//! 硬约束不变：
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
use axum::routing::{get, post};

/// 流程模块全部路由，**旧前缀 `/flow/*`**（兼容既有前端/平台壳，零回归）。
///
/// 对任意 state 泛型 `S`（`Clone + Send + Sync + 'static`）成立，故平台壳（`S = CmxAppState`）
/// 与独立壳（`S = ()`）复用同一份路由 + handler。**不含 v1 专属端点**（SSE/票据/协同仅
/// 挂 [`flow_routes_v1`]，见 `openapi::api_contract::v1_extras_not_in_legacy_prefix`）。
pub fn flow_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new().nest("/flow", flow_routes_inner::<S>())
}

/// 流程模块全部路由，**v1 正式契约前缀 `/flow/v1/*`**（S3 headless）。
///
/// 与 [`flow_routes`] 同一组业务域子表 + handler，只是前缀不同——第三方据此稳定集成，
/// 破坏性变更进 v2。额外挂 v1 专属端点（SSE 事件流 / 票据 / 设计器协同，见 [`v1_extras`]）。
pub fn flow_routes_v1<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    // v1 专属端点（SSE/票据/协同）须与主表同挂 /flow/v1 前缀下——merge 进 inner 后整体 nest，
    // 不能 merge 到外层根（否则挂成 /events、/design/* 顶层路径——E2E 调用面验证抓出过的层级 bug）。
    Router::new().nest("/flow/v1", flow_routes_inner::<S>().merge(v1_extras::<S>()))
}

/// 审批定义域（P0：组织 × 流程维度配置；全族 ops 权限）（10 端点）。
fn approval_def_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new()
        .route("/approval-defs/orgs", post(crate::approval::list_approval_orgs))
        .route("/approval-defs/flows", post(crate::approval::list_approval_flows))
        .route("/approval-defs/detail", post(crate::approval::approval_detail))
        .route("/approval-defs/coverage", post(crate::approval::approval_coverage))
        .route("/approval-defs/startable", post(crate::approval::approval_startable))
        .route("/approval-defs/save", post(crate::approval::approval_save))
        .route("/approval-defs/versions/list", post(crate::approval::approval_versions_list))
        .route("/approval-defs/versions/activate", post(crate::approval::approval_activate_version))
        .route("/approval-defs/delete", post(crate::approval::approval_delete))
        .route("/approval-defs/dangling", post(crate::approval::approval_dangling))
}

/// 定义域（设计器：草稿/校验/模拟/发布/版本管理）（12 端点）。
fn definition_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    use handlers as h;
    Router::new()
        .route("/definitions/list", post(h::get_definitions))
        .route("/design/definitions", post(h::list_design_definitions))
        .route("/definitions/draft", post(h::save_definition_draft))
        .route("/definitions/validate", post(h::validate_definition))
        .route("/definitions/simulate", post(simulate::simulate_definition))
        .route("/definitions/detail", post(h::get_definition_detail))
        .route("/definitions/variables", post(h::get_definition_variables))
        .route("/definitions/variables/validate", post(h::validate_definition_variables))
        .route("/definitions/publish", post(h::publish_definition))
        .route("/definitions/versions/list", post(h::list_definition_versions))
        .route("/definitions/versions/activate", post(h::activate_definition_version))
        .route("/definitions/versions/delete", post(h::delete_definition_version))
}

/// 实例域（运行态：起停/撤回/跳转/迁移/变量/轨迹/绑单）（22 端点）。
fn instance_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    use handlers as h;
    Router::new()
        .route("/instances/start", post(h::start_instance))
        .route("/instances/query", post(ops::query_instances))
        .route("/instances/detail", post(h::get_instance))
        .route("/instances/children", post(h::get_children))
        .route("/instances/activities", post(h::get_instance_activities))
        .route("/instances/cancel", post(h::cancel_instance))
        .route("/instances/withdraw", post(h::withdraw_instance))
        .route("/instances/withdrawable", post(h::get_withdrawable))
        .route("/instances/retry-incident", post(h::retry_incident))
        .route("/instances/set-variables", post(h::set_instance_variables))
        .route("/instances/suspend", post(h::suspend_instance))
        .route("/instances/resume", post(h::resume_instance))
        .route("/instances/jump", post(h::jump_instance))
        .route("/instances/migrate", post(h::migrate_instance))
        .route("/instances/migrate/validate", post(h::validate_migration))
        .route("/instances/variables", post(h::get_instance_variables))
        .route("/instances/variables/history", post(h::get_instance_var_history))
        .route("/instances/biz", post(h::get_instance_biz))
        .route("/instances/comments", post(h::get_instance_comments))
        .route("/biz/instances", post(h::get_biz_instances))
        .route("/admin/var-history/sweep", post(h::sweep_var_history))
        .route("/timers/trigger", post(h::trigger_timers))
}

/// 表单域（注册表 CRUD + 可发起列表，F4）（5 端点）。
fn form_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    use handlers as h;
    Router::new()
        .route("/forms/query", post(h::list_form_bindings))
        .route("/forms/save", post(h::save_form_binding))
        .route("/forms/detail", post(h::get_form_binding))
        .route("/forms/delete", post(h::delete_form_binding))
        .route("/startable", post(h::list_startable_definitions))
}

/// 待办域（任务动作/待办中心/抄送/用户搜索；减签属任务操作 tag=任务）（18 端点）。
fn todo_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    use handlers as h;
    Router::new()
        .route("/tasks/removesign", post(h::remove_sign_task))
        .route("/tasks/my", post(h::get_my_tasks))
        .route("/todos/initiated", post(h::get_initiated))
        .route("/todos/cc", post(h::get_cc_todos))
        .route("/todos/done", post(h::get_done_todos))
        .route("/todos/filters", post(h::get_todo_filters))
        .route("/tasks/complete", post(h::complete_task))
        .route("/tasks/reject", post(h::reject_task))
        .route("/tasks/reject-targets", post(h::get_reject_targets))
        .route("/tasks/claim", post(h::claim_task))
        .route("/tasks/transfer", post(h::transfer_task))
        .route("/tasks/delegate", post(h::delegate_task))
        .route("/tasks/addsign", post(h::add_sign_task))
        .route("/tasks/urge", post(h::urge_task))
        .route("/messages/correlate", post(h::correlate_message))
        .route("/cc", post(h::list_cc))
        .route("/cc/read", post(h::mark_cc_read))
        .route("/users", post(h::list_users))
}

/// 异步作业域（外部 worker 抢占/回调 + 死信队列）（7 端点）。
fn async_job_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    use handlers as h;
    Router::new()
        .route("/async-jobs/acquire", post(h::acquire_async_jobs))
        .route("/async-jobs/complete", post(h::complete_async_job))
        .route("/async-jobs/fail", post(h::fail_async_job))
        .route("/external-worker/jobs/acquire", post(h::acquire_external_worker_jobs))
        .route("/dead-letter-jobs/list", post(h::list_dead_letter_jobs))
        .route("/dead-letter-jobs/retry", post(h::retry_dead_letter_job))
        .route("/dead-letter-jobs/discard", post(h::discard_dead_letter_job))
}

/// 子流程路由域（维度/绑定管理，RD2 泛化）（8 端点）。
fn subflow_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    use handlers as h;
    Router::new()
        .route("/orgs", post(h::list_orgs))
        .route("/dimensions", post(h::list_dimensions))
        .route("/dimensions/entries", post(h::list_dimension_entries))
        .route("/dimensions/ancestors", post(h::get_dimension_ancestors))
        .route("/identity/resolve", post(h::resolve_identity))
        .route("/subflow-bindings/save", post(h::upsert_subflow_binding))
        .route("/subflow-bindings/list", post(h::list_subflow_bindings))
        .route("/subflow-bindings/delete", post(h::delete_subflow_binding))
}

/// 条件域（分支条件构造器：试算/校验/函数目录，纯函数）（3 端点）。
fn condition_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new()
        .route("/conditions/eval", post(conditions::eval))
        .route("/conditions/validate", post(conditions::validate))
        .route("/conditions/functions", post(conditions::functions))
}

/// 决策域（A3 决策表：注册/查询/试算/删除）（5 端点）。
fn decision_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new()
        .route("/decisions/register", post(decisions::register_decision))
        .route("/decisions/list", post(decisions::list_decisions))
        .route("/decisions/detail", post(decisions::get_decision))
        .route("/decisions/delete", post(decisions::delete_decision))
        .route("/decisions/evaluate", post(decisions::evaluate_decision))
}

/// 身份域（内建身份主数据，P0-c：仅 local 可写）（5 端点）。
fn identity_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new()
        .route("/identity/mode", post(identity::get_mode))
        .route("/identity/list", post(identity::list))
        .route("/identity/upsert", post(identity::upsert))
        .route("/identity/delete", post(identity::delete))
        .route("/identity/users/roles", post(identity::set_user_roles))
}

/// 监控域（大盘聚合/节点耗时/明细下钻/客户端遥测）（4 端点）。
fn monitor_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new()
        .route("/stats", post(stats::flow_stats))
        .route("/analytics/node-timing", post(stats::node_timing))
        .route("/stats/detail", post(stats::stats_detail))
        .route("/clients", post(observe::client_stats))
}

/// 事件订阅域（订阅者 9 + 投递 5 + 分组 3 + 定义分组 2）（19 端点）。
fn event_admin_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new()
        .route("/event-subscribers/query", post(event_admin::query_subscribers))
        .route("/event-subscribers/detail", post(event_admin::get_subscriber_detail))
        .route("/event-subscribers/save", post(event_admin::save_subscriber))
        .route("/event-subscribers/delete", post(event_admin::delete_subscriber))
        .route("/event-subscribers/set-active", post(event_admin::set_subscriber_active))
        .route("/event-subscribers/test", post(event_admin::test_subscriber))
        .route("/event-subscribers/channels", post(event_admin::list_channels))
        .route("/event-subscribers/rules/preview", post(event_admin::preview_rules))
        .route("/event-subscribers/rebuild", post(event_admin::rebuild_subscriber))
        .route("/event-deliveries/query", post(event_admin::query_deliveries))
        .route("/event-deliveries/stats", post(event_admin::delivery_stats))
        .route("/event-deliveries/retry", post(event_admin::retry_deliveries))
        .route("/event-deliveries/skip", post(event_admin::skip_deliveries))
        .route("/event-deliveries/purge", post(event_admin::purge_deliveries))
        .route("/definition-groups", post(event_admin::list_groups))
        .route("/definition-groups/save", post(event_admin::save_group))
        .route("/definition-groups/delete", post(event_admin::delete_group))
        .route("/definitions/query", post(event_admin::query_definitions))
        .route("/definitions/set-group", post(event_admin::set_definition_group))
}

/// 运维域（jobs/incidents 清单 + Prometheus 指标，技术债 012/013）（3 端点）。
fn ops_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new()
        .route("/jobs/query", post(ops::query_jobs))
        .route("/incidents/query", post(ops::query_incidents))
        .route("/metrics", get(ops::metrics_endpoint))
}

/// 主路由表（13 业务域合并；**不含 v1 专属端点**）。flow 两前缀共用。
fn flow_routes_inner<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new()
        .merge(approval_def_routes::<S>())
        .merge(definition_routes::<S>())
        .merge(instance_routes::<S>())
        .merge(form_routes::<S>())
        .merge(todo_routes::<S>())
        .merge(async_job_routes::<S>())
        .merge(subflow_routes::<S>())
        .merge(condition_routes::<S>())
        .merge(decision_routes::<S>())
        .merge(identity_routes::<S>())
        .merge(monitor_routes::<S>())
        .merge(event_admin_routes::<S>())
        .merge(ops_routes::<S>())
}

/// v1 专属端点（**仅 `/flow/v1` 前缀挂载**）：SSE 事件流 / 一次性票据 / 设计器协同。
fn v1_extras<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new()
        .route("/events", get(events::sse_events))
        .route("/sse/ticket", post(sse::issue_ticket))
        .route("/design/collab", get(collab::collab_sse))
        .route("/design/presence/join", post(collab::presence_join))
        .route("/design/presence/heartbeat", post(collab::presence_heartbeat))
        .route("/design/presence/select", post(collab::presence_select))
        .route("/design/presence/leave", post(collab::presence_leave))
        .route("/design/op", post(collab::presence_op))
}
