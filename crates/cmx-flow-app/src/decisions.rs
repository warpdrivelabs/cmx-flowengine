//! 决策表管理 + 试算（A3）——businessRuleTask 引用的决策表注册、持久化与调试。
//!
//! 端点（R3 技术债 016 收敛：全 POST + body 结构体，key 收编进 body）：
//!   POST /flow/decisions/register  —— 注册/更新一张决策表（body = DecisionTable JSON），**落库 + 热注册到引擎**。
//!   POST /flow/decisions/list      —— 列出已落库决策表元数据（key/命中策略/规则数/更新时间）。
//!   POST /flow/decisions/detail    —— 取单张决策表全表（含 inputs/outputs/hitPolicy/rules）。
//!   POST /flow/decisions/delete    —— 删除一张决策表（删库 + 注销内存注册）。
//!   POST /flow/decisions/evaluate  —— 试算：给决策表 + 变量 → 命中规则 + 输出（设计器调试用，不落库）。
//!
//! 决策表随注册**落库**（cmx_flow_decision，flow 租户库），引擎启动时装载回内存注册表——跨重启/
//! 多实例一致。求值仍走内存注册表（get_decision）。落库失败即报错，不做「只进内存」的静默降级。

use axum::Json;
use serde::Deserialize;
use serde_json::{Value, json};

use cmx_flow_model::Variables;
use cmx_flow_model::decision::{decision_from_json, evaluate as eval_decision};

use crate::engine::flow;
use crate::resp::{ApiResp, FlowError, Result};

/// 注册/更新决策表请求：`table` 为决策表 JSON（inputs/outputs/hitPolicy/rules，见 cmx-flow-model）。
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct DecisionRegisterReq {
    /// 决策表定义（DecisionTable JSON）。
    table: Value,
    /// 更新人（留痕，可空）。
    #[serde(default)]
    updated_by: Option<String>,
}

/// POST /decisions/register —— 注册/更新一张决策表（先落库，再热注册到运行引擎）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/decisions/register",
    tag = "决策",
    summary = "注册/更新决策表（落库 + 热注册引擎）",
    request_body(content = DecisionRegisterReq, description = "{table, updatedBy?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn register_decision(Json(req): Json<DecisionRegisterReq>) -> Result<Json<ApiResp<Value>>> {
    let table = decision_from_json(&req.table).map_err(|e| crate::resp::biz_err(e.to_string()))?;
    let errs = table.validate();
    if !errs.is_empty() {
        return Err(crate::resp::biz_err(format!("决策表校验未过: {}", errs.join("; "))));
    }
    let updated_by = req.updated_by.filter(|s| !s.trim().is_empty());
    let key = table.key.clone();
    let rules = table.rules.len();
    let rt = flow().await?;
    // 先落库（发布持久化）——失败即报错，不静默只进内存。
    rt.decision_store
        .upsert(&table, updated_by.as_deref())
        .await
        .map_err(crate::resp::biz_err)?;
    // 再热注册到运行引擎（求值即时生效）。
    rt.engine.register_decision(table);
    // R4.2：跨节点失效广播（其余副本经消息/指纹轮询重装载）。
    crate::def_invalidate::notify_invalidate("decision", "upsert", &key, None).await;
    Ok(Json(ApiResp::ok(
        json!({ "key": key, "rules": rules, "persisted": true }),
    )))
}

/// POST /decisions/list —— 列出已落库决策表元数据。
#[utoipa::path(
    post,
    path = "/api/flow/v1/decisions/list",
    tag = "决策",
    summary = "已落库决策表元数据列表",
    request_body(content = Value, description = "无请求体（可省略 body）"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn list_decisions() -> Result<Json<ApiResp<Value>>> {
    let rt = flow().await?;
    let metas = rt
        .decision_store
        .list_meta()
        .await
        .map_err(crate::resp::biz_err)?;
    let items: Vec<Value> = metas
        .into_iter()
        .map(|m| {
            json!({
                "key": m.key,
                "hitPolicy": m.hit_policy,
                "ruleCount": m.rule_count,
                "inputCount": m.input_count,
                "updatedAt": m.updated_at,
                "updatedBy": m.updated_by,
            })
        })
        .collect();
    Ok(Json(ApiResp::ok(
        json!({ "total": items.len(), "decisions": items }),
    )))
}

/// 决策表 key 定位请求（detail / delete 共用）。
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct DecisionKeyReq {
    /// 决策表 key。
    key: String,
}

/// POST /decisions/delete —— 删除一张决策表（删库 + 注销内存注册）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/decisions/delete",
    tag = "决策",
    summary = "删除决策表（删库 + 注销内存注册）",
    request_body(content = DecisionKeyReq, description = "{key}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn delete_decision(Json(req): Json<DecisionKeyReq>) -> Result<Json<ApiResp<Value>>> {
    let rt = flow().await?;
    rt.decision_store
        .delete(&req.key)
        .await
        .map_err(crate::resp::biz_err)?;
    rt.engine.unregister_decision(&req.key);
    // R4.2：跨节点失效广播（其余副本注销内存注册表）。
    crate::def_invalidate::notify_invalidate("decision", "delete", &req.key, None).await;
    Ok(Json(ApiResp::ok(json!({ "key": req.key, "deleted": true }))))
}

/// POST /decisions/detail —— 取单张决策表全表（含 inputs/outputs/hitPolicy/rules），供可视化查看器渲染网格。
#[utoipa::path(
    post,
    path = "/api/flow/v1/decisions/detail",
    tag = "决策",
    summary = "取单张决策表全表（查看器渲染网格）",
    request_body(content = DecisionKeyReq, description = "{key}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn get_decision(Json(req): Json<DecisionKeyReq>) -> Result<Json<ApiResp<Value>>> {
    let rt = flow().await?;
    let table = rt
        .decision_store
        .get(&req.key)
        .await
        .map_err(crate::resp::biz_err)?
        .ok_or_else(|| FlowError::not_found(format!("决策表不存在: {}", req.key)))?;
    // DecisionTable 派生 Serialize（rules/hit_policy 等），直接转 JSON 返回。
    let body = serde_json::to_value(&table)
        .map_err(|e| crate::resp::biz_err(format!("决策表序列化失败: {e}")))?;
    Ok(Json(ApiResp::ok(body)))
}

/// 决策试算请求。
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct EvaluateDecisionReq {
    /// 内联决策表 JSON（设计器调试用，不注册不落库）。
    table: Value,
    /// 样例变量（对象）。
    #[serde(default)]
    variables: Value,
}

/// POST /decisions/evaluate —— 试算：{table, variables} → {matchedRules, outputs}。
///
/// table 为内联决策表 JSON（设计器调试），variables 为样例变量。纯函数，不注册、不落库。
#[utoipa::path(
    post,
    path = "/api/flow/v1/decisions/evaluate",
    tag = "决策",
    summary = "试算：决策表 + 变量 → 命中规则 + 输出",
    request_body(content = EvaluateDecisionReq, description = "{table, variables?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn evaluate_decision(Json(req): Json<EvaluateDecisionReq>) -> Result<Json<ApiResp<Value>>> {
    let table = decision_from_json(&req.table).map_err(|e| crate::resp::biz_err(e.to_string()))?;
    let vars = Variables::from_json(req.variables.clone());
    match eval_decision(&table, &vars) {
        Ok(res) => Ok(Json(ApiResp::ok(json!({
            "matchedRules": res.matched_rules,
            "outputs": res.outputs.to_json(),
        })))),
        Err(e) => Err(crate::resp::biz_err(format!("决策求值失败: {e}"))),
    }
}
