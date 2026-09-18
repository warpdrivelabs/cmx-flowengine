//! OpenAPI 契约（S3 headless）——utoipa **注解范式**（方案 20260918，技术债 016 范式更替）。
//!
//! 路由真源 = [`crate::lib`] 的业务域链式子表；文档真源 = 各 handler 上的
//! `#[utoipa::path]` 注解，本文件只做两件事：
//!   1. [`FlowV1ApiDoc`] 以 `paths(...)` 显式入册全部 129 端点（漏注解 = 编译错，
//!      漏入册 = 契约测试红灯）；
//!   2. [`openapi_seed`] 提供平台聚合种子（info + 15 业务域 tags 元数据）。
//!
//! **seed 刻意不带 servers**：注解 path 写全路径（含 `/api` 前缀），Swagger UI 以页面
//! origin 直发请求即命中；带 servers 会与之叠加成双前缀（Try-it-out 必 404，flow 现网
//! 旧 builder 的既有缺陷，本范式顺带修掉）。
//!
//! 旧前缀 `/flow/*` 是同一组 handler 的兼容别名，文档只以 v1 正式契约单列
//! （`api_contract::v1_extras_not_in_legacy_prefix` 守护 extras 不泄漏旧前缀）。

use utoipa::OpenApi;
use utoipa::openapi::{InfoBuilder, OpenApi as OpenApiDoc, OpenApiBuilder};

/// flow v1 全量契约切片（`/api/flow/v1/*` 129 端点 = 主表 121 + v1 专属 8）。
#[derive(OpenApi)]
#[openapi(
    paths(
        // —— 审批定义（10） ——
        crate::approval::list_approval_orgs,
        crate::approval::list_approval_flows,
        crate::approval::approval_detail,
        crate::approval::approval_coverage,
        crate::approval::approval_startable,
        crate::approval::approval_save,
        crate::approval::approval_versions_list,
        crate::approval::approval_activate_version,
        crate::approval::approval_delete,
        crate::approval::approval_dangling,
        // —— 定义（12） ——
        crate::handlers::get_definitions,
        crate::handlers::list_design_definitions,
        crate::handlers::save_definition_draft,
        crate::handlers::validate_definition,
        crate::simulate::simulate_definition,
        crate::handlers::get_definition_detail,
        crate::handlers::get_definition_variables,
        crate::handlers::validate_definition_variables,
        crate::handlers::publish_definition,
        crate::handlers::list_definition_versions,
        crate::handlers::activate_definition_version,
        crate::handlers::delete_definition_version,
        // —— 实例（22） ——
        crate::handlers::start_instance,
        crate::ops::query_instances,
        crate::handlers::get_instance,
        crate::handlers::get_children,
        crate::handlers::get_instance_activities,
        crate::handlers::cancel_instance,
        crate::handlers::withdraw_instance,
        crate::handlers::get_withdrawable,
        crate::handlers::retry_incident,
        crate::handlers::set_instance_variables,
        crate::handlers::suspend_instance,
        crate::handlers::resume_instance,
        crate::handlers::jump_instance,
        crate::handlers::migrate_instance,
        crate::handlers::validate_migration,
        crate::handlers::get_instance_variables,
        crate::handlers::get_instance_var_history,
        crate::handlers::get_instance_biz,
        crate::handlers::get_instance_comments,
        crate::handlers::get_biz_instances,
        crate::handlers::sweep_var_history,
        crate::handlers::trigger_timers,
        // —— 表单（5） ——
        crate::handlers::list_form_bindings,
        crate::handlers::save_form_binding,
        crate::handlers::get_form_binding,
        crate::handlers::delete_form_binding,
        crate::handlers::list_startable_definitions,
        // —— 待办（18） ——
        crate::handlers::remove_sign_task,
        crate::handlers::get_my_tasks,
        crate::handlers::get_initiated,
        crate::handlers::get_cc_todos,
        crate::handlers::get_done_todos,
        crate::handlers::get_todo_filters,
        crate::handlers::complete_task,
        crate::handlers::reject_task,
        crate::handlers::get_reject_targets,
        crate::handlers::claim_task,
        crate::handlers::transfer_task,
        crate::handlers::delegate_task,
        crate::handlers::add_sign_task,
        crate::handlers::urge_task,
        crate::handlers::correlate_message,
        crate::handlers::list_cc,
        crate::handlers::mark_cc_read,
        crate::handlers::list_users,
        // —— 异步作业（7） ——
        crate::handlers::acquire_async_jobs,
        crate::handlers::complete_async_job,
        crate::handlers::fail_async_job,
        crate::handlers::acquire_external_worker_jobs,
        crate::handlers::list_dead_letter_jobs,
        crate::handlers::retry_dead_letter_job,
        crate::handlers::discard_dead_letter_job,
        // —— 子流程路由（8） ——
        crate::handlers::list_orgs,
        crate::handlers::list_dimensions,
        crate::handlers::list_dimension_entries,
        crate::handlers::get_dimension_ancestors,
        crate::handlers::resolve_identity,
        crate::handlers::upsert_subflow_binding,
        crate::handlers::list_subflow_bindings,
        crate::handlers::delete_subflow_binding,
        // —— 条件（3） ——
        crate::conditions::eval,
        crate::conditions::validate,
        crate::conditions::functions,
        // —— 决策（5） ——
        crate::decisions::register_decision,
        crate::decisions::list_decisions,
        crate::decisions::get_decision,
        crate::decisions::delete_decision,
        crate::decisions::evaluate_decision,
        // —— 身份（5） ——
        crate::identity::get_mode,
        crate::identity::list,
        crate::identity::upsert,
        crate::identity::delete,
        crate::identity::set_user_roles,
        // —— 监控（4） ——
        crate::stats::flow_stats,
        crate::stats::node_timing,
        crate::stats::stats_detail,
        crate::observe::client_stats,
        // —— 事件订阅（19） ——
        crate::event_admin::query_subscribers,
        crate::event_admin::get_subscriber_detail,
        crate::event_admin::save_subscriber,
        crate::event_admin::delete_subscriber,
        crate::event_admin::set_subscriber_active,
        crate::event_admin::test_subscriber,
        crate::event_admin::list_channels,
        crate::event_admin::preview_rules,
        crate::event_admin::rebuild_subscriber,
        crate::event_admin::query_deliveries,
        crate::event_admin::delivery_stats,
        crate::event_admin::retry_deliveries,
        crate::event_admin::skip_deliveries,
        crate::event_admin::purge_deliveries,
        crate::event_admin::list_groups,
        crate::event_admin::save_group,
        crate::event_admin::delete_group,
        crate::event_admin::query_definitions,
        crate::event_admin::set_definition_group,
        // —— 运维（3） ——
        crate::ops::query_jobs,
        crate::ops::query_incidents,
        crate::ops::metrics_endpoint,
        // —— 实时（8，v1 专属） ——
        crate::events::sse_events,
        crate::sse::issue_ticket,
        crate::collab::collab_sse,
        crate::collab::presence_join,
        crate::collab::presence_heartbeat,
        crate::collab::presence_select,
        crate::collab::presence_leave,
        crate::collab::presence_op,    ),
)]
pub struct FlowV1ApiDoc;

