/*
 * @Describe: 运行态 DTO ↔ SQL 行/参数 的映射。
 *
 * 写路径：DTO → (sql, SqlParams::DataValues)，参数化绑定。可空 TIMESTAMPTZ 列的 None 值
 * 用 DataValue::NullTyped(Timestamp)（tokio-postgres 严格类型，裸 Null 绑 TIMESTAMPTZ 会
 * WrongType）；其余可空文本列可用裸 Null。
 * 读路径：DataSet 首行 → DTO，按列名取值，jsonb 列以 DataValue::Json(String) 回来。
 */

use chrono::{DateTime, Utc};
use cmx_core::model::cell::{DataValue, SqlTypeMarker};
use cmx_core::model::data::dataset::DataSet;
use cmx_database_pg::SqlParams;
use cmx_flow_model::{
    ActivityRecord, AsyncJob, CandidateKind, CcRecord, CcSummary, DeadLetterJob, DueJob,
    InstanceState, InstanceSummary, MessageSubscription, MessageSubscriptionKind, MiScope,
    ProcessInstance, StoreError, StoreResult, Task, TaskCandidate, TaskDelegation, TimerJob,
    TimerJobKind, Token, TokenState, Variables,
};
use serde_json::Value as JsonValue;

// ============================ 状态 <-> 文本 ============================

/// InstanceState → 存储文本。
pub fn instance_state_str(s: InstanceState) -> &'static str {
    match s {
        InstanceState::Active => "ACTIVE",
        InstanceState::Suspended => "SUSPENDED",
        InstanceState::Completed => "COMPLETED",
        InstanceState::Terminated => "TERMINATED",
    }
}

/// 存储文本 → InstanceState。
fn parse_instance_state(s: &str) -> StoreResult<InstanceState> {
    match s {
        "ACTIVE" => Ok(InstanceState::Active),
        "SUSPENDED" => Ok(InstanceState::Suspended),
        "COMPLETED" => Ok(InstanceState::Completed),
        "TERMINATED" => Ok(InstanceState::Terminated),
        other => Err(StoreError::Backend(format!("未知实例状态: {other}"))),
    }
}

/// TokenState → 存储文本。
pub fn token_state_str(s: TokenState) -> &'static str {
    match s {
        TokenState::Active => "ACTIVE",
        TokenState::Waiting => "WAITING",
        TokenState::Joining => "JOINING",
        TokenState::WaitingSubflow => "WAITING_SUBFLOW",
        TokenState::WaitingMessage => "WAITING_MESSAGE",
        TokenState::WaitingTimer => "WAITING_TIMER",
        TokenState::WaitingAsync => "WAITING_ASYNC",
        TokenState::WaitingEventGateway => "WAITING_EVENT_GATEWAY",
        TokenState::Incident => "INCIDENT",
        TokenState::Ended => "ENDED",
    }
}

/// 存储文本 → TokenState。
fn parse_token_state(s: &str) -> StoreResult<TokenState> {
    match s {
        "ACTIVE" => Ok(TokenState::Active),
        "WAITING" => Ok(TokenState::Waiting),
        "JOINING" => Ok(TokenState::Joining),
        "WAITING_SUBFLOW" => Ok(TokenState::WaitingSubflow),
        "WAITING_MESSAGE" => Ok(TokenState::WaitingMessage),
        "WAITING_TIMER" => Ok(TokenState::WaitingTimer),
        "WAITING_ASYNC" => Ok(TokenState::WaitingAsync),
        "WAITING_EVENT_GATEWAY" => Ok(TokenState::WaitingEventGateway),
        "INCIDENT" => Ok(TokenState::Incident),
        "ENDED" => Ok(TokenState::Ended),
        other => Err(StoreError::Backend(format!("未知令牌状态: {other}"))),
    }
}

/// CandidateKind → 存储文本（M4.1；P0 补关系型）。
fn candidate_kind_str(k: CandidateKind) -> &'static str {
    match k {
        CandidateKind::User => "USER",
        CandidateKind::Role => "ROLE",
        CandidateKind::Position => "POSITION",
        CandidateKind::Org => "ORG",
        CandidateKind::OrgLeader => "ORG_LEADER",
        CandidateKind::Initiator => "INITIATOR",
        CandidateKind::InitiatorLeader => "INITIATOR_LEADER",
    }
}

/// 存储文本 → CandidateKind。
fn parse_candidate_kind(s: &str) -> StoreResult<CandidateKind> {
    match s {
        "USER" => Ok(CandidateKind::User),
        "ROLE" => Ok(CandidateKind::Role),
        "POSITION" => Ok(CandidateKind::Position),
        "ORG" => Ok(CandidateKind::Org),
        "ORG_LEADER" => Ok(CandidateKind::OrgLeader),
        "INITIATOR" => Ok(CandidateKind::Initiator),
        "INITIATOR_LEADER" => Ok(CandidateKind::InitiatorLeader),
        other => Err(StoreError::Backend(format!("未知候选类型: {other}"))),
    }
}

// ============================ 可空值助手 ============================

/// Option<String> → DataValue（可空文本列，None 用裸 Null 即可）。
/// pub：incident 台账等旁路写入复用（store.rs 直调）。
pub fn opt_text(v: &Option<String>) -> DataValue {
    match v {
        Some(s) => DataValue::String(s.clone()),
        // 可空文本列的 None 必须带类型标记：某些 tokio-postgres 版本对裸 Null 绑 VARCHAR 会
        // "error serializing parameter"（org_id 等列真机复现）。与 opt_ts/opt_json 一致用 NullTyped。
        None => DataValue::NullTyped(SqlTypeMarker::Text),
    }
}

/// Option<DateTime<Utc>> → DataValue（可空 TIMESTAMPTZ 列，None 必须带类型标记）。
fn opt_ts(v: &Option<DateTime<Utc>>) -> DataValue {
    match v {
        Some(t) => DataValue::DateTime(*t),
        None => DataValue::NullTyped(SqlTypeMarker::Timestamp),
    }
}

/// Option<serde_json::Value> → DataValue（可空 jsonb 列，None 带 Json 类型标记）。
fn opt_json(v: &Option<JsonValue>) -> DataValue {
    match v {
        Some(j) => DataValue::Json(j.to_string()),
        None => DataValue::NullTyped(SqlTypeMarker::Json),
    }
}

