//! 客户端连接监控 —— 已上提到通用 crate [`cmx_web_monitor`]（对标 chassis 的通用性：
//! 报表引擎/主数据等所有基于 chassis 的服务共用同一套请求遥测 + 系统指标 + DB 池监控）。
//!
//! 本模块保留为**薄适配层**：`sse_connect/disconnect` 与 `observe` 中间件仍为再导出；
//! `client_stats` 因外部 crate fn 无法挂 `#[utoipa::path]`，改为**本地薄壳**委托原实现
//! （注解承载在壳上，路由 `crate::observe::client_stats` 引用路径零改动）。
//! 身份读取（tenant/user/roles）经 [`crate::tenant::identity_snapshot`] 注入到通用 crate。

use axum::Json;
use serde_json::Value;

pub use cmx_web_monitor::{observe, sse_connect, sse_disconnect};

/// 注解 `body` 引用的同形信封（engine-kit 版；web-monitor 自有一份同构 ApiResp）。
use crate::resp::ApiResp;

/// POST /clients —— 客户端连接监控（cmx-web-monitor 通用遥测）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/clients",
    tag = "监控",
    summary = "客户端连接监控（cmx-web-monitor 通用遥测）",
    request_body(content = Value, description = "无请求体（可省略 body）"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn client_stats() -> Json<cmx_web_monitor::resp::ApiResp<Value>> {
    cmx_web_monitor::client_stats().await
}
