//! OpenAPI 契约（S3 headless）：对外正式 API 文档 + swagger UI。
//!
//! **R3 · 路由表派生**（技术债 016）：paths **不再手工维护第二份清单**，直接遍历
//! [`crate::route_defs`] / [`crate::v1_extra_defs`] 单一真源生成——新增/修改路由只改
//! 路由表一处，文档自动跟随（`lib.rs::api_contract::openapi_covers_all_routes` 单测
//! 常驻守护覆盖率，漏登即挂）。
//!
//! 每条端点带：method / tag（模块分组）/ summary（一句话摘要）/ requestBody 字段提示
//!（`RouteDef.body`，camelCase 字段名速查）。响应体统一 `{code,msg,data}` 信封（见
//! resp.rs），schema 用通用对象表示；字段级 JSON Schema 随各 Req 结构体演进增量补。
//!
//! 挂载：`GET /api/flow/v1/openapi.json`（规范）+ `GET /api/flow/v1/docs`（swagger UI）——
//! 均免认证。

use utoipa::openapi::path::{Operation, OperationBuilder, PathItem};
use utoipa::openapi::request_body::RequestBodyBuilder;
use utoipa::openapi::{
    ContentBuilder, InfoBuilder, OpenApi, OpenApiBuilder, PathsBuilder, ResponseBuilder,
    ResponsesBuilder, ServerBuilder,
};

use crate::{RouteMethod, route_defs, v1_extra_defs};

/// 构建 flow v1 的 OpenAPI 规范（从路由表派生，全量覆盖）。
pub fn flow_openapi() -> OpenApi {
    let mut paths = PathsBuilder::new();

    // 路由表是唯一真源：主表 + v1 专属端点全部登记。
    let defs = route_defs::<()>();
    let extras = v1_extra_defs::<()>();
    for d in defs.iter().chain(extras.iter()) {
        let mut op = OperationBuilder::new()
            .summary(Some(d.summary))
            .tag(d.tag)
            .responses(
                ResponsesBuilder::new()
                    .response(
                        "200",
                        ResponseBuilder::new()
                            .description("统一信封 {code,msg,data}")
                            .content(
                                "application/json",
                                ContentBuilder::new().build(),
                            ),
                    )
                    .build(),
            );
        // 请求体：POST 带 body 字段提示（空提示 = 无 body 端点，仍标 optional 空 JSON）。
        if matches!(d.method, RouteMethod::Post) {
            let desc = if d.body.is_empty() {
                "无请求体（可省略 body）"
            } else {
                d.body
            };
            op = op.request_body(Some(
                RequestBodyBuilder::new()
                    .description(Some(desc))
                    .content("application/json", ContentBuilder::new().build())
                    .build(),
            ));
        }
        paths = paths.path(prefixed(d.path), path_item(d.method, op.build()));
    }

    OpenApiBuilder::new()
        .info(
            InfoBuilder::new()
                .title("cmx-flow headless API")
                .version("1.1")
                .description(Some(
                    "流程引擎独立微服务对外契约 v1.1（R3 收敛版：全 POST + JSON body，\
                     零可变路径段、零 DELETE；GET 仅 /metrics 与 SSE 端点）。\
                     响应统一 {code,msg,data}。请求体字段提示见各端点 RequestBody 描述。\
                     认证：Authorization: Bearer <JWT> 或 X-Api-Key（服务间）。\
                     多租户：tenant 由 JWT claim / API Key 绑定决定。\
                     实时：GET /events 为 SSE 事件流。",
                )),
        )
        .servers(Some(vec![
            ServerBuilder::new().url("/api/flow/v1").build(),
        ]))
        .paths(paths.build())
        .build()
}

/// 把 path 加上 v1 前缀（OpenAPI 里写全路径，server 也带前缀，二者叠加时以 path 为准展示）。
fn prefixed(p: &str) -> String {
    format!("/api/flow/v1{p}")
}

/// 按 method 造 PathItem。
fn path_item(method: RouteMethod, op: Operation) -> PathItem {
    match method {
        RouteMethod::Get => PathItem::new(utoipa::openapi::HttpMethod::Get, op),
        RouteMethod::Post => PathItem::new(utoipa::openapi::HttpMethod::Post, op),
    }
}