/// Option<i32> → DataValue（R4.1 definition_version 等可空整数列；None 带 Int 类型标记，
/// 与 upsert_hi_instance 的 duration_ms 同款——裸 Null 绑参数有版本相关的序列化风险）。
fn opt_int(v: &Option<i32>) -> DataValue {
    match v {
        Some(n) => DataValue::Int(*n as i64),
        None => DataValue::NullTyped(SqlTypeMarker::Int),
    }
}

// ============================ 写：INSERT/UPDATE ============================

/// 实例 INSERT。variables 落 jsonb（DataValue::Json 承载 JSON 字符串）。
/// version 起始 0（技术债 007 乐观锁）；system_id 为 005 归属列（legacy 调用 NULL）；
/// definition_version 为 R4.1 pin 列（发起时冻结 active_version；裸装载/存量 NULL）。
pub fn insert_instance(inst: &ProcessInstance) -> (String, SqlParams) {
    let sql = "INSERT INTO cmx_flow_instance \
        (id, definition_key, business_key, state, variables, created_at, updated_at, ended_at, \
         org_id, dimensions, parent_instance_id, parent_token_id, parent_node_bpmn_id, version, system_id, \
         definition_version) \
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, 0, $14, $15)"
        .to_string();
    let params = vec![
        DataValue::String(inst.id.clone()),
        DataValue::String(inst.definition_key.clone()),
        opt_text(&inst.business_key),
        DataValue::String(instance_state_str(inst.state).to_string()),
        DataValue::Json(inst.variables.to_json().to_string()),
        DataValue::DateTime(inst.created_at),
        DataValue::DateTime(inst.updated_at),
        opt_ts(&inst.ended_at),
        opt_text(&inst.org_id),
        dimensions_param(&inst.dimensions),
        opt_text(&inst.parent_instance_id),
        opt_text(&inst.parent_token_id),
        opt_text(&inst.parent_node_bpmn_id),
        opt_text(&inst.system_id),
        opt_int(&inst.definition_version),
    ];
    (sql, SqlParams::DataValues(params))
}

/// 维度上下文 → jsonb 参数（RD3）。空 map → NULL（列可空，省存储）。
fn dimensions_param(dims: &std::collections::BTreeMap<String, String>) -> DataValue {
    if dims.is_empty() {
        // 空维度 → jsonb NULL 必须带类型标记（裸 Null 绑 jsonb 会 "error serializing parameter"，
        // 真机复现：不带 orgId 发起实例时 dimensions 为空 → param 序列化失败）。
        DataValue::NullTyped(SqlTypeMarker::Json)
    } else {
        DataValue::Json(serde_json::to_string(dims).unwrap_or_else(|_| "{}".into()))
    }
}

/// 实例 UPDATE——**乐观锁 CAS 形态**（技术债 007）。
///
/// `WHERE id = $1 AND version = $9`，命中即 `version = version + 1`。影响 0 行 = 该实例
/// 已被并发推进段覆盖保存（last-write-wins 的后写者），调用方（store.save_snapshot）须
/// 回滚整个事务并返回 [`StoreError::Conflict`]，不得继续执行子表重写。
/// definition_key/definition_version 随 A9 迁移可变（换目标定义的唯一落库通道），其余
/// 父子/组织/归属列创建后不变，此处不重复更新，仅更新易变列。
pub fn update_instance_cas(inst: &ProcessInstance, expected_version: i64) -> (String, SqlParams) {
    let sql = "UPDATE cmx_flow_instance SET \
        definition_key = $2, definition_version = $3, business_key = $4, state = $5, variables = $6, \
        updated_at = $7, ended_at = $8, version = version + 1 \
        WHERE id = $1 AND version = $9"
        .to_string();
    let params = vec![
        DataValue::String(inst.id.clone()),
        DataValue::String(inst.definition_key.clone()),
        opt_int(&inst.definition_version),
        opt_text(&inst.business_key),
        DataValue::String(instance_state_str(inst.state).to_string()),
        DataValue::Json(inst.variables.to_json().to_string()),
        DataValue::DateTime(inst.updated_at),
        opt_ts(&inst.ended_at),
        DataValue::Int(expected_version),
    ];
    (sql, SqlParams::DataValues(params))
}

/// 令牌 INSERT。
pub fn insert_token(token: &Token) -> (String, SqlParams) {
    let sql = "INSERT INTO cmx_flow_token \
        (id, instance_id, node_bpmn_id, state, parent_id, created_at, updated_at) \
        VALUES ($1, $2, $3, $4, $5, $6, $7)"
        .to_string();
    let params = vec![
        DataValue::String(token.id.clone()),
        DataValue::String(token.instance_id.clone()),
        DataValue::String(token.node_bpmn_id.clone()),
        DataValue::String(token_state_str(token.state).to_string()),
        opt_text(&token.parent_id),
        DataValue::DateTime(token.created_at),
        DataValue::DateTime(token.updated_at),
    ];
    (sql, SqlParams::DataValues(params))
}

/// 任务 INSERT。
pub fn insert_task(task: &Task) -> (String, SqlParams) {
    let sql = "INSERT INTO cmx_flow_task \
        (id, instance_id, token_id, node_bpmn_id, name, assignee, candidate_groups, \
         element_value, owner_user_id, parent_task_id, delegation_state, \
         completed, created_at, completed_at) \
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)"
        .to_string();
    let params = vec![
        DataValue::String(task.id.clone()),
        DataValue::String(task.instance_id.clone()),
        DataValue::String(task.token_id.clone()),
        DataValue::String(task.node_bpmn_id.clone()),
        opt_text(&task.name),
        opt_text(&task.assignee),
        opt_text(&task.candidate_groups),
        opt_json(&task.element_value),
        opt_text(&task.owner_user_id),
        opt_text(&task.parent_task_id),
        opt_text(&task.delegation_state),
        DataValue::Bool(task.completed),
        DataValue::DateTime(task.created_at),
        opt_ts(&task.completed_at),
    ];
    (sql, SqlParams::DataValues(params))
}

