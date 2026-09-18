//! 内建身份主数据 CRUD（P0-c）——仅 `FLOW_IDENTITY_MODE=local` 时有意义。
//!
//! 对标字典维护工作台的后端：组织/角色/岗位/用户四类实体的 list/upsert/delete，落 `fid_*` 表
//! （见 cmx-flow-identity）。external 模式下这些端点仍在，但操作的是内建库——若未启用 local，
//! 前端不会挂身份工作台菜单，端点闲置无害。
//!
//! 路由（挂 /flow 前缀下；R3 技术债 016 收敛——实体名从可变路径段收编进 body）：
//!   POST /flow/identity/list        —— 实体列表（entity ∈ orgs|roles|positions|users）
//!   POST /flow/identity/upsert      —— 新增/更新（entity + 实体 JSON）
//!   POST /flow/identity/delete      —— 软删除（entity + id）
//!   POST /flow/identity/users/roles —— 设置用户角色集合（userId + roleIds）
//!   POST /flow/identity/mode        —— 探测当前身份模式（前端据此决定是否挂工作台）

use axum::Json;
use serde::Deserialize;
use serde_json::{Value, json};

use cmx_flow_identity::{Entity, IdentityStore};

use crate::engine::{current_iam_db_id, identity_is_local};
use crate::resp::{ApiResp, Result};

/// 解析 entity 字段 → Entity，未知则业务错误。
fn parse_entity(seg: &str) -> Result<Entity> {
    Entity::from_str(seg).ok_or_else(|| crate::resp::biz_err(format!("未知身份实体: {seg}")))
}

/// 取内建身份 store（绑当前租户 IAM 库；local 模式 fid_* 表建在该库）。
fn store() -> IdentityStore {
    IdentityStore::new(current_iam_db_id())
}

/// POST /identity/mode —— 返回 {mode, editable}。前端据此决定是否挂身份管理工作台。
#[utoipa::path(
    post,
    path = "/api/flow/v1/identity/mode",
    tag = "身份",
    summary = "探测身份模式（local/external）",
    request_body(content = Value, description = "无请求体（可省略 body）"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn get_mode() -> Result<Json<ApiResp<Value>>> {
    let local = identity_is_local();
    Ok(Json(ApiResp::ok(json!({
        "mode": if local { "local" } else { "external" },
        "editable": local,
    }))))
}

/// 实体列表请求（entity ∈ orgs|roles|positions|users）。
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct IdentityListReq {
    /// 身份实体类型：orgs / roles / positions / users。
    entity: String,
}

/// POST /identity/list —— 实体列表。
#[utoipa::path(
    post,
    path = "/api/flow/v1/identity/list",
    tag = "身份",
    summary = "内建身份实体列表（orgs/roles/positions/users）",
    request_body(content = IdentityListReq, description = "{entity}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn list(Json(req): Json<IdentityListReq>) -> Result<Json<ApiResp<Value>>> {
    let e = parse_entity(&req.entity)?;
    let rows = store()
        .list(e)
        .await
        .map_err(|err| crate::resp::biz_err(format!("查询失败: {err}")))?;
    Ok(Json(ApiResp::ok(json!({ "items": rows }))))
}

/// 实体 upsert 请求（entity + 实体行 JSON）。
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct IdentityUpsertReq {
    /// 身份实体类型：orgs / roles / positions / users。
    entity: String,
    /// 实体行（字段因实体而异，透传给 IdentityStore::upsert）。
    data: Value,
}

/// POST /identity/upsert —— 新增/更新。external 模式拒绝写（只 local 可编辑）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/identity/upsert",
    tag = "身份",
    summary = "upsert 内建身份实体（仅 local 可写）",
    request_body(content = IdentityUpsertReq, description = "{entity, data}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn upsert(Json(req): Json<IdentityUpsertReq>) -> Result<Json<ApiResp<Value>>> {
    if !identity_is_local() {
        return Err(crate::resp::biz_err(
            "当前为外接身份模式（external），内建身份只读；如需内建请设 FLOW_IDENTITY_MODE=local",
        ));
    }
    let e = parse_entity(&req.entity)?;
    let id = store()
        .upsert(e, &req.data)
        .await
        .map_err(|err| crate::resp::biz_err(format!("保存失败: {err}")))?;
    Ok(Json(ApiResp::ok(json!({ "id": id }))))
}

/// 实体删除请求。
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct IdentityDeleteReq {
    /// 身份实体类型：orgs / roles / positions / users。
    entity: String,
    /// 行 id。
    id: String,
}

/// POST /identity/delete —— 软删除。
#[utoipa::path(
    post,
    path = "/api/flow/v1/identity/delete",
    tag = "身份",
    summary = "软删除内建身份实体（仅 local 可写）",
    request_body(content = IdentityDeleteReq, description = "{entity, id}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn delete(Json(req): Json<IdentityDeleteReq>) -> Result<Json<ApiResp<Value>>> {
    if !identity_is_local() {
        return Err(crate::resp::biz_err("当前为外接身份模式（external），内建身份只读"));
    }
    let e = parse_entity(&req.entity)?;
    store()
        .delete(e, &req.id)
        .await
        .map_err(|err| crate::resp::biz_err(format!("删除失败: {err}")))?;
    Ok(Json(ApiResp::ok(json!({ "deleted": req.id }))))
}

/// 设置用户角色集合请求。
#[derive(Debug, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct SetUserRolesReq {
    /// 用户 id。
    user_id: String,
    /// 角色 id 集合（全量覆盖；缺省空数组 = 清空角色，与旧 body 语义一致）。
    #[serde(default)]
    role_ids: Vec<String>,
}

/// POST /identity/users/roles —— 设置用户角色集合（全量覆盖）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/identity/users/roles",
    tag = "身份",
    summary = "设置用户角色集合（全量覆盖）",
    request_body(content = SetUserRolesReq, description = "{userId, roleIds?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn set_user_roles(Json(req): Json<SetUserRolesReq>) -> Result<Json<ApiResp<Value>>> {
    if !identity_is_local() {
        return Err(crate::resp::biz_err("当前为外接身份模式（external），内建身份只读"));
    }
    store()
        .set_user_roles(&req.user_id, &req.role_ids)
        .await
        .map_err(|err| crate::resp::biz_err(format!("设置角色失败: {err}")))?;
    Ok(Json(ApiResp::ok(json!({ "userId": req.user_id, "roleCount": req.role_ids.len() }))))
}
