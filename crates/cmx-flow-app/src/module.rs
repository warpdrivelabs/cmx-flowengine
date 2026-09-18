//! flow 路由模块适配器——`ModuleRoutes<S>` 契约接入（bin 组合根消费）。
//!
//! 「一芯多壳」的模块化外壳：[`crate::flow_routes`] / [`crate::flow_routes_v1`] 自由函数
//! 仍是路由真源（平台壳 `cmx-flow-api` 以 `S = CmxAppState` 直调），本模块仅以 unit struct
//! 适配为 [`ModuleRoutes`]，供独立壳 bin 以 [`crate::ModuleSet`] 组合（去重守卫 + 统一 fold）。
//! v1 与旧前缀是同 inner 表的双前缀二重挂载，注册为两个模块（module_name 不同），
//! 去重守卫不误伤。

use axum::Router;

use cmx_engine_kit::routes::ModuleRoutes;
use utoipa::OpenApi as _;

use crate::{flow_routes, flow_routes_v1};

/// 旧兼容契约 `/flow/*`（前端与平台壳既有路径，零回归）。
pub struct FlowCoreModule;

impl<S: Clone + Send + Sync + 'static> ModuleRoutes<S> for FlowCoreModule {
    fn routes(&self) -> Router<S> {
        flow_routes::<S>()
    }

    fn prefix(&self) -> &'static str {
        "/flow"
    }

    fn module_name(&self) -> &'static str {
        "flow.core"
    }

    // 刻意不接 api_doc()：文档以 v1 正式契约为唯一口径（FlowV1Module），旧前缀是同组
    // handler 的兼容别名不单列；且 engine-kit merge 按 path 浅比较，两切片路径全同会静默互吞。
}

/// v1 正式契约 `/flow/v1/*`（S3 headless；含 SSE/票据/协同 v1_extras）。
pub struct FlowV1Module;

impl<S: Clone + Send + Sync + 'static> ModuleRoutes<S> for FlowV1Module {
    fn routes(&self) -> Router<S> {
        flow_routes_v1::<S>()
    }

    fn prefix(&self) -> &'static str {
        "/flow/v1"
    }

    fn module_name(&self) -> &'static str {
        "flow.v1"
    }

    fn api_doc(&self) -> Option<utoipa::openapi::OpenApi> {
        Some(crate::openapi::FlowV1ApiDoc::openapi())
    }
}