/// 平台聚合种子（info + tags 元数据）。
///
/// bin 组合根以 `ModuleSet::merged_openapi(openapi_seed())` 为基底逐模块合并切片。
pub fn openapi_seed() -> OpenApiDoc {
    let tag = |name: &str, desc: &str| {
        utoipa::openapi::tag::TagBuilder::new()
            .name(name)
            .description(Some(desc))
            .build()
    };
    OpenApiBuilder::new()
        .info(
            InfoBuilder::new()
                .title("cmx-flow headless API")
                .version("1.1")
                .description(Some(
                    "流程引擎独立微服务对外契约 v1.1（R3 收敛版：全 POST + JSON body，\
                     零可变路径段、零 DELETE；GET 仅 /metrics 与 SSE 端点）。\
                     响应统一 {code,msg,data}。请求体 schema 由各 Req 结构体生成，\
                     camelCase 字段速查见各端点 RequestBody 描述。\
                     认证：Authorization: Bearer <JWT> 或 X-Api-Key（服务间）。\
                     多租户：tenant 由 JWT claim / API Key 绑定决定。\
                     实时：GET /events 为 SSE 事件流（jwt 模式先 POST /sse/ticket 铸票）。",
                )),
        )
        .tags(Some(vec![
            tag("审批定义", "组织 × 流程维度的审批配置（CRUD/继承解析/版本）"),
            tag("定义", "流程定义设计器面（草稿/校验/模拟/发布/版本/变量）"),
            tag("实例", "流程实例运行态（起停/撤回/跳转/迁移/变量/轨迹/绑单）"),
            tag("表单", "表单绑定注册表 + 可发起流程（F4）"),
            tag("待办", "待办中心：我的待办/已办/发起/抄送 + 任务动作（办结/退回/认领/转办/委派/加签/催办）"),
            tag("异步作业", "异步作业 worker 协议（acquire/complete/fail）+ 死信队列"),
            tag("子流程路由", "子流程维度路由（维度注册/绑定管理）"),
            tag("条件", "分支条件表达式（试算/校验/内置函数目录）"),
            tag("决策", "决策表（注册/查询/试算/删除，businessRuleTask 引用）"),
            tag("身份", "内建身份主数据（orgs/roles/positions/users，local 可写）"),
            tag("监控", "监控大盘数据源（全状态聚合/节点耗时/明细下钻/客户端遥测）"),
            tag("事件订阅", "事件订阅者/投递流水/分组管理（20260902 重构 §五）"),
            tag("运维", "运维面（jobs/incidents 清单 + Prometheus /metrics）"),
            tag("实时", "v1 专属实时端点（SSE 事件流/票据/设计器协同）"),
        ]))
        .build()
}