/// 多实例执行域 INSERT。collection 落 jsonb 数组。
pub fn insert_mi_scope(scope: &MiScope) -> (String, SqlParams) {
    let sql = "INSERT INTO cmx_flow_mi_scope \
        (id, instance_id, node_bpmn_id, sequential, total, completed, next_index, \
         collection, element_var, completion_condition, finished, approval) \
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)"
        .to_string();
    let collection_json = JsonValue::Array(scope.collection.clone()).to_string();
    let params = vec![
        DataValue::String(scope.id.clone()),
        DataValue::String(scope.instance_id.clone()),
        DataValue::String(scope.node_bpmn_id.clone()),
        DataValue::Bool(scope.sequential),
        DataValue::Int(scope.total as i64),
        DataValue::Int(scope.completed as i64),
        DataValue::Int(scope.next_index as i64),
        DataValue::Json(collection_json),
        opt_text(&scope.element_var),
        opt_text(&scope.completion_condition),
        DataValue::Bool(scope.finished),
        match &scope.approval {
            Some(v) => DataValue::Json(v.to_string()),
            None => DataValue::NullTyped(SqlTypeMarker::Json),
        },
    ];
    (sql, SqlParams::DataValues(params))
}

/// 定时器作业 INSERT（M2.5 + A1/A5）。due_at 是 NOT NULL TIMESTAMPTZ，直接绑 DateTime。
/// kind（边界/中间捕获）+ cycle_interval_seconds/cycle_remaining（周期定时器）随作业持久化。
pub fn insert_job(job: &TimerJob) -> (String, SqlParams) {
    let sql = "INSERT INTO cmx_flow_job \
        (id, instance_id, token_id, boundary_bpmn_id, cancel_activity, due_at, created_at, \
         kind, cycle_interval_seconds, cycle_remaining) \
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)"
        .to_string();
    let cycle_interval: DataValue = match job.cycle_interval_seconds {
        Some(v) => DataValue::Int(v),
        None => DataValue::NullTyped(SqlTypeMarker::Int),
    };
    let cycle_remaining: DataValue = match job.cycle_remaining {
        Some(v) => DataValue::Int(v as i64),
        None => DataValue::NullTyped(SqlTypeMarker::Int),
    };
    let params = vec![
        DataValue::String(job.id.clone()),
        DataValue::String(job.instance_id.clone()),
        DataValue::String(job.token_id.clone()),
        DataValue::String(job.boundary_bpmn_id.clone()),
        DataValue::Bool(job.cancel_activity),
        DataValue::DateTime(job.due_at),
        DataValue::DateTime(job.created_at),
        DataValue::String(timer_job_kind_str(job.kind).to_string()),
        cycle_interval,
        cycle_remaining,
    ];
    (sql, SqlParams::DataValues(params))
}

/// TimerJobKind → 存储文本。
fn timer_job_kind_str(k: TimerJobKind) -> &'static str {
    match k {
        TimerJobKind::Boundary => "BOUNDARY",
        TimerJobKind::IntermediateCatch => "INTERMEDIATE_CATCH",
    }
}

/// 任务候选人 INSERT（M4.1）。
pub fn insert_candidate(c: &TaskCandidate) -> (String, SqlParams) {
    let sql = "INSERT INTO cmx_flow_task_candidate \
        (id, task_id, instance_id, candidate_type, candidate_ref, resolved_user_id) \
        VALUES ($1, $2, $3, $4, $5, $6)"
        .to_string();
    let params = vec![
        DataValue::String(c.id.clone()),
        DataValue::String(c.task_id.clone()),
        DataValue::String(c.instance_id.clone()),
        DataValue::String(candidate_kind_str(c.candidate_type).to_string()),
        DataValue::String(c.candidate_ref.clone()),
        DataValue::String(c.resolved_user_id.clone()),
    ];
    (sql, SqlParams::DataValues(params))
}

/// 抄送记录 upsert（M4.2 + 技术债 007 旁路剥离）。
///
/// 快照 save **不再 DELETE 重插**本表（cc 只增不减，见 append_cc_records 唯一写路径），
/// 改为 `ON CONFLICT (id) DO UPDATE`——**更新列清单刻意不含 read_at**：并发「标记已读」
/// 走 `mark_cc_read` 独立 UPDATE（旁路小写），旧快照重存不得把它抹回未读（007 剥离前
/// 的恶性回滚场景）。node_bpmn_id/from_user/reason 可空用裸 Null；read_at 仅插入时生效。
pub fn insert_cc(cc: &CcRecord) -> (String, SqlParams) {
    let sql = "INSERT INTO cmx_flow_cc \
        (id, instance_id, node_bpmn_id, to_user_id, from_user_id, reason, read_at, created_at) \
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
        ON CONFLICT (id) DO UPDATE SET \
          node_bpmn_id = EXCLUDED.node_bpmn_id, from_user_id = EXCLUDED.from_user_id, \
          reason = EXCLUDED.reason"
        .to_string();
    let params = vec![
        DataValue::String(cc.id.clone()),
        DataValue::String(cc.instance_id.clone()),
        opt_text(&cc.node_bpmn_id),
        DataValue::String(cc.to_user_id.clone()),
        opt_text(&cc.from_user_id),
        opt_text(&cc.reason),
        opt_ts(&cc.read_at),
        DataValue::DateTime(cc.created_at),
    ];
    (sql, SqlParams::DataValues(params))
}

/// 转签台账 INSERT（M4.3 + 技术债 007 旁路剥离）。
///
/// 台账是**append-only** 审计实体：快照 save 不再 DELETE 重插本表（并发推进段新记的台账
/// 不再被旧快照全量覆盖丢失），改为 `ON CONFLICT (id) DO NOTHING`——同 id 重复保存幂等，
/// 台账行一旦落库永不改写。
pub fn insert_delegation(d: &TaskDelegation) -> (String, SqlParams) {
    let sql = "INSERT INTO cmx_flow_task_delegation \
        (id, task_id, instance_id, kind, from_user_id, to_user_id, temp_task_id, reason, created_at) \
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
        ON CONFLICT (id) DO NOTHING"
        .to_string();
    let params = vec![
        DataValue::String(d.id.clone()),
        DataValue::String(d.task_id.clone()),
        DataValue::String(d.instance_id.clone()),
        DataValue::String(d.kind.clone()),
        DataValue::String(d.from_user_id.clone()),
        DataValue::String(d.to_user_id.clone()),
        opt_text(&d.temp_task_id),
        opt_text(&d.reason),
        DataValue::DateTime(d.created_at),
    ];
    (sql, SqlParams::DataValues(params))
}

