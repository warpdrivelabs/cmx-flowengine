/*
 * @Describe: PgIamAssigneeResolver —— 候选人解析器的 PG/IAM 实现（M4.1）。
 *
 * 实现 cmx-flow-model::AssigneeResolver：把 role/position/org 引用解析成真实用户 id。
 * 复用现有 IAM 表（cmx_user_role / cmx_role）+ M4 新建表（cmx_user_position / cmx_org）：
 *   - User(id)       → 该 id 本身（校验存在性可选，这里直接返回）
 *   - Role(code)     → cmx_role 按 code 找 role_id → cmx_user_role 反查启用用户
 *   - Position(code) → cmx_position 按 code 找 id → cmx_user_position 反查用户
 *   - Org(id)        → cmx_user.org_id 命中该部门（含子树，用 cmx_org.path 前缀匹配）的用户
 *
 * 只读查询，走 cmx-database-pg 的 query_sql。引擎通过 AssigneeResolver trait 依赖它，不直接
 * 依赖 IAM crate——保持引擎中立。
 */

use async_trait::async_trait;
use cmx_core::model::cell::DataValue;
use cmx_database_pg::{SqlParams, query_sql_with_params};
use cmx_flow_model::{
    AssigneeResolver, CandidateKind, CandidateRef, ResolveContext, ResolveError, ResolveResult,
};

/// PG/IAM 候选人解析器。持目标 db_id，所有查询走该库。
#[derive(Clone)]
pub struct PgIamAssigneeResolver {
    db_id: String,
}

impl PgIamAssigneeResolver {
    /// 用指定 db_id 构建（须已在 cmx-database-pg 注册数据源）。
    pub fn new(db_id: impl Into<String>) -> Self {
        Self {
            db_id: db_id.into(),
        }
    }

    /// 执行一条只返回单列 user_id 的查询（值参数化），收集成 Vec<String>。
    async fn query_user_ids(
        &self,
        sql: &str,
        params: SqlParams,
        tag: &str,
    ) -> ResolveResult<Vec<String>> {
        let ds = query_sql_with_params(&self.db_id, None, sql, params, tag)
            .await
            .map_err(|e| ResolveError::Backend(format!("查询用户失败: {e}")))?;
        let schema = ds.schema.as_ref();
        let mut out = Vec::with_capacity(ds.row_count());
        for row in ds.iter() {
            if let Some(DataValue::String(s)) = row.get_by_name(schema, "user_id") {
                out.push(s.clone());
            } else if let Some(DataValue::ShortStr(s)) = row.get_by_name(schema, "user_id") {
                out.push(s.to_string());
            }
        }
        Ok(out)
    }

    /// 取某组织的领导 user_id（cmx_org.leader_user_id）。空/无领导 → 空 Vec。
    async fn org_leader(&self, org_id: &str) -> ResolveResult<Vec<String>> {
        let sql = "SELECT o.leader_user_id AS user_id FROM cmx_org o \
             WHERE o.id = $1 AND o.leader_user_id IS NOT NULL AND o.leader_user_id <> ''";
        self.query_user_ids(sql, one_str(org_id), "resolve_org_leader")
            .await
    }

    /// 取某用户所属组织的领导（用户的部门领导）：cmx_user.org_id → cmx_org.leader_user_id。
    async fn leader_of_user(&self, user_id: &str) -> ResolveResult<Vec<String>> {
        let sql = "SELECT o.leader_user_id AS user_id \
             FROM cmx_user u JOIN cmx_org o ON o.id = u.org_id \
             WHERE u.id = $1 AND o.leader_user_id IS NOT NULL AND o.leader_user_id <> ''";
        self.query_user_ids(sql, one_str(user_id), "resolve_user_leader")
            .await
    }
}

/// 单值字符串参数（017：全参数化替代 esc 拼接）。
fn one_str(v: &str) -> SqlParams {
    SqlParams::DataValues(vec![DataValue::String(v.to_string())])
}

#[async_trait]
impl AssigneeResolver for PgIamAssigneeResolver {
    async fn resolve(&self, candidate: &CandidateRef) -> ResolveResult<Vec<String>> {
        match candidate.kind {
            // 指定用户：就是该 id 本身。
            CandidateKind::User => Ok(vec![candidate.value.clone()]),

            // 角色：cmx_role.code → role_id → cmx_user_role 反查（仅未归档）。
            CandidateKind::Role => {
                let sql = "SELECT ur.user_id AS user_id \
                     FROM cmx_user_role ur \
                     JOIN cmx_role r ON r.id = ur.role_id \
                     WHERE r.code = $1 AND r.archived = 0 AND ur.archived = 0";
                self.query_user_ids(sql, one_str(&candidate.value), "resolve_role")
                    .await
            }

            // 岗位：cmx_position.code → id → cmx_user_position 反查。
            CandidateKind::Position => {
                let sql = "SELECT up.user_id AS user_id \
                     FROM cmx_user_position up \
                     JOIN cmx_position p ON p.id = up.position_id \
                     WHERE p.code = $1 AND p.archived = 0 AND up.archived = 0";
                self.query_user_ids(sql, one_str(&candidate.value), "resolve_position")
                    .await
            }

            // 部门：取该部门及其子树（cmx_org.path 前缀）下所有用户。$1 复用两次，参数只传一份。
            CandidateKind::Org => {
                let sql = "SELECT u.id AS user_id \
                     FROM cmx_user u \
                     WHERE u.archived = 0 AND u.org_id IN ( \
                        SELECT o.id FROM cmx_org o \
                        JOIN cmx_org root ON root.id = $1 \
                        WHERE o.path LIKE root.path || '%' OR o.id = $1 \
                     )";
                self.query_user_ids(sql, one_str(&candidate.value), "resolve_org")
                    .await
            }

            // 关系型：orgLeader(orgId) 显式给了组织 → 直接解析；无 orgId 或发起人相关的，
            // 无上下文时无法解析（走 resolve_with），这里返回空（宽容，不报错）。
            CandidateKind::OrgLeader => {
                if candidate.value.is_empty() {
                    Ok(Vec::new())
                } else {
                    self.org_leader(&candidate.value).await
                }
            }
            CandidateKind::Initiator | CandidateKind::InitiatorLeader => Ok(Vec::new()),
        }
    }

    /// 带上下文解析：关系型引用在此拿到 initiator / 实例组织，解析成真实用户。
    async fn resolve_with(
        &self,
        candidate: &CandidateRef,
        ctx: &ResolveContext,
    ) -> ResolveResult<Vec<String>> {
        match candidate.kind {
            // 部门领导：显式 orgId 优先，否则用实例所属组织。
            CandidateKind::OrgLeader => {
                let org = if !candidate.value.is_empty() {
                    Some(candidate.value.clone())
                } else {
                    ctx.org_id.clone()
                };
                match org {
                    Some(o) => self.org_leader(&o).await,
                    None => Ok(Vec::new()),
                }
            }
            // 发起人本人。
            CandidateKind::Initiator => Ok(ctx
                .initiator
                .clone()
                .filter(|s| !s.is_empty())
                .into_iter()
                .collect()),
            // 发起人上级：发起人所属组织的领导。
            CandidateKind::InitiatorLeader => match ctx.initiator.as_deref() {
                Some(u) if !u.is_empty() => self.leader_of_user(u).await,
                _ => Ok(Vec::new()),
            },
            // 非关系型：与无上下文版本一致。
            _ => self.resolve(candidate).await,
        }
    }
}