// ============================================================================
// 路由 ↔ 文档契约守护（双向防漂移 + 流程域硬约束）
// ============================================================================

#[cfg(test)]
mod api_contract {
    //! 守护「路由 ↔ OpenAPI 文档」双向一致 + R3 硬约束（方案 20260918 注解范式第四层）。
    //!
    //! 源码扫描法：[`crate::lib`] 链式子表的 `.route(...)` 字面量（空白归一化后解析），
    //! 拼 `/api/flow/v1` 前缀后与切片文档的 (method, path) 有序对集合做**双向相等**断言。

    use utoipa::openapi::PathItem;
    use utoipa::OpenApi as _;

    use super::FlowV1ApiDoc;

    /// v1 正式契约全外路径前缀（注解 path 与之对齐写全路径）。
    const V1_PREFIX: &str = "/api/flow/v1";

    /// GET 例外清单（R3 拍板：Prometheus 惯例 + EventSource 技术限制）。
    const GET_ALLOWLIST: &[&str] = &["/metrics", "/events", "/design/collab"];

    /// 扫描路由注册源码 → [(路径, [METHOD…])]。注释剔除 + 全文去空白后解析，
    /// `.route(` 后第一个字符串字面量为路径，配对右括号前的 `get(`/`post(` 为方法。
    fn scan_routes(src: &str) -> Vec<(String, Vec<String>)> {
        let no_comments: String = src
            .lines()
            .map(|l| match l.find("//") {
                Some(i) => &l[..i],
                None => l,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let norm: String = no_comments.chars().filter(|c| !c.is_whitespace()).collect();
        let b = norm.as_bytes();
        let mut out = Vec::new();
        let mut from = 0usize;
        while let Some(rel) = norm[from..].find(".route(") {
            let open = from + rel + ".route(".len() - 1; // 指向 '('
            let q1 = norm[open + 1..].find('"').expect("route 缺路径字面量") + open + 1;
            let q2 = norm[q1 + 1..].find('"').expect("route 路径未闭合") + q1 + 1;
            let path = norm[q1 + 1..q2].to_string();
            let mut depth: i32 = 1;
            let mut i = open + 1;
            let mut methods = Vec::new();
            while i < b.len() && depth > 0 {
                match b[i] {
                    b'(' => depth += 1,
                    b')' => depth -= 1,
                    _ => {}
                }
                if depth > 0 && norm.is_char_boundary(i) {
                    for name in ["get", "post", "delete", "put", "patch", "head", "options"] {
                        let ident_before = i > 0
                            && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
                        if !ident_before
                            && norm[i..].starts_with(name)
                            && norm[i + name.len()..].starts_with('(')
                        {
                            let m = name.to_ascii_uppercase();
                            if !methods.contains(&m) {
                                methods.push(m);
                            }
                        }
                    }
                }
                i += 1;
            }
            assert_eq!(depth, 0, "route 参数段括号未配对: {path}");
            out.push((path, methods));
            from = i;
        }
        out
    }

    /// 已注册路由 → (METHOD, /api/flow/v1…) 集合（路由真源 = lib.rs 领域子表全量）。
    fn registered() -> std::collections::BTreeSet<(String, String)> {
        scan_routes(include_str!("lib.rs"))
            .into_iter()
            .flat_map(|(p, ms)| {
                let full = format!("{V1_PREFIX}{p}");
                ms.into_iter().map(move |m| (m, full.clone()))
            })
            .collect()
    }

    /// 已入册文档 → (METHOD, path) 集合。
    fn documented() -> std::collections::BTreeSet<(String, String)> {
        let doc = FlowV1ApiDoc::openapi();
        let mut set = std::collections::BTreeSet::new();
        for (path, item) in doc.paths.paths.iter() {
            for (m, op) in ops(item) {
                if op.is_some() {
                    set.insert((m.to_string(), path.clone()));
                }
            }
        }
        set
    }

    fn ops(item: &PathItem) -> [(&'static str, &Option<utoipa::openapi::path::Operation>); 5] {
        [
            ("GET", &item.get),
            ("POST", &item.post),
            ("DELETE", &item.delete),
            ("PUT", &item.put),
            ("PATCH", &item.patch),
        ]
    }

    /// 扫描基线：121 主表 + 8 v1 专属 = 129 端点（全单方法）。
    /// 路由变更后本断言先行红灯，提示同步 #[utoipa::path] 注解与 paths 入册。
    #[test]
    fn scan_count_matches_baseline() {
        let reg = registered();
        assert_eq!(
            reg.len(),
            129,
            "路由操作扫描数偏离基线 129——路由变更后须同步注解与文档入册"
        );
    }

    /// 双向相等：已注册未入册（漏注解 / 漏入册）与已入册未注册（幽灵条目）都算漂移。
    #[test]
    fn registered_routes_and_docs_are_consistent() {
        let reg = registered();
        let doc = documented();
        let missing: Vec<_> = reg.difference(&doc).collect();
        assert!(
            missing.is_empty(),
            "已注册但未入文档（补 #[utoipa::path] 注解并入册 FlowV1ApiDoc）: {missing:?}"
        );
        let extra: Vec<_> = doc.difference(&reg).collect();
        assert!(
            extra.is_empty(),
            "已入文档但未注册（paths 清单含幽灵条目或路径拼写漂移）: {extra:?}"
        );
    }

    /// 零可变路径段（R3：资源标识一律走 body）。
    #[test]
    fn no_path_variables() {
        for (p, _) in scan_routes(include_str!("lib.rs")) {
            assert!(
                !p.contains('{') && !p.contains('}') && !p.ends_with('/'),
                "可变路径段/尾斜杠违规: {p}"
            );
        }
    }

    /// GET 仅例外清单，且清单内路径确实存在（双向防清单漂移成摆设）。
    #[test]
    fn get_only_allowlisted() {
        let gets: Vec<_> = registered()
            .into_iter()
            .filter(|(m, _)| m == "GET")
            .map(|(_, p)| p.strip_prefix(V1_PREFIX).unwrap().to_string())
            .collect();
        for p in &gets {
            assert!(
                GET_ALLOWLIST.contains(&p.as_str()),
                "GET 例外清单外违规: {p}（例外: {GET_ALLOWLIST:?}）"
            );
        }
        for p in GET_ALLOWLIST {
            assert!(gets.contains(&p.to_string()), "例外清单路径实际不存在: {p}");
        }
    }

    /// v1 专属端点不得泄漏进旧前缀（extras 仅由 flow_routes_v1 合并）。
    /// 断言前剔注释——文档注释提及 `v1_extras` 字样不算引用。
    #[test]
    fn v1_extras_not_in_legacy_prefix() {
        let src: String = include_str!("lib.rs")
            .lines()
            .map(|l| match l.find("//") {
                Some(i) => &l[..i],
                None => l,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let v1_at = src.find("fn flow_routes_v1").expect("flow_routes_v1 缺失");
        let core = &src[..v1_at];
        assert!(
            !core.contains("v1_extras"),
            "旧前缀装配（flow_routes/flow_routes_inner）不得引用 v1_extras"
        );
        let v1 = &src[v1_at..];
        assert!(v1.contains("v1_extras"), "flow_routes_v1 须合并 v1_extras");
    }

    /// 文档质量门：每个操作必须有 tag / summary / 200 响应（防语义降档）。
    #[test]
    fn every_operation_has_tag_summary_and_ok() {
        let doc = FlowV1ApiDoc::openapi();
        for (path, item) in doc.paths.paths.iter() {
            for (m, op) in ops(item) {
                let Some(op) = op else { continue };
                assert!(
                    op.tags.as_ref().is_some_and(|t| !t.is_empty()),
                    "{m} {path} 缺 tag"
                );
                assert!(
                    op.summary.as_deref().is_some_and(|s| !s.trim().is_empty()),
                    "{m} {path} 缺 summary"
                );
                assert!(
                    op.responses.responses.contains_key("200"),
                    "{m} {path} 缺 200 响应"
                );
            }
        }
    }
}