// ============================ 写：历史归档（RU → HI） ============================

/// 历史实例 upsert（幂等：同 id 再归档则更新）。archived_at 由调用方传入统一时刻。
/// version 由调用方传（007：归档时把实例行的乐观锁版本一并留档）。
pub fn upsert_hi_instance(
    inst: &ProcessInstance,
    archived_at: DateTime<Utc>,
    version: i64,
) -> (String, SqlParams) {
    let duration_ms: DataValue = match inst.ended_at {
        Some(end) => DataValue::Int((end - inst.created_at).num_milliseconds()),
        None => DataValue::NullTyped(SqlTypeMarker::Int),
    };
    let sql = "INSERT INTO cmx_flow_hi_instance \
        (id, definition_key, business_key, state, variables, created_at, ended_at, duration_ms, archived_at, version, system_id, definition_version) \
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) \
        ON CONFLICT (id) DO UPDATE SET \
          state = EXCLUDED.state, variables = EXCLUDED.variables, \
          ended_at = EXCLUDED.ended_at, duration_ms = EXCLUDED.duration_ms, \
          archived_at = EXCLUDED.archived_at, \
          version = EXCLUDED.version, system_id = EXCLUDED.system_id, \
          definition_version = EXCLUDED.definition_version"
        .to_string();
    let params = vec![
        DataValue::String(inst.id.clone()),
        DataValue::String(inst.definition_key.clone()),
        opt_text(&inst.business_key),
        DataValue::String(instance_state_str(inst.state).to_string()),
        DataValue::Json(inst.variables.to_json().to_string()),
        DataValue::DateTime(inst.created_at),
        opt_ts(&inst.ended_at),
        duration_ms,
        DataValue::DateTime(archived_at),
        DataValue::Int(version),
        opt_text(&inst.system_id),
        opt_int(&inst.definition_version),
    ];
    (sql, SqlParams::DataValues(params))
}

/// 历史任务 upsert（幂等）。仅归档已办结任务。
pub fn upsert_hi_task(task: &Task, archived_at: DateTime<Utc>) -> (String, SqlParams) {
    let duration_ms: DataValue = match task.completed_at {
        Some(done) => DataValue::Int((done - task.created_at).num_milliseconds()),
        None => DataValue::NullTyped(SqlTypeMarker::Int),
    };
    // P0/D8：归档时机扩为「每次保存归档已完成行」（幂等键 = 任务 id）。DO UPDATE SET
    // 须纳入 delegation_state（否则重复归档不刷新作废标记）；archived_at 保留首写时刻。
    let sql = "INSERT INTO cmx_flow_hi_task \
        (id, instance_id, node_bpmn_id, name, assignee, created_at, completed_at, duration_ms, \
         delegation_state, archived_at) \
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
        ON CONFLICT (id) DO UPDATE SET \
          completed_at = EXCLUDED.completed_at, duration_ms = EXCLUDED.duration_ms, \
          delegation_state = EXCLUDED.delegation_state"
        .to_string();
    let params = vec![
        DataValue::String(task.id.clone()),
        DataValue::String(task.instance_id.clone()),
        DataValue::String(task.node_bpmn_id.clone()),
        opt_text(&task.name),
        opt_text(&task.assignee),
        DataValue::DateTime(task.created_at),
        opt_ts(&task.completed_at),
        duration_ms,
        opt_text(&task.delegation_state),
        DataValue::DateTime(archived_at),
    ];
    (sql, SqlParams::DataValues(params))
}

// ============================ 读：DataSet → DTO ============================

/// 从 DataSet 首行还原实例；无行则 None。
pub fn row_to_instance(ds: &DataSet) -> StoreResult<Option<ProcessInstance>> {
    let Some(row) = ds.iter().next() else {
        return Ok(None);
    };
    let schema = ds.schema.as_ref();

    let id = get_string(row, schema, "id")?;
    let definition_key = get_string(row, schema, "definition_key")?;
    let business_key = get_opt_string(row, schema, "business_key");
    let state = parse_instance_state(&get_string(row, schema, "state")?)?;
    let variables = get_variables(row, schema, "variables")?;
    let created_at = get_ts(row, schema, "created_at")?;
    let updated_at = get_ts(row, schema, "updated_at")?;
    let ended_at = get_opt_ts(row, schema, "ended_at");

    Ok(Some(ProcessInstance {
        id,
        definition_key,
        business_key,
        state,
        variables,
        created_at,
        updated_at,
        ended_at,
        org_id: get_opt_string(row, schema, "org_id"),
        // RD0：默认空；RD3 起读 dimensions jsonb 列。
        dimensions: get_dimensions(row, schema),
        parent_instance_id: get_opt_string(row, schema, "parent_instance_id"),
        parent_token_id: get_opt_string(row, schema, "parent_token_id"),
        parent_node_bpmn_id: get_opt_string(row, schema, "parent_node_bpmn_id"),
        system_id: get_opt_string(row, schema, "system_id"),
        // R4.1 pin 列：SELECT 未带该列时此处静默 None（pin 失效）——新增实例查询务必带列。
        definition_version: get_opt_i64(row, schema, "definition_version").map(|v| v as i32),
    }))
}

/// DataSet → 实例头列表（find_child_instances 用；含父子/组织列）。
pub fn rows_to_instances(ds: &DataSet) -> StoreResult<Vec<ProcessInstance>> {
    let schema = ds.schema.as_ref();
    let mut out = Vec::with_capacity(ds.row_count());
    for row in ds.iter() {
        out.push(ProcessInstance {
            id: get_string(row, schema, "id")?,
            definition_key: get_string(row, schema, "definition_key")?,
            business_key: get_opt_string(row, schema, "business_key"),
            state: parse_instance_state(&get_string(row, schema, "state")?)?,
            variables: get_variables(row, schema, "variables")?,
            created_at: get_ts(row, schema, "created_at")?,
            updated_at: get_ts(row, schema, "updated_at")?,
            ended_at: get_opt_ts(row, schema, "ended_at"),
            org_id: get_opt_string(row, schema, "org_id"),
            dimensions: get_dimensions(row, schema),
            parent_instance_id: get_opt_string(row, schema, "parent_instance_id"),
            parent_token_id: get_opt_string(row, schema, "parent_token_id"),
            parent_node_bpmn_id: get_opt_string(row, schema, "parent_node_bpmn_id"),
            system_id: get_opt_string(row, schema, "system_id"),
            definition_version: get_opt_i64(row, schema, "definition_version").map(|v| v as i32),
        });
    }
    Ok(out)
}

