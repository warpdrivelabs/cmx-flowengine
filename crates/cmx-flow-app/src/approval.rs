/*
 * @Describe: 审批定义域（P0 组织关联抽离）——存储 + 组织图 Pg 实现 + 运行时解析器 + REST 面。
 *
 * 模型（方案 §2.1/§2.2）：一条审批定义 =（流程 def_key × 组织 org_id）整体配置文档，
 * 双表版本化（照 cmx_flow_definition / _version 范式，保存即新版本并激活，版本列表即修改
 * 记录）。节点级 NodeApproval 承载 审批对象/处理方式四态/空策略/自审/表单/抄送。
 *
 * 分层：类型与 trait 在 cmx-flow-model::approval（引擎只依赖 trait）；本文件是 app 层装配——
 * - 表落在**租户运行态库**（同 cmx_flow_*，经 current_flow_db_id() 随请求租户走）；
 * - OrgGraph 直连 **IAM 库**（current_iam_db_id()；identity local 模式查同库 fid_*，
 *   外接 IAM 查 cmx_*，两套表同构：parent_id + path 物化路径）；祖先链 TTL 60s 进程内缓存
 *   在实现内（组织树低频变更，传播延迟 ≤ TTL，文档明示）；
 * - D1 生效组织回退链（param → 发起人主属，两级；无默认组织兜底）封装在 PgApprovalResolver 内，
 *   引擎不读配置、不持 OrgGraph。
 */

use async_trait::async_trait;
use axum::Json;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use cmx_core::model::cell::DataValue;
use cmx_database_pg::{SqlParams, execute_sql, execute_sql_with_params, query_sql_with_params};
use cmx_flow_model::{
    ApprovalDefContent, ApprovalResolver, OrgGraph, OrgSource, ResolvedNodeApproval,
    resolve_by_ancestry,
};
// trait 方法门（Arc<PgApprovalResolver> 上的调用点需 trait 在作用域）。

use crate::engine::{current_flow_db_id, current_iam_db_id, identity_is_local, flow};
use crate::resp::{ApiResp, FlowError, Result};

/// 组织祖先链缓存 TTL（秒）：组织树低频变更，进程内缓存避免每任务两次 IAM 往返；
/// 传播延迟 ≤ TTL（文档明示）。
const ANCESTORS_TTL_SECS: u64 = 60;

// ————————————————————— 存储（租户运行态库） —————————————————————

/// 建表 DDL（幂等）。engine build 时自举一次；生产走 docs/sql/v2/biz 迁移双写。
pub const DDL_STATEMENTS: &[&str] = &[
    r#"CREATE TABLE IF NOT EXISTS cmx_flow_approval_def (
        def_key        VARCHAR(128) NOT NULL,
        org_id         VARCHAR(128) NOT NULL,
        active_version INTEGER      NOT NULL DEFAULT 1,
        updated_at     TIMESTAMPTZ  NOT NULL DEFAULT now(),
        updated_by     VARCHAR(64),
        PRIMARY KEY (def_key, org_id)
    )"#,
    r#"CREATE TABLE IF NOT EXISTS cmx_flow_approval_def_version (
        id           VARCHAR(36) PRIMARY KEY,
        def_key      VARCHAR(128) NOT NULL,
        org_id       VARCHAR(128) NOT NULL,
        version      INTEGER      NOT NULL,
        content      JSONB        NOT NULL,
        note         TEXT,
        activated_at TIMESTAMPTZ  NOT NULL DEFAULT now(),
        activated_by VARCHAR(64),
        CONSTRAINT uq_flow_approval_def_ver UNIQUE (def_key, org_id, version)
    )"#,
    "CREATE INDEX IF NOT EXISTS idx_flow_approval_def_ver_key ON cmx_flow_approval_def_version (def_key, org_id, version DESC)",
];

/// 自举建表（engine build 后调一次）。失败仅告警，不阻断启动。
pub async fn ensure_schema() -> core::result::Result<(), String> {
    for stmt in DDL_STATEMENTS {
        execute_sql(&current_flow_db_id(), None, stmt)
            .await
            .map_err(|e| format!("审批定义建表失败: {e}"))?;
    }
    Ok(())
}

/// 取（def_key, org_id）激活版本内容。无配置 → None。
/// pub 门：handlers 的 form_key 删除护栏扫已装载定义的审批内容用。
pub async fn active_content_pub(def_key: &str, org_id: &str) -> core::result::Result<Option<ApprovalDefContent>, String> {
    active_content(def_key, org_id).await
}

/// 持有某流程审批定义的组织清单（form_key 删除护栏扫描用）。
pub async fn referenced_orgs(def_key: &str) -> core::result::Result<Vec<String>, String> {
    let ds = query_sql_with_params(
        &current_flow_db_id(),
        None,
        "SELECT org_id FROM cmx_flow_approval_def WHERE def_key = $1",
        SqlParams::DataValues(vec![DataValue::String(def_key.to_string())]),
        "approval_ref_orgs",
    )
    .await
    .map_err(|e| format!("查审批定义组织失败: {e}"))?;
    let schema = ds.schema.as_ref();
    Ok(ds.iter().filter_map(|row| get_s_opt(row, schema, "org_id")).collect())
}

async fn active_content(def_key: &str, org_id: &str) -> core::result::Result<Option<ApprovalDefContent>, String> {
    let sql = "SELECT v.content AS content \
         FROM cmx_flow_approval_def d \
         JOIN cmx_flow_approval_def_version v \
           ON v.def_key = d.def_key AND v.org_id = d.org_id AND v.version = d.active_version \
         WHERE d.def_key = $1 AND d.org_id = $2";
    let raw = query_opt_text(
        "approval_def_content",
        sql,
        vec![
            DataValue::String(def_key.to_string()),
            DataValue::String(org_id.to_string()),
        ],
    )
    .await?;
    match raw {
        Some(s) => serde_json::from_str(&s)
            .map(Some)
            .map_err(|e| format!("审批定义内容反序列化失败: {e}")),
        None => Ok(None),
    }
}

/// 某流程是否已被**任一**组织配置过（EXISTS；startable 双口径的列表徽标）。
pub async fn any_org_configured(def_key: &str) -> core::result::Result<bool, String> {
    let ds = query_sql_with_params(
        &current_flow_db_id(),
        None,
        "SELECT 1 AS hit FROM cmx_flow_approval_def WHERE def_key = $1 LIMIT 1",
        SqlParams::DataValues(vec![DataValue::String(def_key.to_string())]),
        "approval_def_any",
    )
    .await
    .map_err(|e| format!("查审批定义覆盖失败: {e}"))?;
    Ok(ds.row_count() > 0)
}