/// DataSet → 令牌列表。
pub fn rows_to_tokens(ds: &DataSet) -> StoreResult<Vec<Token>> {
    let schema = ds.schema.as_ref();
    let mut out = Vec::with_capacity(ds.row_count());
    for row in ds.iter() {
        out.push(Token {
            id: get_string(row, schema, "id")?,
            instance_id: get_string(row, schema, "instance_id")?,
            node_bpmn_id: get_string(row, schema, "node_bpmn_id")?,
            state: parse_token_state(&get_string(row, schema, "state")?)?,
            parent_id: get_opt_string(row, schema, "parent_id"),
            created_at: get_ts(row, schema, "created_at")?,
            updated_at: get_ts(row, schema, "updated_at")?,
        });
    }
    Ok(out)
}

/// DataSet → 任务列表。
pub fn rows_to_tasks(ds: &DataSet) -> StoreResult<Vec<Task>> {
    let schema = ds.schema.as_ref();
    let mut out = Vec::with_capacity(ds.row_count());
    for row in ds.iter() {
        out.push(Task {
            id: get_string(row, schema, "id")?,
            instance_id: get_string(row, schema, "instance_id")?,
            token_id: get_string(row, schema, "token_id")?,
            node_bpmn_id: get_string(row, schema, "node_bpmn_id")?,
            name: get_opt_string(row, schema, "name"),
            assignee: get_opt_string(row, schema, "assignee"),
            candidate_groups: get_opt_string(row, schema, "candidate_groups"),
            element_value: get_opt_json(row, schema, "element_value"),
            owner_user_id: get_opt_string(row, schema, "owner_user_id"),
            parent_task_id: get_opt_string(row, schema, "parent_task_id"),
            delegation_state: get_opt_string(row, schema, "delegation_state"),
            completed: get_bool(row, schema, "completed"),
            created_at: get_ts(row, schema, "created_at")?,
            completed_at: get_opt_ts(row, schema, "completed_at"),
        });
    }
    Ok(out)
}

/// DataSet → 多实例执行域列表。
pub fn rows_to_mi_scopes(ds: &DataSet) -> StoreResult<Vec<MiScope>> {
    let schema = ds.schema.as_ref();
    let mut out = Vec::with_capacity(ds.row_count());
    for row in ds.iter() {
        let collection = match get_opt_json(row, schema, "collection") {
            Some(JsonValue::Array(arr)) => arr,
            _ => Vec::new(),
        };
        out.push(MiScope {
            id: get_string(row, schema, "id")?,
            instance_id: get_string(row, schema, "instance_id")?,
            node_bpmn_id: get_string(row, schema, "node_bpmn_id")?,
            sequential: get_bool(row, schema, "sequential"),
            total: get_i64(row, schema, "total").max(0) as usize,
            completed: get_i64(row, schema, "completed").max(0) as usize,
            next_index: get_i64(row, schema, "next_index").max(0) as usize,
            collection,
            element_var: get_opt_string(row, schema, "element_var"),
            completion_condition: get_opt_string(row, schema, "completion_condition"),
            finished: get_bool(row, schema, "finished"),
            approval: get_opt_json(row, schema, "approval").map(|v| v.to_string()).and_then(|s| serde_json::from_str(&s).ok()),
        });
    }
    Ok(out)
}

/// DataSet → 定时器作业列表（M2.5 + A1/A5）。kind 缺列（老库未补列）回退 Boundary；
/// cycle_* 缺失/NULL 回退 None（非周期），保证既有库平滑升级。
pub fn rows_to_jobs(ds: &DataSet) -> StoreResult<Vec<TimerJob>> {
    let schema = ds.schema.as_ref();
    let mut out = Vec::with_capacity(ds.row_count());
    for row in ds.iter() {
        let kind = match get_opt_string(row, schema, "kind").as_deref() {
            Some("INTERMEDIATE_CATCH") => TimerJobKind::IntermediateCatch,
            _ => TimerJobKind::Boundary,
        };
        out.push(TimerJob {
            id: get_string(row, schema, "id")?,
            instance_id: get_string(row, schema, "instance_id")?,
            token_id: get_string(row, schema, "token_id")?,
            boundary_bpmn_id: get_string(row, schema, "boundary_bpmn_id")?,
            cancel_activity: get_bool(row, schema, "cancel_activity"),
            due_at: get_ts(row, schema, "due_at")?,
            created_at: get_ts(row, schema, "created_at")?,
            kind,
            cycle_interval_seconds: get_opt_i64(row, schema, "cycle_interval_seconds"),
            cycle_remaining: get_opt_i64(row, schema, "cycle_remaining").map(|v| v as u32),
        });
    }
    Ok(out)
}

/// DataSet → 任务候选人列表（M4.1）。
pub fn rows_to_candidates(ds: &DataSet) -> StoreResult<Vec<TaskCandidate>> {
    let schema = ds.schema.as_ref();
    let mut out = Vec::with_capacity(ds.row_count());
    for row in ds.iter() {
        out.push(TaskCandidate {
            id: get_string(row, schema, "id")?,
            task_id: get_string(row, schema, "task_id")?,
            instance_id: get_string(row, schema, "instance_id")?,
            candidate_type: parse_candidate_kind(&get_string(row, schema, "candidate_type")?)?,
            candidate_ref: get_string(row, schema, "candidate_ref")?,
            resolved_user_id: get_string(row, schema, "resolved_user_id")?,
        });
    }
    Ok(out)
}

/// DataSet → 抄送记录列表（M4.2，load_snapshot 用）。
pub fn rows_to_cc(ds: &DataSet) -> StoreResult<Vec<CcRecord>> {
    let schema = ds.schema.as_ref();
    let mut out = Vec::with_capacity(ds.row_count());
    for row in ds.iter() {
        out.push(CcRecord {
            id: get_string(row, schema, "id")?,
            instance_id: get_string(row, schema, "instance_id")?,
            node_bpmn_id: get_opt_string(row, schema, "node_bpmn_id"),
            to_user_id: get_string(row, schema, "to_user_id")?,
            from_user_id: get_opt_string(row, schema, "from_user_id"),
            reason: get_opt_string(row, schema, "reason"),
            read_at: get_opt_ts(row, schema, "read_at"),
            created_at: get_ts(row, schema, "created_at")?,
        });
    }
    Ok(out)
}

/// DataSet → 转签台账列表（M4.3，load_snapshot 用）。
pub fn rows_to_delegations(ds: &DataSet) -> StoreResult<Vec<TaskDelegation>> {
    let schema = ds.schema.as_ref();
    let mut out = Vec::with_capacity(ds.row_count());
    for row in ds.iter() {
        out.push(TaskDelegation {
            id: get_string(row, schema, "id")?,
            task_id: get_string(row, schema, "task_id")?,
            instance_id: get_string(row, schema, "instance_id")?,
            kind: get_string(row, schema, "kind")?,
            from_user_id: get_string(row, schema, "from_user_id")?,
            to_user_id: get_string(row, schema, "to_user_id")?,
            temp_task_id: get_opt_string(row, schema, "temp_task_id"),
            reason: get_opt_string(row, schema, "reason"),
            created_at: get_ts(row, schema, "created_at")?,
        });
    }
    Ok(out)
}

/// DataSet → 抄送摘要列表（find_cc_for_user 用；JOIN 出实例 def_key/biz_key）。
pub fn rows_to_cc_summaries(ds: &DataSet) -> StoreResult<Vec<CcSummary>> {
    let schema = ds.schema.as_ref();
    let mut out = Vec::with_capacity(ds.row_count());
    for row in ds.iter() {
        out.push(CcSummary {
            id: get_string(row, schema, "id")?,
            instance_id: get_string(row, schema, "instance_id")?,
            business_key: get_opt_string(row, schema, "business_key"),
            definition_key: get_string(row, schema, "definition_key")?,
            node_bpmn_id: get_opt_string(row, schema, "node_bpmn_id"),
            reason: get_opt_string(row, schema, "reason"),
            read: get_opt_ts(row, schema, "read_at").is_some(),
            created_at: get_ts(row, schema, "created_at")?,
        });
    }
    Ok(out)
}

/// DataSet → 到期作业轻量视图列表（find_due_jobs）。
pub fn rows_to_due_jobs(ds: &DataSet) -> StoreResult<Vec<DueJob>> {
    let schema = ds.schema.as_ref();
    let mut out = Vec::with_capacity(ds.row_count());
    for row in ds.iter() {
        out.push(DueJob {
            instance_id: get_string(row, schema, "instance_id")?,
            job_id: get_string(row, schema, "id")?,
            due_at: get_ts(row, schema, "due_at")?,
        });
    }
    Ok(out)
}

/// DataSet → 实例摘要列表（list_instances 用）。
pub fn rows_to_summaries(ds: &DataSet) -> StoreResult<Vec<InstanceSummary>> {
    let schema = ds.schema.as_ref();
    let mut out = Vec::with_capacity(ds.row_count());
    for row in ds.iter() {
        out.push(InstanceSummary {
            id: get_string(row, schema, "id")?,
            definition_key: get_string(row, schema, "definition_key")?,
            business_key: get_opt_string(row, schema, "business_key"),
            state: parse_instance_state(&get_string(row, schema, "state")?)?,
            variables: get_variables(row, schema, "variables")?,
            open_task_count: get_i64(row, schema, "open_task_count").max(0) as usize,
            created_at: get_ts(row, schema, "created_at")?,
            updated_at: get_ts(row, schema, "updated_at")?,
        });
    }
    Ok(out)
}

// ============================ 取值助手（DataValue → Rust） ============================

use cmx_core::model::data::dataset::{Row, Schema};

fn get_string(row: &Row, schema: &Schema, col: &str) -> StoreResult<String> {
    match row.get_by_name(schema, col) {
        Some(DataValue::String(s)) => Ok(s.clone()),
        Some(DataValue::ShortStr(s)) | Some(DataValue::LongStr(s)) => Ok(s.to_string()),
        other => Err(StoreError::Backend(format!(
            "列 {col} 期望文本，实际 {other:?}"
        ))),
    }
}

fn get_opt_string(row: &Row, schema: &Schema, col: &str) -> Option<String> {
    match row.get_by_name(schema, col) {
        Some(DataValue::String(s)) => Some(s.clone()),
        Some(DataValue::ShortStr(s)) | Some(DataValue::LongStr(s)) => Some(s.to_string()),
        _ => None,
    }
}

fn get_bool(row: &Row, schema: &Schema, col: &str) -> bool {
    matches!(row.get_by_name(schema, col), Some(DataValue::Bool(true)))
}

/// 取整数列（count(*) 回 int8 → DataValue::Int）。缺失/非整数回退 0。
/// store 层读快照乐观锁 version 也用（列 NOT NULL DEFAULT 0，不会缺失）。
pub fn get_i64(row: &Row, schema: &Schema, col: &str) -> i64 {
    match row.get_by_name(schema, col) {
        Some(DataValue::Int(v)) => *v,
        _ => 0,
    }
}

/// 取可空整数列（列缺失 / NULL / 非整数 → None）。周期定时器 cycle_* 列用（可空）。
fn get_opt_i64(row: &Row, schema: &Schema, col: &str) -> Option<i64> {
    match row.get_by_name(schema, col) {
        Some(DataValue::Int(v)) => Some(*v),
        _ => None,
    }
}

fn get_ts(row: &Row, schema: &Schema, col: &str) -> StoreResult<DateTime<Utc>> {
    match row.get_by_name(schema, col) {
        Some(DataValue::DateTime(dt)) => Ok(*dt),
        other => Err(StoreError::Backend(format!(
            "列 {col} 期望时间戳，实际 {other:?}"
        ))),
    }
}

fn get_opt_ts(row: &Row, schema: &Schema, col: &str) -> Option<DateTime<Utc>> {
    match row.get_by_name(schema, col) {
        Some(DataValue::DateTime(dt)) => Some(*dt),
        _ => None,
    }
}

// ============================ 消息订阅（P3 + A2） ============================