/// 保存（整体新版本 + 激活）。返回新版本号。写审计：activated_by/updated_by 一律取
/// **服务端身份**（current_display_user），忽略 body 传值；变更流水 = 版本表本身。
pub async fn save_def(
    org_graph: &dyn OrgGraph,
    def_key: &str,
    org_id: &str,
    content: &ApprovalDefContent,
    note: Option<&str>,
) -> core::result::Result<i32, FlowError> {
    // 保存校验族（§2.1）：org 必须存在于组织树（防「隐形配置」）+ 结构校验 + 软警告。
    let org_ok = org_graph.org_exists(org_id).await.map_err(msg_err)?;
    if !org_ok {
        return Err(msg_err(format!(
            "组织 {org_id} 不存在（组织树中无此节点），拒绝保存"
        )));
    }
    let violations = content.validate();
    if !violations.is_empty() {
        return Err(FlowError::bad_request(format!(
            "审批定义校验未过: {}",
            violations.join("；")
        )));
    }
    for w in content.warnings() {
        tracing::warn!(def = %def_key, org = %org_id, "{w}");
    }
    let by = crate::tenant::current_display_user();
    let content_json = serde_json::to_string(content).map_err(|e| msg_err(e.to_string()))?;
    let db = current_flow_db_id();
    // 新版本号 = 该 (def, org) 现有最大版本 + 1。
    let next: i32 = query_int(
        "approval_def_next_ver",
        "SELECT COALESCE(MAX(version), 0) + 1 AS n FROM cmx_flow_approval_def_version \
         WHERE def_key = $1 AND org_id = $2",
        vec![
            DataValue::String(def_key.to_string()),
            DataValue::String(org_id.to_string()),
        ],
    )
    .await
    .map_err(msg_err)? as i32;
    let manager = cmx_database_pg::get_default_pg_db_manager();
    let txn = manager.get_transaction_context();
    let txn_id = txn
        .begin(&db)
        .await
        .map_err(|e| msg_err(format!("开事务失败: {e}")))?;
    let ins_ver = "INSERT INTO cmx_flow_approval_def_version \
        (id, def_key, org_id, version, content, note, activated_at, activated_by) \
        VALUES ($1, $2, $3, $4, $5::jsonb, $6, now(), $7)";
    if let Err(e) = execute_sql_with_params(
        &db,
        Some(&txn_id),
        ins_ver,
        SqlParams::DataValues(vec![
            DataValue::String(uuid::Uuid::new_v4().to_string()),
            DataValue::String(def_key.to_string()),
            DataValue::String(org_id.to_string()),
            DataValue::Int(next as i64),
            DataValue::Json(content_json),
            opt_str(note.map(|s| s.to_string())),
            opt_str(by.clone()),
        ]),
    )
    .await
    {
        let _ = txn.rollback(&txn_id).await;
        return Err(msg_err(format!("写版本失败: {e}")));
    }
    let upsert_def = "INSERT INTO cmx_flow_approval_def (def_key, org_id, active_version, updated_at, updated_by) \
        VALUES ($1, $2, $3, now(), $4) \
        ON CONFLICT (def_key, org_id) DO UPDATE SET \
          active_version = EXCLUDED.active_version, updated_at = now(), updated_by = EXCLUDED.updated_by";
    if let Err(e) = execute_sql_with_params(
        &db,
        Some(&txn_id),
        upsert_def,
        SqlParams::DataValues(vec![
            DataValue::String(def_key.to_string()),
            DataValue::String(org_id.to_string()),
            DataValue::Int(next as i64),
            opt_str(by),
        ]),
    )
    .await
    {
        let _ = txn.rollback(&txn_id).await;
        return Err(msg_err(format!("更新激活版本失败: {e}")));
    }
    txn.commit(&txn_id)
        .await
        .map_err(|e| msg_err(format!("提交失败: {e}")))?;
    tracing::info!(def = %def_key, org = %org_id, version = next, "审批定义已保存并激活（新版本）");
    Ok(next)
}

/// 激活历史版本（回滚）。写审计：刷新 updated_by + 版本行 activated_by/at。
pub async fn activate_version(def_key: &str, org_id: &str, version: i32) -> core::result::Result<(), FlowError> {
    let db = current_flow_db_id();
    let by = crate::tenant::current_display_user();
    // 版本必须存在。
    let exists = query_sql_with_params(
        &db,
        None,
        "SELECT 1 AS hit FROM cmx_flow_approval_def_version \
         WHERE def_key = $1 AND org_id = $2 AND version = $3",
        SqlParams::DataValues(vec![
            DataValue::String(def_key.to_string()),
            DataValue::String(org_id.to_string()),
            DataValue::Int(version as i64),
        ]),
        "approval_ver_hit",
    )
    .await
    .map_err(|e| msg_err(format!("查版本失败: {e}")))?;
    if exists.row_count() == 0 {
        return Err(FlowError::bad_request(format!(
            "版本 v{version} 不存在（def={def_key}, org={org_id}）"
        )));
    }
    let manager = cmx_database_pg::get_default_pg_db_manager();
    let txn = manager.get_transaction_context();
    let txn_id = txn
        .begin(&db)
        .await
        .map_err(|e| msg_err(format!("开事务失败: {e}")))?;
    let stmts: Vec<(&str, Vec<DataValue>)> = vec![
        (
            "UPDATE cmx_flow_approval_def SET active_version = $3, updated_at = now(), updated_by = $4 \
             WHERE def_key = $1 AND org_id = $2",
            vec![
                DataValue::String(def_key.to_string()),
                DataValue::String(org_id.to_string()),
                DataValue::Int(version as i64),
                opt_str(by.clone()),
            ],
        ),
        (
            "UPDATE cmx_flow_approval_def_version SET activated_at = now(), activated_by = $4 \
             WHERE def_key = $1 AND org_id = $2 AND version = $3",
            vec![
                DataValue::String(def_key.to_string()),
                DataValue::String(org_id.to_string()),
                DataValue::Int(version as i64),
                opt_str(by),
            ],
        ),
    ];
    for (sql, params) in stmts {
        if let Err(e) =
            execute_sql_with_params(&db, Some(&txn_id), sql, SqlParams::DataValues(params)).await
        {
            let _ = txn.rollback(&txn_id).await;
            return Err(msg_err(format!("激活失败: {e}")));
        }
    }
    txn.commit(&txn_id)
        .await
        .map_err(|e| msg_err(format!("提交失败: {e}")))?;
    tracing::info!(def = %def_key, org = %org_id, version, "审批定义历史版本已激活（回滚）");
    Ok(())
}