/// 消息订阅 UPSERT（幂等，同 id 再写覆盖）。
pub fn upsert_message_subscription(sub: &MessageSubscription) -> (String, SqlParams) {
    let sql = "INSERT INTO cmx_flow_message_subscription \
        (id, kind, message_name, instance_id, token_id, node_bpmn_id, \
         correlation_var, definition_key, tenant_id, created_at) \
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
        ON CONFLICT (id) DO UPDATE SET \
          kind = EXCLUDED.kind, message_name = EXCLUDED.message_name, \
          instance_id = EXCLUDED.instance_id, token_id = EXCLUDED.token_id, \
          node_bpmn_id = EXCLUDED.node_bpmn_id, correlation_var = EXCLUDED.correlation_var, \
          definition_key = EXCLUDED.definition_key, tenant_id = EXCLUDED.tenant_id"
        .to_string();
    let kind_str = match sub.kind {
        MessageSubscriptionKind::Catch => "CATCH",
        MessageSubscriptionKind::Start => "START",
    };
    let params = vec![
        DataValue::String(sub.id.clone()),
        DataValue::String(kind_str.to_string()),
        DataValue::String(sub.message_name.clone()),
        opt_text(&sub.instance_id),
        opt_text(&sub.token_id),
        DataValue::String(sub.node_bpmn_id.clone()),
        opt_text(&sub.correlation_var),
        opt_text(&sub.definition_key),
        DataValue::String(sub.tenant_id.clone()),
        DataValue::DateTime(sub.created_at),
    ];
    (sql, SqlParams::DataValues(params))
}

/// DataSet → 消息订阅列表。
pub fn rows_to_message_subscriptions(ds: &DataSet) -> StoreResult<Vec<MessageSubscription>> {
    let schema = ds.schema.as_ref();
    let mut out = Vec::with_capacity(ds.row_count());
    for row in ds.iter() {
        let kind = match get_opt_string(row, schema, "kind").as_deref() {
            Some("START") => MessageSubscriptionKind::Start,
            _ => MessageSubscriptionKind::Catch,
        };
        out.push(MessageSubscription {
            id: get_string(row, schema, "id")?,
            kind,
            message_name: get_string(row, schema, "message_name")?,
            instance_id: get_opt_string(row, schema, "instance_id"),
            token_id: get_opt_string(row, schema, "token_id"),
            node_bpmn_id: get_string(row, schema, "node_bpmn_id")?,
            correlation_var: get_opt_string(row, schema, "correlation_var"),
            definition_key: get_opt_string(row, schema, "definition_key"),
            tenant_id: get_string(row, schema, "tenant_id")?,
            created_at: get_ts(row, schema, "created_at")?,
        });
    }
    Ok(out)
}

// ============================ 异步 Job（P1） ============================

/// AsyncJob 写入 —— ON CONFLICT DO NOTHING（幂等首存）。
///
/// 引擎的 flush 只在作业首次创建时写；此后锁列（locked_by/lock_expires_at）与 retries
/// 只由 acquire/fail 改。用 DO NOTHING 而非 DO UPDATE，避免某次无关的 flush（载入既有
/// 作业后重存）把 worker 刚抢占的锁抹掉 → 造成重复领取、delegate 二次执行。
pub fn upsert_async_job(job: &AsyncJob) -> (String, SqlParams) {
    let sql = "INSERT INTO cmx_flow_async_job \
        (id, instance_id, token_id, node_bpmn_id, delegate_key, topic, max_retries, retries, \
         retry_backoff_seconds, locked_by, lock_expires_at, created_at) \
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) \
        ON CONFLICT (id) DO NOTHING"
        .to_string();
    let params = vec![
        DataValue::String(job.id.clone()),
        DataValue::String(job.instance_id.clone()),
        DataValue::String(job.token_id.clone()),
        DataValue::String(job.node_bpmn_id.clone()),
        DataValue::String(job.delegate_key.clone()),
        opt_text(&job.topic),
        DataValue::Int(job.max_retries as i64),
        DataValue::Int(job.retries as i64),
        match job.retry_backoff_seconds {
            Some(v) => DataValue::Int(v),
            None => DataValue::NullTyped(SqlTypeMarker::Int),
        },
        opt_text(&job.locked_by),
        opt_ts(&job.lock_expires_at),
        DataValue::DateTime(job.created_at),
    ];
    (sql, SqlParams::DataValues(params))
}

/// DataSet → AsyncJob 列表。
pub fn rows_to_async_jobs(ds: &DataSet) -> StoreResult<Vec<AsyncJob>> {
    let schema = ds.schema.as_ref();
    let mut out = Vec::with_capacity(ds.row_count());
    for row in ds.iter() {
        out.push(AsyncJob {
            id: get_string(row, schema, "id")?,
            instance_id: get_string(row, schema, "instance_id")?,
            token_id: get_string(row, schema, "token_id")?,
            node_bpmn_id: get_string(row, schema, "node_bpmn_id")?,
            delegate_key: get_string(row, schema, "delegate_key")?,
            topic: get_opt_string(row, schema, "topic"),
            max_retries: get_i64(row, schema, "max_retries") as i32,
            retries: get_i64(row, schema, "retries") as i32,
            retry_backoff_seconds: get_opt_i64(row, schema, "retry_backoff_seconds"),
            locked_by: get_opt_string(row, schema, "locked_by"),
            lock_expires_at: get_opt_ts(row, schema, "lock_expires_at"),
            created_at: get_ts(row, schema, "created_at")?,
        });
    }
    Ok(out)
}

/// `DELETE ... RETURNING instance_id, token_id` 首行 → (instance_id, token_id)。无行返回 None。
pub fn first_instance_token_pair(ds: &DataSet) -> Option<(String, String)> {
    let schema = ds.schema.as_ref();
    let row = ds.iter().next()?;
    let iid = match row.get_by_name(schema, "instance_id") {
        Some(DataValue::String(s)) => s.clone(),
        _ => return None,
    };
    let tid = match row.get_by_name(schema, "token_id") {
        Some(DataValue::String(s)) => s.clone(),
        _ => return None,
    };
    Some((iid, tid))
}

/// `UPDATE ... RETURNING retries` 首行 → 新的 retries 值。无行（作业不存在）返回 None。
pub fn first_retries(ds: &DataSet) -> Option<i64> {
    let schema = ds.schema.as_ref();
    let row = ds.iter().next()?;
    match row.get_by_name(schema, "retries") {
        Some(DataValue::Int(v)) => Some(*v),
        _ => None,
    }
}

// ============================ 死信队列（P2） ============================

/// DeadLetterJob 写入 —— ON CONFLICT DO UPDATE（幂等；同 id 覆盖失败原因/时刻）。
pub fn upsert_dead_letter_job(job: &DeadLetterJob) -> (String, SqlParams) {
    let sql = "INSERT INTO cmx_flow_deadletter_job \
        (id, instance_id, token_id, node_bpmn_id, delegate_key, max_retries, error, \
         original_created_at, dead_lettered_at, tenant_id) \
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) \
        ON CONFLICT (id) DO UPDATE SET \
          error = EXCLUDED.error, dead_lettered_at = EXCLUDED.dead_lettered_at, \
          max_retries = EXCLUDED.max_retries"
        .to_string();
    let params = vec![
        DataValue::String(job.id.clone()),
        DataValue::String(job.instance_id.clone()),
        DataValue::String(job.token_id.clone()),
        DataValue::String(job.node_bpmn_id.clone()),
        DataValue::String(job.delegate_key.clone()),
        DataValue::Int(job.max_retries as i64),
        DataValue::String(job.error.clone()),
        DataValue::DateTime(job.original_created_at),
        DataValue::DateTime(job.dead_lettered_at),
        DataValue::String(job.tenant_id.clone()),
    ];
    (sql, SqlParams::DataValues(params))
}

/// DataSet → DeadLetterJob 列表。
pub fn rows_to_dead_letter_jobs(ds: &DataSet) -> StoreResult<Vec<DeadLetterJob>> {
    let schema = ds.schema.as_ref();
    let mut out = Vec::with_capacity(ds.row_count());
    for row in ds.iter() {
        out.push(DeadLetterJob {
            id: get_string(row, schema, "id")?,
            instance_id: get_string(row, schema, "instance_id")?,
            token_id: get_string(row, schema, "token_id")?,
            node_bpmn_id: get_string(row, schema, "node_bpmn_id")?,
            delegate_key: get_string(row, schema, "delegate_key")?,
            max_retries: get_i64(row, schema, "max_retries") as i32,
            error: get_opt_string(row, schema, "error").unwrap_or_default(),
            original_created_at: get_ts(row, schema, "original_created_at")?,
            dead_lettered_at: get_ts(row, schema, "dead_lettered_at")?,
            tenant_id: get_string(row, schema, "tenant_id")?,
        });
    }
    Ok(out)
}

// ============================ 活动历史（A6） ============================

/// ActivityRecord 写入 —— ON CONFLICT DO NOTHING（幂等；活动一旦闭合即不可变）。
pub fn upsert_hi_activity(activity: &ActivityRecord) -> (String, SqlParams) {
    let sql = "INSERT INTO cmx_flow_hi_activity \
        (id, instance_id, token_id, activity_bpmn_id, activity_name, activity_type, \
         entered_at, exited_at, duration_ms, assignee, tenant_id) \
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) \
        ON CONFLICT (id) DO NOTHING"
        .to_string();
    let params = vec![
        DataValue::String(activity.id.clone()),
        DataValue::String(activity.instance_id.clone()),
        DataValue::String(activity.token_id.clone()),
        DataValue::String(activity.activity_bpmn_id.clone()),
        opt_text(&activity.activity_name),
        DataValue::String(activity.activity_type.clone()),
        DataValue::DateTime(activity.entered_at),
        DataValue::DateTime(activity.exited_at),
        DataValue::Int(activity.duration_ms),
        opt_text(&activity.assignee),
        DataValue::String(activity.tenant_id.clone()),
    ];
    (sql, SqlParams::DataValues(params))
}

/// DataSet → ActivityRecord 列表。
pub fn rows_to_activities(ds: &DataSet) -> StoreResult<Vec<ActivityRecord>> {
    let schema = ds.schema.as_ref();
    let mut out = Vec::with_capacity(ds.row_count());
    for row in ds.iter() {
        out.push(ActivityRecord {
            id: get_string(row, schema, "id")?,
            instance_id: get_string(row, schema, "instance_id")?,
            token_id: get_string(row, schema, "token_id")?,
            activity_bpmn_id: get_string(row, schema, "activity_bpmn_id")?,
            activity_name: get_opt_string(row, schema, "activity_name"),
            activity_type: get_string(row, schema, "activity_type")?,
            entered_at: get_ts(row, schema, "entered_at")?,
            exited_at: get_ts(row, schema, "exited_at")?,
            duration_ms: get_i64(row, schema, "duration_ms"),
            assignee: get_opt_string(row, schema, "assignee"),
            tenant_id: get_string(row, schema, "tenant_id")?,
        });
    }
    Ok(out)
}

/// 可空 jsonb 列 → Option<serde_json::Value>。NULL / 解析失败回退 None。
fn get_opt_json(row: &Row, schema: &Schema, col: &str) -> Option<JsonValue> {
    match row.get_by_name(schema, col) {
        Some(DataValue::Json(s)) => serde_json::from_str(s).ok(),
        Some(DataValue::String(s)) => serde_json::from_str(s).ok(),
        _ => None,
    }
}

/// jsonb 列 → Variables。DataValue::Json 承载 JSON 字符串；空/异常回退空变量集。
fn get_variables(row: &Row, schema: &Schema, col: &str) -> StoreResult<Variables> {
    match row.get_by_name(schema, col) {
        Some(DataValue::Json(s)) => {
            let value: JsonValue = serde_json::from_str(s)
                .map_err(|e| StoreError::Backend(format!("解析 variables jsonb 失败: {e}")))?;
            Ok(Variables::from_json(value))
        }
        Some(DataValue::String(s)) => {
            // 兜底：某些路径 jsonb 可能以字符串回来。
            let value: JsonValue = serde_json::from_str(s).unwrap_or(JsonValue::Null);
            Ok(Variables::from_json(value))
        }
        _ => Ok(Variables::new()),
    }
}

/// 读维度上下文 jsonb（RD0/RD3）。列缺失（未 SELECT / 未建列）或解析失败 → 空 map（宽容，不报错）。
fn get_dimensions(row: &Row, schema: &Schema) -> std::collections::BTreeMap<String, String> {
    let raw = match row.get_by_name(schema, "dimensions") {
        Some(DataValue::Json(s)) | Some(DataValue::String(s)) => s.clone(),
        _ => return Default::default(),
    };
    serde_json::from_str(&raw).unwrap_or_default()
}