/// 删除该组织对该流程的审批定义（含全部版本）。不扫引用（D3 解耦），误删由提交闸兜住。
pub async fn delete_def(def_key: &str, org_id: &str) -> core::result::Result<(), FlowError> {
    let db = current_flow_db_id();
    let by = crate::tenant::current_display_user();
    let manager = cmx_database_pg::get_default_pg_db_manager();
    let txn = manager.get_transaction_context();
    let txn_id = txn
        .begin(&db)
        .await
        .map_err(|e| msg_err(format!("开事务失败: {e}")))?;
    let stmts: Vec<(&str, Vec<DataValue>)> = vec![
        (
            "DELETE FROM cmx_flow_approval_def_version WHERE def_key = $1 AND org_id = $2",
            vec![
                DataValue::String(def_key.to_string()),
                DataValue::String(org_id.to_string()),
            ],
        ),
        (
            "DELETE FROM cmx_flow_approval_def WHERE def_key = $1 AND org_id = $2",
            vec![
                DataValue::String(def_key.to_string()),
                DataValue::String(org_id.to_string()),
            ],
        ),
    ];
    for (sql, params) in stmts {
        if let Err(e) =
            execute_sql_with_params(&db, Some(&txn_id), sql, SqlParams::DataValues(params)).await
        {
            let _ = txn.rollback(&txn_id).await;
            return Err(msg_err(format!("删除失败: {e}")));
        }
    }
    // 审计留痕：行已删、版本表流水随之删除，删除动作以 warn 审计日志留痕（操作人 + 范围）。
    tracing::warn!(def = %def_key, org = %org_id, by = ?by, "审批定义已删除（审计留痕）");
    txn.commit(&txn_id)
        .await
        .map_err(|e| msg_err(format!("提交失败: {e}")))?;
    Ok(())
}

/// 修改记录：版本列表（版本/备注/激活时间/操作人，倒序）——即审计视图。
pub async fn versions_list(def_key: &str, org_id: &str) -> core::result::Result<Vec<Value>, FlowError> {
    let ds = query_sql_with_params(
        &current_flow_db_id(),
        None,
        "SELECT version, note, activated_at, activated_by FROM cmx_flow_approval_def_version \
         WHERE def_key = $1 AND org_id = $2 ORDER BY version DESC",
        SqlParams::DataValues(vec![
            DataValue::String(def_key.to_string()),
            DataValue::String(org_id.to_string()),
        ]),
        "approval_ver_list",
    )
    .await
    .map_err(|e| msg_err(format!("查版本列表失败: {e}")))?;
    let schema = ds.schema.as_ref();
    Ok(ds
        .iter()
        .map(|row| {
            json!({
                "version": get_i(row, schema, "version"),
                "note": get_s_opt(row, schema, "note"),
                "activatedAt": get_ts(row, schema, "activated_at"),
                "activatedBy": get_s_opt(row, schema, "activated_by"),
            })
        })
        .collect())
}

/// 悬空对账：组织树中已不存在的组织仍持有审批定义（组织删除是悬空的合法来源之一）。
pub async fn dangling_defs(org_graph: &PgOrgGraph) -> core::result::Result<Vec<Value>, FlowError> {
    let ds = query_sql_with_params(
        &current_flow_db_id(),
        None,
        "SELECT def_key, org_id, active_version, updated_at, updated_by \
         FROM cmx_flow_approval_def ORDER BY def_key, org_id",
        SqlParams::DataValues(vec![]),
        "approval_dangling_scan",
    )
    .await
    .map_err(|e| msg_err(format!("扫审批定义失败: {e}")))?;
    let schema = ds.schema.as_ref();
    let mut out = Vec::new();
    for row in ds.iter() {
        let org = get_s(row, schema, "org_id");
        let exists = org_graph.org_exists(&org).await.map_err(msg_err).unwrap_or(true);
        if !exists {
            out.push(json!({
                "defKey": get_s(row, schema, "def_key"),
                "orgId": org,
                "activeVersion": get_i(row, schema, "active_version"),
                "updatedAt": get_ts(row, schema, "updated_at"),
                "updatedBy": get_s_opt(row, schema, "updated_by"),
            }));
        }
    }
    Ok(out)
}

// ————————————————————— OrgGraph Pg 实现（IAM 库） —————————————————————

/// 组织图 Pg 实现：直连 IAM 库（identity local → fid_org，外接 → cmx_org；同构双表）。
/// 祖先链进程内 TTL 缓存（仅 TTL 失效；组织树低频变更）。
/// 组织祖先链缓存条目：取值时刻 + 链（Arc 共享，避免克隆长链）。
type OrgAncestorCache = Mutex<HashMap<String, (std::time::Instant, Arc<Vec<String>>)>>;

pub struct PgOrgGraph {
    cache: OrgAncestorCache,
}

impl PgOrgGraph {
    pub fn new() -> Self {
        Self { cache: Mutex::new(HashMap::new()) }
    }

    /// 组织表名（按身份模式；local 模式 fid_* 建在 iam_db 同库，表同构）。
    fn org_table() -> &'static str {
        if identity_is_local() {
            "fid_org"
        } else {
            "cmx_org"
        }
    }

    fn iam_db() -> String {
        current_iam_db_id()
    }
}

impl Default for PgOrgGraph {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl OrgGraph for PgOrgGraph {
    /// 组织祖先链：**含自身**、由近及远（path 长度 DESC）。org 不存在 = Ok(vec![])。
    async fn ancestors(&self, org_id: &str) -> core::result::Result<Vec<String>, String> {
        if let Some((at, v)) = self.cache.lock().expect("祖先链缓存锁中毒").get(org_id)
            && at.elapsed() < std::time::Duration::from_secs(ANCESTORS_TTL_SECS)
        {
            return Ok(v.as_ref().clone());
        }
        let tbl = Self::org_table();
        // path 前缀匹配（分隔符 '/' 修边界）；s.path = a.path 即自身，一并返回，近→远。
        let sql = format!(
            "SELECT a.id AS id FROM {tbl} a JOIN {tbl} s ON s.id = $1 \
             WHERE a.path IS NOT NULL AND s.path IS NOT NULL \
               AND (s.path = a.path OR s.path LIKE a.path || '/%') \
             ORDER BY length(a.path) DESC"
        );
        let ds = query_sql_with_params(
            &Self::iam_db(),
            None,
            &sql,
            SqlParams::DataValues(vec![DataValue::String(org_id.to_string())]),
            "approval_org_ancestors",
        )
        .await
        .map_err(|e| format!("查组织祖先链失败: {e}"))?;
        let schema = ds.schema.as_ref();
        let chain: Vec<String> = ds
            .iter()
            .filter_map(|row| get_s_opt(row, schema, "id"))
            .collect();
        self.cache.lock().expect("祖先链缓存锁中毒").insert(
            org_id.to_string(),
            (std::time::Instant::now(), Arc::new(chain.clone())),
        );
        Ok(chain)
    }

    async fn org_exists(&self, org_id: &str) -> core::result::Result<bool, String> {
        let tbl = Self::org_table();
        let sql = format!("SELECT 1 AS hit FROM {tbl} WHERE id = $1");
        let ds = query_sql_with_params(
            &Self::iam_db(),
            None,
            &sql,
            SqlParams::DataValues(vec![DataValue::String(org_id.to_string())]),
            "approval_org_exists",
        )
        .await
        .map_err(|e| format!("查组织失败: {e}"))?;
        Ok(ds.row_count() > 0)
    }

    /// 用户主属组织 = 首个 position 归属组织（岗位 code 升序取首个，稳定口径）。
    async fn user_primary_org(
        &self,
        user_id: &str,
    ) -> core::result::Result<Option<String>, String> {
        let (up, p) = if identity_is_local() {
            ("fid_user_position", "fid_position")
        } else {
            ("cmx_user_position", "cmx_position")
        };
        let sql = format!(
            "SELECT {p}.org_id AS org_id FROM {up} \
             JOIN {p} ON {p}.id = {up}.position_id \
             WHERE {up}.user_id = $1 AND {p}.org_id IS NOT NULL \
             ORDER BY {p}.code LIMIT 1"
        );
        let ds = query_sql_with_params(
            &Self::iam_db(),
            None,
            &sql,
            SqlParams::DataValues(vec![DataValue::String(user_id.to_string())]),
            "approval_user_org",
        )
        .await
        .map_err(|e| format!("查用户主属组织失败: {e}"))?;
        Ok(ds
            .iter()
            .next()
            .and_then(|row| get_s_opt(row, ds.schema.as_ref(), "org_id")))
    }
}

// ————————————————————— ApprovalResolver Pg 实现（D1 链封装） —————————————————————

/// 审批定义运行时解析器（生产实现）：继承解析 + D1 生效组织回退链。
pub struct PgApprovalResolver {
    org: Arc<PgOrgGraph>,
}

impl PgApprovalResolver {
    pub fn new(org: Arc<PgOrgGraph>) -> Self {
        Self { org }
    }
}

#[async_trait]
impl ApprovalResolver for PgApprovalResolver {
    /// D1：param → 发起人主属（两级；发起流程必须显式设置组织，无默认组织兜底）。
    /// 链尽 → Err（发起闸报错，提示显式传 orgId）。
    async fn effective_org(
        &self,
        param_org: Option<&str>,
        initiator: Option<&str>,
    ) -> core::result::Result<(String, OrgSource), String> {
        if let Some(o) = param_org.map(str::trim).filter(|s| !s.is_empty()) {
            return Ok((o.to_string(), OrgSource::Param));
        }
        if let Some(initiator) = initiator
            && let Some(o) = self.org.user_primary_org(initiator).await?
        {
            return Ok((o, OrgSource::Primary));
        }
        Err("发起未指定组织且发起人无主属组织：请在发起参数显式携带 orgId".to_string())
    }

    /// 继承解析：沿祖先链（含自身）逐级查激活版本，首个 inherit=false 的节点配置命中。
    /// 实现口径：预取链上各组织的配置（链 ≤ 32）后走共享解析核 [`resolve_by_ancestry`]，
    /// 与内存实现同一语义。
    async fn resolve_node(
        &self,
        def_key: &str,
        node_bpmn_id: &str,
        org_id: &str,
    ) -> core::result::Result<Option<ResolvedNodeApproval>, String> {
        let chain = self.org.ancestors(org_id).await?;
        let mut contents: HashMap<String, ApprovalDefContent> = HashMap::new();
        for org in &chain {
            if let Some(c) = active_content(def_key, org).await? {
                contents.insert(org.clone(), c);
            }
        }
        let lookup = |org: &str| contents.get(org).cloned();
        Ok(resolve_by_ancestry(node_bpmn_id, &chain, &lookup))
    }

    /// 批量装载（列表场景）：按 distinct (node, org) 逐对走单节点解析（页大小有界）。
    async fn resolve_nodes(
        &self,
        def_key: &str,
        req: &[(String, String)],
    ) -> core::result::Result<Vec<Option<ResolvedNodeApproval>>, String> {
        let mut out = Vec::with_capacity(req.len());
        for (node, org) in req {
            out.push(self.resolve_node(def_key, node, org).await?);
        }
        Ok(out)
    }
}

// ————————————————————— REST 面（全 POST + JSON body，ops 权限族） —————————————————————

/// ops 权限闸（复用 handlers 的运维角色族：审批定义=「谁有权批什么」的分配规则，组织敏感，
/// 不对普通用户开放）。
fn ensure_approval_access(action: &str) -> Result<()> {
    crate::handlers::ensure_ops_access_pub(action)
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalDefQuery {
    def_key: String,
    org_id: String,
    /// detail 用：看历史版本内容（缺省看激活版本）。
    #[serde(default)]
    version: Option<i32>,
}

/// POST /approval-defs/orgs —— 组织扁平行列表（前端 cmx-web-treeview 组树）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/approval-defs/orgs",
    tag = "审批定义",
    summary = "组织扁平行列表（组树用）",
    request_body(content = Value, description = "无请求体（可省略 body）"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn list_approval_orgs() -> Result<Json<ApiResp<Value>>> {
    ensure_approval_access("查询组织树")?;
    let tbl = PgOrgGraph::org_table();
    let sql = format!("SELECT id, code, name, parent_id, path FROM {tbl} WHERE archived = 0 ORDER BY path");
    let ds = query_sql_with_params(
        &PgOrgGraph::iam_db(),
        None,
        &sql,
        SqlParams::DataValues(vec![]),
        "approval_org_list",
    )
    .await
    .map_err(|e| msg_err(format!("查组织列表失败: {e}")))?;
    let schema = ds.schema.as_ref();
    let items: Vec<Value> = ds
        .iter()
        .map(|row| {
            json!({
                "id": get_s(row, schema, "id"),
                "code": get_s_opt(row, schema, "code"),
                "name": get_s_opt(row, schema, "name"),
                "parentId": get_s_opt(row, schema, "parent_id"),
                "path": get_s_opt(row, schema, "path"),
            })
        })
        .collect();
    Ok(Json(ApiResp::ok(json!({ "orgs": items }))))
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalFlowsQuery {
    #[serde(default)]
    keyword: Option<String>,
    /// 按流程分组过滤（分组 id）；与 ungrouped 互斥（同传 groupId 优先）。
    #[serde(default)]
    group_id: Option<i64>,
    /// true = 只看未分组流程。
    #[serde(default)]
    ungrouped: Option<bool>,
    #[serde(default)]
    page: i64,
    #[serde(default = "default_approval_page_size")]
    page_size: i64,
}

fn default_approval_page_size() -> i64 {
    10
}

/// 从 BPMN XML 轻量提取 userTask（bpmn_id, name）——草稿/未装载定义的审批节点来源。
/// 只认 `<bpmn:userTask` / `<userTask` 开标签（属性顺序无关）；不引 regex 依赖。
/// 注意：混用两种前缀时只取先出现的那种（真实导出不混用）。
fn extract_user_tasks(xml: &str) -> Vec<(String, Option<String>)> {
    fn attr_of(tag: &str, name: &str) -> Option<String> {
        for q in ['"', '\''] {
            let pat = format!("{name}={q}");
            if let Some(p) = tag.find(&pat) {
                let rest = &tag[p + pat.len()..];
                let v: String = rest.chars().take_while(|c| *c != q).collect();
                return Some(v);
            }
        }
        None
    }
    let mut out: Vec<(String, Option<String>)> = Vec::new();
    let mut rest = xml;
    while let Some(p) = rest
        .find("<bpmn:userTask")
        .or_else(|| rest.find("<userTask"))
    {
        let from = &rest[p..];
        let plen = if from.starts_with("<bpmn:userTask") {
            "<bpmn:userTask".len()
        } else {
            "<userTask".len()
        };
        // 防前缀碰撞：<userTaskX 的 X 必须是空白 / '/' / '>' 才算命中
        if !matches!(from[plen..].chars().next(), Some(c) if c.is_whitespace() || c == '/' || c == '>')
        {
            rest = &rest[p + plen..];
            continue;
        }
        let end = from.find('>').unwrap_or(from.len());
        let tag = &from[..end];
        if let Some(id) = attr_of(tag, "id") {
            if !out.iter().any(|(x, _)| x == &id) {
                out.push((id, attr_of(tag, "name")));
            }
        }
        rest = &rest[p + end..];
    }
    out
}

/// POST /approval-defs/flows —— 可配审批的流程列表（**定义库全量口径**：草稿 + 已发布，
/// 与流程定义管理页一致；不是引擎运行态已装载子集——否则草稿/未部署流程在审批定义里不可见）。
/// keyword=key/name 模糊、groupId/ungrouped 分组过滤、page/pageSize **后端分页**（前端只做
/// 页码接线，不做本地切片）。每行附：审批节点 userTask（已装载流程走运行态 IR，否则从草稿
/// XML 轻量提取）+ 审批配置徽标（任一组织有定义即 true，版本表 EXISTS 与装载无关）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/approval-defs/flows",
    tag = "审批定义",
    summary = "已发布流程列表（关键字过滤 + 任一组织配置徽标）",
    request_body(content = ApprovalFlowsQuery, description = "{keyword?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn list_approval_flows(
    Json(q): Json<ApprovalFlowsQuery>,
) -> Result<Json<ApiResp<Value>>> {
    ensure_approval_access("查询流程列表")?;
    let rt = flow().await?;
    let (page, size) = (q.page.max(1), q.page_size.clamp(1, 200));
    let db = current_flow_db_id();

    // —— 过滤条件（SQL 口径对齐 definitions/query）——
    let mut params: Vec<DataValue> = Vec::new();
    let mut pn = 0usize;
    let mut cond = String::new();
    if let Some(kw) = q.keyword.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        pn += 1;
        let kw = kw
            .to_lowercase()
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        cond.push_str(&format!(
            " AND (lower(d.key) LIKE ${pn} ESCAPE '\\' OR lower(d.name) LIKE ${pn} ESCAPE '\\')"
        ));
        params.push(DataValue::String(format!("%{kw}%")));
    }
    if let Some(gid) = q.group_id {
        pn += 1;
        cond.push_str(&format!(" AND d.group_id = ${pn}"));
        params.push(DataValue::Int(gid));
    } else if q.ungrouped == Some(true) {
        cond.push_str(" AND d.group_id IS NULL");
    }

    // —— 总数 ——
    let total: i64 = {
        let ds = query_sql_with_params(
            &db,
            None,
            &format!("SELECT COUNT(*) AS n FROM cmx_flow_definition d WHERE 1=1{cond}"),
            SqlParams::DataValues(params.clone()),
            "approval_flow_count",
        )
        .await
        .map_err(|e| FlowError::bad_request(format!("查流程总数失败: {e}")))?;
        let schema = ds.schema.as_ref();
        ds.iter()
            .next()
            .and_then(|row| match row.get_by_name(schema, "n") {
                Some(DataValue::Int(v)) => Some(*v),
                _ => None,
            })
            .unwrap_or(0)
    };

    // —— 分页行（LEFT JOIN 分组表取名；更新时间倒序）——
    let offset = (page - 1) * size;
    let sql = format!(
        "SELECT d.key, d.name, d.state, d.active_version, d.group_id, g.name AS group_name \
         FROM cmx_flow_definition d LEFT JOIN cmx_flow_def_group g ON g.id = d.group_id \
         WHERE 1=1{cond} ORDER BY d.updated_at DESC LIMIT {size} OFFSET {offset}"
    );
    let ds = query_sql_with_params(
        &db,
        None,
        &sql,
        SqlParams::DataValues(params),
        "approval_flow_page",
    )
    .await
    .map_err(|e| FlowError::bad_request(format!("查流程列表失败: {e}")))?;
    let schema = ds.schema.as_ref();
    let get_i = |row: &cmx_core::model::data::dataset::Row, sch: &cmx_core::model::data::dataset::Schema, col: &str| -> Option<i64> {
        match row.get_by_name(sch, col) {
            Some(DataValue::Int(v)) => Some(*v),
            _ => None,
        }
    };

    let page_keys: Vec<String> = ds
        .iter()
        .map(|row| get_s(row, schema, "key"))
        .filter(|k| !k.is_empty())
        .collect();

    // —— 已装载流程的 userTask（运行态 IR，一次读锁内收集后即放锁）——
    let ir_tasks: HashMap<String, Vec<(String, Option<String>)>> = {
        use cmx_flow_model::NodeKind;
        let defs_ir = rt.definitions.read().await;
        defs_ir
            .iter()
            .map(|d| {
                let tasks: Vec<(String, Option<String>)> = d
                    .nodes
                    .iter()
                    .filter(|n| matches!(n.kind, NodeKind::UserTask(_)))
                    .map(|n| (n.bpmn_id.clone(), n.name.clone()))
                    .collect();
                (d.key.clone(), tasks)
            })
            .collect()
    };

    // —— 本页 key 批量查「任一组织已配置」（避免逐行 N+1）——
    let configured: std::collections::HashSet<String> = if page_keys.is_empty() {
        Default::default()
    } else {
        let keys_json = serde_json::to_string(&page_keys).unwrap_or_else(|_| "[]".into());
        let ds = query_sql_with_params(
            &db,
            None,
            "SELECT DISTINCT def_key FROM cmx_flow_approval_def \
             WHERE def_key IN (SELECT k FROM jsonb_array_elements_text($1::jsonb) AS t(k))",
            SqlParams::DataValues(vec![DataValue::Json(keys_json)]),
            "approval_flow_cfg",
        )
        .await
        .map_err(|e| FlowError::bad_request(format!("查审批配置徽标失败: {e}")))?;
        let sch = ds.schema.as_ref();
        ds.iter()
            .map(|row| get_s(row, sch, "def_key"))
            .filter(|k| !k.is_empty())
            .collect()
    };

    // —— 未装载流程：批量取草稿 XML 轻量提取 userTask（页大小有界，单次批量查询）——
    let need_xml: Vec<String> = page_keys
        .iter()
        .filter(|k| !ir_tasks.contains_key(*k))
        .cloned()
        .collect();
    let mut xml_map: HashMap<String, String> = HashMap::new();
    if !need_xml.is_empty() {
        let keys_json = serde_json::to_string(&need_xml).unwrap_or_else(|_| "[]".into());
        let ds = query_sql_with_params(
            &db,
            None,
            "SELECT key, COALESCE(draft_xml, '') AS draft_xml FROM cmx_flow_definition \
             WHERE key IN (SELECT k FROM jsonb_array_elements_text($1::jsonb) AS t(k))",
            SqlParams::DataValues(vec![DataValue::Json(keys_json)]),
            "approval_flow_xml",
        )
        .await
        .map_err(|e| FlowError::bad_request(format!("取流程草稿失败: {e}")))?;
        let sch = ds.schema.as_ref();
        for row in ds.iter() {
            let key = get_s(row, sch, "key");
            let xml = get_s(row, sch, "draft_xml");
            if !key.is_empty() {
                xml_map.insert(key, xml);
            }
        }
    }

    let items: Vec<Value> = ds
        .iter()
        .map(|row| {
            let key = get_s(row, schema, "key");
            let tasks = ir_tasks.get(&key).cloned().unwrap_or_else(|| {
                extract_user_tasks(xml_map.get(&key).map(String::as_str).unwrap_or(""))
            });
            let nodes: Vec<Value> = tasks
                .iter()
                .map(|(id, nm)| json!({ "id": id, "name": nm }))
                .collect();
            json!({
                "key": key,
                "name": get_s_opt(row, schema, "name"),
                "state": get_s(row, schema, "state"),
                "version": get_i(row, schema, "active_version"),
                "groupId": get_i(row, schema, "group_id"),
                "groupName": get_s_opt(row, schema, "group_name"),
                "approvalNodes": nodes,
                "anyOrgConfigured": configured.contains(&key),
            })
        })
        .collect();
    Ok(Json(ApiResp::ok(
        json!({ "flows": items, "total": total, "page": page, "pageSize": size }),
    )))
}

/// POST /approval-defs/detail —— 取（defKey, orgId）激活（或指定历史）版本内容；无则空文档。
#[utoipa::path(
    post,
    path = "/api/flow/v1/approval-defs/detail",
    tag = "审批定义",
    summary = "取 (defKey, orgId) 激活（或指定历史）版本内容",
    request_body(content = ApprovalDefQuery, description = "{defKey, orgId, version?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn approval_detail(Json(q): Json<ApprovalDefQuery>) -> Result<Json<ApiResp<Value>>> {
    ensure_approval_access("查询审批定义")?;
    let rt = flow().await?;
    let content = if let Some(v) = q.version {
        version_content(&q.def_key, &q.org_id, v).await?
    } else {
        active_content(&q.def_key, &q.org_id).await.map_err(msg_err)?
    };
    let node_names = node_names_of(&rt, &q.def_key).await;
    let active = current_active_version(&q.def_key, &q.org_id).await;
    Ok(Json(ApiResp::ok(json!({
        "defKey": q.def_key,
        "orgId": q.org_id,
        "activeVersion": active,
        "nodes": content.map(|c| c.nodes).unwrap_or_default(),
        "nodeNames": node_names,
    }))))
}

async fn version_content(
    def_key: &str,
    org_id: &str,
    version: i32,
) -> core::result::Result<Option<ApprovalDefContent>, FlowError> {
    let ds = query_sql_with_params(
        &current_flow_db_id(),
        None,
        "SELECT content FROM cmx_flow_approval_def_version \
         WHERE def_key = $1 AND org_id = $2 AND version = $3",
        SqlParams::DataValues(vec![
            DataValue::String(def_key.to_string()),
            DataValue::String(org_id.to_string()),
            DataValue::Int(version as i64),
        ]),
        "approval_ver_content",
    )
    .await
    .map_err(|e| msg_err(format!("查版本内容失败: {e}")))?;
    let Some(row) = ds.iter().next() else {
        return Err(FlowError::bad_request(format!("版本 v{version} 不存在")));
    };
    let raw = match row.get_by_name(ds.schema.as_ref(), "content") {
        Some(DataValue::Json(s)) => s,
        Some(DataValue::String(s)) => s,
        _ => return Ok(None),
    };
    serde_json::from_str(raw)
        .map(Some)
        .map_err(|e| msg_err(format!("版本内容反序列化失败: {e}")))
}

async fn current_active_version(def_key: &str, org_id: &str) -> Option<i32> {
    let ds = query_sql_with_params(
        &current_flow_db_id(),
        None,
        "SELECT active_version FROM cmx_flow_approval_def WHERE def_key = $1 AND org_id = $2",
        SqlParams::DataValues(vec![
            DataValue::String(def_key.to_string()),
            DataValue::String(org_id.to_string()),
        ]),
        "approval_active_ver",
    )
    .await
    .ok()?;
    let schema = ds.schema.as_ref();
    ds.iter().next().and_then(|row| {
        row.get_by_name(schema, "active_version")
            .and_then(|v| match v {
                DataValue::Int(i) => Some(*i as i32),
                _ => None,
            })
    })
}

/// 已装载定义的 userTask 节点名对照（bpmn_id → name）。
async fn node_names_of(rt: &crate::engine::FlowRuntime, def_key: &str) -> Value {
    let defs = rt.definitions.read().await;
    match defs.iter().find(|d| d.key == def_key) {
        Some(d) => {
            let m: serde_json::Map<String, Value> = d
                .nodes
                .iter()
                .filter(|n| matches!(n.kind, cmx_flow_model::NodeKind::UserTask(_)))
                .map(|n| (n.bpmn_id.clone(), json!(n.name)))
                .collect();
            Value::Object(m)
        }
        None => Value::Null,
    }
}

/// POST /approval-defs/coverage —— 继承解析预览：每节点最终生效配置来自哪个组织
/// （工作台高亮 + 保存 diff + 悬空对账复用）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/approval-defs/coverage",
    tag = "审批定义",
    summary = "继承解析预览：每节点生效配置来自哪个组织",
    request_body(content = ApprovalDefQuery, description = "{defKey, orgId}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn approval_coverage(Json(q): Json<ApprovalDefQuery>) -> Result<Json<ApiResp<Value>>> {
    ensure_approval_access("审批定义覆盖预览")?;
    let rt = flow().await?;
    let node_names = node_names_of(&rt, &q.def_key).await;
    let nodes = node_names
        .as_object()
        .map(|m| m.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    let mut items = Vec::new();
    for node in &nodes {
        let hit = rt
            .approval_resolver
            .resolve_node(&q.def_key, node, &q.org_id)
            .await
            .map_err(msg_err)?;
        items.push(json!({
            "nodeBpmnId": node,
            "nodeName": node_names.get(node).cloned().unwrap_or(Value::Null),
            "resolved": hit.is_some(),
            "resolvedFromOrg": hit.as_ref().map(|h| h.resolved_from_org.clone()),
            "mode": hit.as_ref().map(|h| h.approval.mode),
        }));
    }
    Ok(Json(ApiResp::ok(json!({
        "defKey": q.def_key,
        "orgId": q.org_id,
        "nodes": items,
    }))))
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct StartableQuery {
    #[serde(default)]
    def_key: Option<String>,
    #[serde(default)]
    org_id: Option<String>,
}

/// POST /approval-defs/startable —— 双口径：传 orgId → 每节点 ok/missing（发起前预览）；
/// 不传 → 该流程是否已被任一组织配置（EXISTS，供流程列表「未被任何组织配置」徽标——
/// 列表页无组织上下文，不用默认组织口径防误报）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/approval-defs/startable",
    tag = "审批定义",
    summary = "发起预览（双口径：orgId→逐节点 / 缺省→任一组织 EXISTS）",
    request_body(content = StartableQuery, description = "{defKey, orgId?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn approval_startable(Json(q): Json<StartableQuery>) -> Result<Json<ApiResp<Value>>> {
    ensure_approval_access("发起预览")?;
    let org = q.org_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let def_key = q.def_key.as_deref().map(str::trim).filter(|s| !s.is_empty());
    match (def_key, org) {
        (Some(def_key), Some(org_id)) => {
            let rt = flow().await?;
            let node_names = node_names_of(&rt, def_key).await;
            let nodes = node_names
                .as_object()
                .map(|m| m.keys().cloned().collect::<Vec<_>>())
                .unwrap_or_default();
            let mut items = Vec::new();
            for node in &nodes {
                let ok = rt
                    .approval_resolver
                    .resolve_node(def_key, node, org_id)
                    .await
                    .map_err(msg_err)?
                    .is_some();
                items.push(json!({ "nodeBpmnId": node, "ok": ok }));
            }
            Ok(Json(ApiResp::ok(json!({
                "defKey": def_key, "orgId": org_id, "nodes": items,
            }))))
        }
        (Some(def_key), None) => {
            let configured = any_org_configured(def_key).await.map_err(msg_err)?;
            Ok(Json(ApiResp::ok(
                json!({ "defKey": def_key, "anyOrgConfigured": configured }),
            )))
        }
        _ => Err(FlowError::bad_request("需提供 defKey（orgId 可选）")),
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalSaveReq {
    def_key: String,
    org_id: String,
    /// 内容文档：{ nodes: { [bpmnId]: NodeApproval } }（serde camelCase 契约见 model::approval）。
    /// 内核 ApprovalDefContent 不入 schema 树（红线：cmx-flow-model 不加 utoipa 依赖），按通用对象展示。
    #[schema(value_type = Object)]
    content: ApprovalDefContent,
    #[serde(default)]
    note: Option<String>,
}

/// POST /approval-defs/save —— 保存（整体新版本 + 激活）。确认弹框 diff 由前端复用 coverage。
#[utoipa::path(
    post,
    path = "/api/flow/v1/approval-defs/save",
    tag = "审批定义",
    summary = "保存（整体新版本+激活；服务端身份审计）",
    request_body(content = ApprovalSaveReq, description = "{defKey, orgId, content:{nodes}, note?}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn approval_save(Json(req): Json<ApprovalSaveReq>) -> Result<Json<ApiResp<Value>>> {
    ensure_approval_access("保存审批定义")?;
    let rt = flow().await?;
    let version =
        save_def(rt.org_graph.as_ref(), &req.def_key, &req.org_id, &req.content, req.note.as_deref())
            .await?;
    Ok(Json(ApiResp::ok(json!({
        "defKey": req.def_key,
        "orgId": req.org_id,
        "version": version,
    }))))
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalActivateReq {
    def_key: String,
    org_id: String,
    version: i32,
}

/// POST /approval-defs/versions/activate —— 激活历史版本（回滚）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/approval-defs/versions/activate",
    tag = "审批定义",
    summary = "激活历史版本（回滚）",
    request_body(content = ApprovalActivateReq, description = "{defKey, orgId, version}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn approval_activate_version(
    Json(req): Json<ApprovalActivateReq>,
) -> Result<Json<ApiResp<Value>>> {
    ensure_approval_access("激活审批定义版本")?;
    activate_version(&req.def_key, &req.org_id, req.version).await?;
    Ok(Json(ApiResp::ok(json!({
        "defKey": req.def_key, "orgId": req.org_id, "activeVersion": req.version,
    }))))
}

/// POST /approval-defs/versions/list —— 修改记录（版本列表即审计视图）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/approval-defs/versions/list",
    tag = "审批定义",
    summary = "修改记录（版本列表即审计视图）",
    request_body(content = ApprovalDefQuery, description = "{defKey, orgId}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn approval_versions_list(Json(q): Json<ApprovalDefQuery>) -> Result<Json<ApiResp<Value>>> {
    ensure_approval_access("查询修改记录")?;
    let versions = versions_list(&q.def_key, &q.org_id).await?;
    Ok(Json(ApiResp::ok(json!({
        "defKey": q.def_key, "orgId": q.org_id, "versions": versions,
    }))))
}

/// POST /approval-defs/delete —— 删除该组织对该流程的审批定义（含全部版本）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/approval-defs/delete",
    tag = "审批定义",
    summary = "删除该组织对该流程的审批定义",
    request_body(content = ApprovalDefQuery, description = "{defKey, orgId}"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn approval_delete(Json(q): Json<ApprovalDefQuery>) -> Result<Json<ApiResp<Value>>> {
    ensure_approval_access("删除审批定义")?;
    delete_def(&q.def_key, &q.org_id).await?;
    Ok(Json(ApiResp::ok(json!({ "deleted": true }))))
}

/// POST /approval-defs/dangling —— 悬空对账（组织树中已不存在的组织仍持有配置）。
#[utoipa::path(
    post,
    path = "/api/flow/v1/approval-defs/dangling",
    tag = "审批定义",
    summary = "悬空对账（组织树已删除但配置残留）",
    request_body(content = Value, description = "无请求体（可省略 body）"),
    responses(
        (status = 200, description = "统一信封 {code,msg,data}", body = ApiResp<Value>),
    )
)]
pub async fn approval_dangling() -> Result<Json<ApiResp<Value>>> {
    ensure_approval_access("悬空对账")?;
    let rt = flow().await?;
    let items = dangling_defs(&rt.org_graph).await?;
    Ok(Json(ApiResp::ok(json!({ "dangling": items }))))
}

// ————————————————————— 小工具 —————————————————————

/// 查首行单文本列（content jsonb 读回 DataValue::Json(String)）。
async fn query_opt_text(
    tag: &str,
    sql: &str,
    params: Vec<DataValue>,
) -> core::result::Result<Option<String>, String> {
    let ds = query_sql_with_params(&current_flow_db_id(), None, sql, SqlParams::DataValues(params), tag)
        .await
        .map_err(|e| format!("查询失败: {e}"))?;
    Ok(ds.iter().next().and_then(|row| match row.get_by_name(ds.schema.as_ref(), "content") {
        Some(DataValue::Json(s)) => Some(s.clone()),
        Some(DataValue::String(s)) => Some(s.clone()),
        _ => None,
    }))
}

/// 查首行单整数列。
async fn query_int(tag: &str, sql: &str, params: Vec<DataValue>) -> core::result::Result<i64, String> {
    let ds = query_sql_with_params(&current_flow_db_id(), None, sql, SqlParams::DataValues(params), tag)
        .await
        .map_err(|e| format!("查询失败: {e}"))?;
    let schema = ds.schema.as_ref();
    ds.iter()
        .next()
        .and_then(|row| row.get_by_name(schema, "n"))
        .and_then(|v| match v {
            DataValue::Int(i) => Some(*i),
            _ => None,
        })
        .ok_or_else(|| "查询结果缺整数列 n".to_string())
}

fn msg_err(e: String) -> FlowError {
    crate::resp::biz_err(e)
}

fn opt_str(v: Option<String>) -> DataValue {
    match v {
        Some(s) if !s.trim().is_empty() => DataValue::String(s),
        _ => DataValue::Null,
    }
}

fn get_s(
    row: &cmx_core::model::data::dataset::Row,
    schema: &cmx_core::model::data::dataset::Schema,
    col: &str,
) -> String {
    get_s_opt(row, schema, col).unwrap_or_default()
}

fn get_s_opt(
    row: &cmx_core::model::data::dataset::Row,
    schema: &cmx_core::model::data::dataset::Schema,
    col: &str,
) -> Option<String> {
    match row.get_by_name(schema, col) {
        Some(DataValue::String(s)) => Some(s.clone()),
        Some(DataValue::ShortStr(s)) | Some(DataValue::LongStr(s)) => Some(s.to_string()),
        Some(DataValue::Json(s)) => Some(s.clone()),
        _ => None,
    }
}

fn get_i(
    row: &cmx_core::model::data::dataset::Row,
    schema: &cmx_core::model::data::dataset::Schema,
    col: &str,
) -> Option<i64> {
    match row.get_by_name(schema, col) {
        Some(DataValue::Int(v)) => Some(*v),
        _ => None,
    }
}

fn get_ts(
    row: &cmx_core::model::data::dataset::Row,
    schema: &cmx_core::model::data::dataset::Schema,
    col: &str,
) -> Option<String> {
    match row.get_by_name(schema, col) {
        Some(DataValue::DateTime(dt)) => Some(dt.to_rfc3339()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cmx_flow_model::{ApprovalMode, EmptyPolicy, NodeApproval};

    /// 序列化契约：NodeApproval camelCase + 全缺省可省；ApprovalDefContent.nodes 按 bpmn_id。
    #[test]
    fn content_roundtrip() {
        let mut c = ApprovalDefContent::default();
        let n = NodeApproval {
            mode: ApprovalMode::Any,
            empty_policy: EmptyPolicy::AutoPass,
            inherit: false,
            ..NodeApproval::default()
        };
        c.nodes.insert("n1".into(), n);
        let j = serde_json::to_string(&c).unwrap();
        assert!(j.contains("\"mode\":\"ANY\""));
        assert!(j.contains("\"emptyPolicy\":\"AUTO_PASS\""));
        let back: ApprovalDefContent = serde_json::from_str(&j).unwrap();
        assert_eq!(back, c);
    }
}
