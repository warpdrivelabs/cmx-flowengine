/*
 * @Describe: cmx-flow 引擎单例（web-server 集成用）。
 *
 * 与 RPT 无状态模块的关键差异：Engine::deploy / set_resolver / set_subflow_router 都要 &mut self，
 * 引擎必须在启动时建好、装载完已发布定义、注入 resolver/router 后才能包 Arc 共享。故用
 * tokio::sync::OnceCell 存一个 FlowRuntime 单例，首次访问（get_or_try_init）时构建一次。
 *
 * db_id 对齐 web-server（dev-local.toml 注册）：
 *   flow.db_id（缺省 FLOW_DB_ID="fico-db"）—— 运行态 store + 定义 store（cmx_flow_* 表所在库）
 *   IAM_DB_ID ="primary" —— 候选人 resolver + 子流程 router（cmx_user/cmx_role/cmx_org 所在库）
 * 两库均已由 web-server init_datasources 注册进 cmx-database-pg 全局 manager，本 crate 不再注册。
 *
 * 生产不 seed demo 的 include_str! BPMN 夹具；定义经设计器 save_draft/publish 落库，启动装载。
 */

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::json;
use tokio::sync::{OnceCell, RwLock};

use cmx_flow_adapters::{
    AdapterConfig, AdapterMode, HttpAssigneeResolver, HttpDelegate, HttpDimensionResolver,
    HttpSubflowRouter, MockAssigneeResolver, MockDelegate, MockSubflowRouter, RulesEngineDelegate,
    TracePersist,
};
use cmx_flow_def::{DefinitionService, PgDefinitionStore};
use cmx_flow_engine::{DelegateContext, Engine, JavaDelegate, ProcessDefinition};
use cmx_flow_store_pg::{
    PgDecisionStore, PgIamAssigneeResolver, PgRuntimeStore, PgSubflowBindingStore, PgSubflowRouter,
    PgVarHistoryStore,
};

use crate::tenant::{DEFAULT_TENANT, current_tenant};
use crate::tenancy::{TenancyConfig, register_tenant_datasources};

/// 默认租户运行态库 db_id 的**缺省值**（`flow.db_id` 未配置时生效，零回归）。
/// 技术债 005 短期项：FLOW_DB_ID 配置化，解「默认库绑死财务库 fico-db」的假耦合——
/// 新环境可配中性名（如 `flow-default`），存量环境不配即维持原值。
pub const FLOW_DB_ID: &str = "fico-db";

/// 默认租户的运行态 store + 定义所在库 db_id（进程级一次读定；ConfigManager 三源合并，
/// env 覆盖 `FLOW__DB_ID`）。未配置 → 缺省 [`FLOW_DB_ID`]。
pub fn default_flow_db_id() -> &'static str {
    static DB: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    DB.get_or_init(|| {
        cmx_utils::ConfigManager::try_global()
            .and_then(|cm| cm.get_string("flow.db_id").ok())
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| FLOW_DB_ID.to_string())
    })
    .as_str()
}
/// 默认租户的 IAM 所在库（候选人解析 + 子流程组织路由）。
pub const IAM_DB_ID: &str = "primary";

/// 当前请求租户的运行态库 db_id（读 task_local 租户 → db_id 映射；无租户回退默认 = FLOW_DB_ID）。
///
/// biz_link 等 free fn 用它替代硬编码 FLOW_DB_ID，从而随请求租户走对应库。
pub fn current_flow_db_id() -> String {
    TenancyConfig::global().flow_db_id(&current_tenant())
}

/// 当前请求租户的 IAM 库 db_id（供 handler 里直查 IAM 的少数 SQL 用，如 list_users）。
/// 无租户 / 无 IAM 模板时回退默认 = IAM_DB_ID。
pub fn current_iam_db_id() -> String {
    TenancyConfig::global().iam_db_id(&current_tenant())
}

/// 是否启用内建身份模块（`FLOW_IDENTITY_MODE=local`）。默认 false → 外接 IAM（零回归）。
///
/// local 模式：候选人解析走 `LocalAssigneeResolver`（fid_* 表），并开放身份管理 CRUD 端点 +
/// 四区工作台。external（默认）：继续用平台 IAM（Pg/Http/Mock），本模块完全不参与。
pub fn identity_is_local() -> bool {
    std::env::var("FLOW_IDENTITY_MODE")
        .map(|v| v.eq_ignore_ascii_case("local"))
        .unwrap_or(false)
}

/// RD5：读维度层级外部解析目标。`FLOW_DIMENSION_MODE=http` 且 `FLOW_DIMENSION_TARGET` 非空时
/// 返回 Some（值为服务目录键），否则 None（沿用 PgSubflowRouter 直连字典表继承，零回归）。
fn dimension_http_target() -> Option<String> {
    let mode = std::env::var("FLOW_DIMENSION_MODE").unwrap_or_default();
    if !mode.eq_ignore_ascii_case("http") {
        return None;
    }
    std::env::var("FLOW_DIMENSION_TARGET")
        .ok()
        .filter(|s| !s.trim().is_empty())
}

/// 流程运行态聚合：共享引擎 + 已装载定义（供前端画图）+ 定义服务（设计器草稿/发布）。
pub struct FlowRuntime {
    pub engine: Arc<Engine<PgRuntimeStore>>,
    /// 已装载定义列表。RwLock 便于发布后热追加（引擎本身不热部署，见下）。
    pub definitions: Arc<RwLock<Vec<ProcessDefinition>>>,
    pub def_svc: Arc<DefinitionService<PgDefinitionStore>>,
    /// 子流程组织绑定管理（设计态 CRUD + 组织树；与运行期 PgSubflowRouter 同表 IAM 库）。
    pub binding_store: Arc<PgSubflowBindingStore>,
    /// 决策表持久化（businessRuleTask 引用的表随注册落库，启动装载回引擎；flow 租户库）。
    pub decision_store: Arc<PgDecisionStore>,
    /// 变量变更历史 + TTL 归档（start/complete/set-variables 三路径捕获；flow 租户库）。
    pub var_history_store: Arc<PgVarHistoryStore>,
    /// 已注册的自分级路由维度字典（RD2）：供 /flow/dimensions 列举 + 维度条目读取。org 内建不在内。
    pub dimension_specs: Arc<Vec<DimRegistration>>,
    /// 审批定义组织图（P0）：IAM 库直连 + 祖先链 TTL 缓存（工作台/保存校验/悬空对账共用）。
    pub org_graph: Arc<crate::approval::PgOrgGraph>,
    /// 审批定义运行时解析器（P0）：继承解析 + D1 生效组织链（引擎已注入同一实例）。
    pub approval_resolver: Arc<crate::approval::PgApprovalResolver>,
    /// 本运行时所属租户（供后台任务/日志标识）。
    pub tenant: String,
}

/// 一个自分级路由维度字典的注册项（RD2）——把 DCT 字典元数据映射成路由所需的物理规格 + 展示信息。
#[derive(Clone, Debug)]
pub struct DimRegistration {
    /// 维度 key（= 字典 dictCode）。
    pub dim_key: String,
    /// 展示名（维度选择器显示）。
    pub name: String,
    /// 物理规格（表/pk/路径列/分隔符）——喂给 PgSubflowRouter 做继承解析。
    pub spec: cmx_flow_store_pg::DimSpec,
    /// 条目展示名列（如 name / label）。
    pub name_col: String,
    /// 父引用列（自分级有；None = 平级）。
    pub parent_col: Option<String>,
    /// 是否自分级（有物化路径可继承）。
    pub self_hierarchy: bool,
}

/// 从环境变量 `FLOW_ROUTING_DIMENSIONS`（JSON 数组）解析路由维度注册（RD2）。
/// 每项形如：`{"dimKey":"legal_entity","name":"法人公司","table":"cf_legal_entity",
///   "idCol":"id","pathCol":"full_path","delim":".","nameCol":"name","parentCol":"parent_id"}`。
/// 缺省/解析失败 → 空（仅内建 org 维度，向后兼容）。
fn parse_dim_registrations() -> Vec<DimRegistration> {
    let raw = match std::env::var("FLOW_ROUTING_DIMENSIONS") {
        Ok(s) if !s.trim().is_empty() => s,
        _ => return Vec::new(),
    };
    let arr: Vec<serde_json::Value> = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "FLOW_ROUTING_DIMENSIONS 解析失败，忽略（仅内建 org 维度）");
            return Vec::new();
        }
    };
    let s = |v: &serde_json::Value, k: &str| v.get(k).and_then(|x| x.as_str()).map(|x| x.to_string());
    arr.into_iter()
        .filter_map(|v| {
            let dim_key = s(&v, "dimKey")?;
            let table = s(&v, "table")?;
            let parent_col = s(&v, "parentCol");
            Some(DimRegistration {
                name: s(&v, "name").unwrap_or_else(|| dim_key.clone()),
                self_hierarchy: parent_col.is_some(),
                spec: cmx_flow_store_pg::DimSpec {
                    table,
                    id_col: s(&v, "idCol").unwrap_or_else(|| "id".into()),
                    path_col: s(&v, "pathCol").unwrap_or_else(|| "full_path".into()),
                    delim: s(&v, "delim").unwrap_or_else(|| ".".into()),
                },
                name_col: s(&v, "nameCol").unwrap_or_else(|| "name".into()),
                parent_col,
                dim_key,
            })
        })
        .collect()
}

/// 每租户运行时缓存：tenant → 该租户运行时的 OnceCell。懒建（首访某租户时建一次）。
///
/// db-per-tenant：每租户一套 store/引擎/定义/webhook，物理隔离。默认租户 = 原单库形态（零回归）。
/// **map 锁只护「取/插空 cell」（廉价、瞬时释放）**，昂贵的 build（连池+建表+装载定义，多次网络往返）
/// 在 per-tenant 的 `OnceCell::get_or_try_init` 内单飞——不持全局锁，故一租户冷启不阻塞其它租户/poller。
/// 这也让「该租户数据源注册 + build」严格执行一次（OnceCell 保证），避免重复 register 把连接池 drop 重建。
type TenantCell = Arc<OnceCell<Arc<FlowRuntime>>>;

static RUNTIMES: std::sync::OnceLock<RwLock<HashMap<String, TenantCell>>> =
    std::sync::OnceLock::new();

fn runtimes() -> &'static RwLock<HashMap<String, TenantCell>> {
    RUNTIMES.get_or_init(|| RwLock::new(HashMap::new()))
}

/// 取当前请求租户的流程运行时（handler 用；读 task_local 租户，缓存命中即返，否则懒建）。
pub async fn flow() -> crate::resp::Result<Arc<FlowRuntime>> {
    flow_for_tenant(&current_tenant()).await
}

/// 全部已建成租户运行时快照（R4.2 失效 poller 等跨租户遍历用；读锁短持有，cell 未建跳过）。
pub(crate) async fn all_runtimes() -> Vec<Arc<FlowRuntime>> {
    runtimes()
        .read()
        .await
        .values()
        .filter_map(|cell| cell.get().cloned())
        .collect()
}

/// 取指定租户的运行时：per-tenant OnceCell 单飞懒建（首访注册数据源 + build_for 一次）。
pub async fn flow_for_tenant(tenant: &str) -> crate::resp::Result<Arc<FlowRuntime>> {
    // 1) 取该租户的 cell（map 锁只护这一步，瞬时释放；不在锁内做 async build）。
    let cell: TenantCell = {
        // 快路径：读锁命中已存在的 cell。
        if let Some(c) = runtimes().read().await.get(tenant).cloned() {
            c
        } else {
            // 慢路径：写锁下 entry-or-insert 空 cell（廉价）。
            runtimes()
                .write()
                .await
                .entry(tenant.to_string())
                .or_insert_with(|| Arc::new(OnceCell::new()))
                .clone()
        }
    };
    // 2) 在 per-tenant cell 上单飞建（不持 map 锁）。已建则直接返缓存。
    cell.get_or_try_init(|| build_tenant_runtime(tenant))
        .await
        .cloned()
}

/// 注册该租户数据源 + build 一次（供 OnceCell::get_or_try_init 调用，保证单飞执行一次）。
async fn build_tenant_runtime(tenant: &str) -> crate::resp::Result<Arc<FlowRuntime>> {
    let cfg = TenancyConfig::global();
    let flow_db = cfg.flow_db_id(tenant);
    let iam_db = cfg.iam_db_id(tenant);
    register_tenant_datasources(tenant, &flow_db, &iam_db)
        .await
        .map_err(|e| bridge(format!("租户[{tenant}]数据源注册失败: {e}")))?;
    Ok(Arc::new(build_for(tenant, &flow_db, &iam_db).await?))
}


/// 构建某租户的流程运行时。所有 &mut 调用在包 Arc 之前完成，规避 &mut/单例竞态。
async fn build_for(
    tenant: &str,
    flow_db_id: &str,
    iam_db_id: &str,
) -> crate::resp::Result<FlowRuntime> {
    // 1) 运行态 store + 定义 store（该租户库），建表。
    let store = PgRuntimeStore::new(flow_db_id);
    store
        .ensure_schema()
        .await
        .map_err(|e| bridge(format!("流程运行态建表失败: {e}")))?;

    let def_svc = Arc::new(DefinitionService::new(PgDefinitionStore::new(flow_db_id)));
    def_svc
        .ensure_schema()
        .await
        .map_err(|e| bridge(format!("流程定义建表失败: {e}")))?;

    // P0 审批定义域：两表自举（租户运行态库）+ 组织图（IAM 库，TTL 缓存）。失败仅告警
    // （表可能已由迁移建好）；解析器注入失败等于审批定义功能不可用——建表失败必须显式暴露。
    if let Err(e) = crate::approval::ensure_schema().await {
        tracing::warn!(error = %e, "审批定义表自举失败（继续启动；保存/解析将报错）");
    }
    let org_graph = Arc::new(crate::approval::PgOrgGraph::new());

    // 2) 引擎：按适配器配置注入候选人 resolver + 子流程 router + serviceTask delegate。
    //    mode(mock|http|pg) 从环境变量选（AdapterConfig::from_env），**默认全 pg**——与抽核前
    //    写死 Pg* 注入等价，故平台内嵌与既有测试零回归。独立微服务显式设 =http/=mock。
    let cfg = AdapterConfig::from_env();
    let mut engine = Engine::new(store);

    // P0：审批定义解析器注入引擎（提交闸 + 继承解析 + D1 生效组织链生效）。
    let approval_resolver = Arc::new(crate::approval::PgApprovalResolver::new(org_graph.clone()));
    engine.set_approval_resolver(approval_resolver.clone());
    tracing::info!("审批定义解析器已注入引擎（提交闸 + 继承解析生效）");

    // 候选人解析（身份）：**先看 local 模式**（可选内建身份模块，fid_* 表）——独立部署且无外部
    // IAM 时用。未设 local 则退回适配器 mode(pg 默认/http/mock)，行为与 P0 前完全一致（零回归）。
    if identity_is_local() {
        let fid_db = iam_db_id.to_string();
        // 建 fid_* 表（幂等）。建表失败不致命：记日志后仍注入 resolver（表可能已由迁移建好）。
        let store = cmx_flow_identity::IdentityStore::new(&fid_db);
        if let Err(e) = store.ensure_schema().await {
            tracing::warn!(error = %e, "内建身份 fid_* 建表失败（继续，表可能已存在）");
        }
        tracing::info!(db = %fid_db, "候选人解析走内建身份模块(local, fid_* 表)");
        engine.set_resolver(Arc::new(cmx_flow_identity::LocalAssigneeResolver::new(fid_db)));
    } else {
        match cfg.identity_mode {
            AdapterMode::Pg => {
                engine.set_resolver(Arc::new(PgIamAssigneeResolver::new(iam_db_id)));
            }
            AdapterMode::Http => match &cfg.identity_target {
                // 目标 = [service_rpc.services] 服务目录键（地址/鉴权/重试由基座承载）。
                Some(target) => match HttpAssigneeResolver::new(target) {
                    Some(r) => {
                        tracing::info!(target, "候选人解析走外部身份服务(http, 服务目录键)");
                        engine.set_resolver(Arc::new(r));
                    }
                    None => {
                        tracing::warn!("FLOW_IDENTITY_TARGET 配了但基座未初始化（init_infra 未跑？），回退 mock");
                        engine.set_resolver(Arc::new(MockAssigneeResolver));
                    }
                },
                None => {
                    tracing::warn!("FLOW_IDENTITY_MODE=http 但缺 FLOW_IDENTITY_TARGET，回退 mock");
                    engine.set_resolver(Arc::new(MockAssigneeResolver));
                }
            },
            AdapterMode::Mock => {
                tracing::info!("候选人解析走 mock（脱外部）");
                engine.set_resolver(Arc::new(MockAssigneeResolver));
            }
        }
    }

    // 子流程路由：pg 沿维度字典物化路径继承 / http 接外部服务 / mock 逻辑 key 直返。
    // RD2：pg 模式下把已注册的自分级维度字典规格喂给 router（org 内建，其余从 FLOW_ROUTING_DIMENSIONS）。
    let dim_regs = parse_dim_registrations();
    match cfg.subflow_mode {
        AdapterMode::Pg => {
            let mut router = PgSubflowRouter::new(iam_db_id);
            for d in &dim_regs {
                router.register_dim(d.dim_key.clone(), d.spec.clone());
            }
            // RD5：配了 FLOW_DIMENSION_MODE=http + FLOW_DIMENSION_TARGET → 继承步经外部服务读维度层级
            //      （独立部署不共享字典库；绑定表仍本地）。默认 None = 直连字典表继承（零回归）。
            let router = match dimension_http_target() {
                Some(target) => match HttpDimensionResolver::new(&target) {
                    Some(r) => {
                        tracing::info!(target, "子流程继承：维度层级经外部服务解析（RD5, 服务目录键）");
                        router.with_dim_resolver(Arc::new(r))
                    }
                    None => {
                        tracing::warn!("FLOW_DIMENSION_TARGET 配了但基座未初始化，维度继承退回库内解析");
                        router
                    }
                },
                None => router,
            };
            engine.set_subflow_router(Arc::new(router));
        }
        AdapterMode::Http => match &cfg.subflow_target {
            Some(target) => match HttpSubflowRouter::new(target) {
                Some(r) => {
                    tracing::info!(target, "子流程路由走外部服务(http, 服务目录键)");
                    engine.set_subflow_router(Arc::new(r));
                }
                None => {
                    tracing::warn!("FLOW_SUBFLOW_TARGET 配了但基座未初始化（init_infra 未跑？），回退 mock");
                    engine.set_subflow_router(Arc::new(MockSubflowRouter));
                }
            },
            None => {
                tracing::warn!("FLOW_SUBFLOW_MODE=http 但缺 FLOW_SUBFLOW_TARGET，回退 mock");
                engine.set_subflow_router(Arc::new(MockSubflowRouter));
            }
        },
        AdapterMode::Mock => {
            tracing::info!("子流程路由走 mock（脱外部）");
            engine.set_subflow_router(Arc::new(MockSubflowRouter));
        }
    }

    // serviceTask delegate：内置 riskDelegate 始终注册（进程内，零外部）；另按配置注册
    // httpDelegate（外包外部 URL）或 mockDelegate（no-op）——BPMN 用哪个由节点 delegate 键决定。
    engine.register_delegate("riskDelegate", RiskDelegate);
    // E2E/测试用 delegate：仅当 `FLOW_ENABLE_E2E_DELEGATES=1`（或 true）时注册——生产二进制默认不含。
    // 用于真机验证 P1（异步）/A8·A3（抛 BPMN 错误）/P2（恒失败死信）的服务任务路径。
    if std::env::var("FLOW_ENABLE_E2E_DELEGATES")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        engine.register_delegate("e2eOkDelegate", E2eOkDelegate); // 成功（配 async 验 P1）
        engine.register_delegate("e2eBpmnErr", E2eBpmnErrDelegate); // 抛 BPMN 错误 E_RISK（验 A8/A3）
        engine.register_delegate("e2eAlwaysFail", E2eAlwaysFailDelegate); // 恒失败（验 P2 死信）
        tracing::warn!("已注册 E2E 测试 delegate（FLOW_ENABLE_E2E_DELEGATES 开启）——生产环境勿开");
    }
    match cfg.delegate_mode {
        AdapterMode::Http => match &cfg.delegate_target {
            Some(target) => match HttpDelegate::new(target) {
                Some(d) => {
                    tracing::info!(target, "serviceTask 外包外部 delegate(http, 服务目录键)，键=httpDelegate");
                    engine.register_delegate("httpDelegate", d);
                }
                None => {
                    tracing::warn!("FLOW_DELEGATE_TARGET 配了但基座未初始化（init_infra 未跑？），不注册 httpDelegate")
                }
            },
            None => tracing::warn!("FLOW_DELEGATE_MODE=http 但缺 FLOW_DELEGATE_TARGET，不注册 httpDelegate"),
        },
        AdapterMode::Mock => {
            engine.register_delegate("mockDelegate", MockDelegate);
        }
        // pg：无独立 delegate 概念，仅内置 riskDelegate（保持现状）。
        AdapterMode::Pg => {}
    }

    // 规则引擎决策集成（方案 A · P1）：把 businessRuleTask 级的「真决策」外包给 cmx-rulesengine。
    // 默认关闭（FLOW_RULES_MODE 缺省/off → 零行为变化）；置 http 时，按 allowlist 为每个可调用的
    // decisionKey 注册一个 RulesEngineDelegate，注册键 = `rules:<decisionKey>`——BPMN 里
    // serviceTask 用 delegate="rules:<key>" 即路由到规则引擎。engine 核心/businessRuleTask 均不动。
    //
    // 决策键暴露走配置 allowlist（FLOW_RULES_DECISIONS=key1,key2）——引擎注册表是精确匹配、
    // 无前缀回退，故 P1 在此显式注册，不碰引擎核（自动扫描定义需改引擎，留 P2 接缝方案 B）。
    if matches!(AdapterMode::from_env("FLOW_RULES_MODE", AdapterMode::Mock), AdapterMode::Http) {
        let service_key = std::env::var("FLOW_RULES_SERVICE").unwrap_or_else(|_| "rules".to_string());
        let trace_persist = std::env::var("FLOW_RULES_TRACE_PERSIST")
            .map(|v| TracePersist::parse(&v))
            .unwrap_or_default();
        let keys: Vec<String> = std::env::var("FLOW_RULES_DECISIONS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if keys.is_empty() {
            tracing::warn!("FLOW_RULES_MODE=http 但 FLOW_RULES_DECISIONS 为空，未注册任何规则决策");
        }
        for key in keys {
            match RulesEngineDelegate::new(
                service_key.clone(),
                key.clone(),
                Some(tenant.to_string()),
                trace_persist,
            ) {
                Some(d) => {
                    let delegate_key = format!("rules:{key}");
                    tracing::info!(
                        service = service_key.as_str(),
                        decision = key.as_str(),
                        "规则决策外包 cmx-rulesengine，delegate 键={delegate_key}"
                    );
                    engine.register_delegate(delegate_key, d);
                }
                None => tracing::warn!(
                    "FLOW_RULES_MODE=http 配了但基座未初始化（init_infra 未跑？），跳过规则决策 [{key}]"
                ),
            }
        }
    }

    // 2b) 子流程绑定管理面（IAM 库）。生产库不由引擎 ensure_schema 覆盖，故此处兜底建表，
    //     补上历史缺口（原来绑定表只靠 demo 的 CREATE TABLE 种入，生产从未建）。
    let binding_store = PgSubflowBindingStore::new(iam_db_id);
    if let Err(e) = binding_store.ensure_schema().await {
        tracing::warn!(error = %e, "子流程绑定表建表失败（组织路由配置将不可用）");
    }

    // 2c) F1/F3 集成支撑表（该租户库）：单据↔实例关联 + 任务意见留痕。幂等自举，失败仅告警。
    //     build_for 在请求 scope 外运行，故用 tenant::scope 包一层，让 biz_link 里的
    //     current_flow_db_id() 解析到本租户库（否则回退默认租户库，multi 下会串库）。
    let flow_db = flow_db_id.to_string();
    crate::tenant::scope(crate::tenant::TenantCtx::new(tenant), async move {
        if let Err(e) = crate::biz_link::ensure_schema().await {
            tracing::warn!(error = %e, "F1/F3 集成表建表失败（单据关联/意见留痕将不可用）");
        }
        // 2d) F4 表单注册表种入内置示例绑定（幂等）。失败仅告警。
        if let Err(e) = crate::biz_link::seed_form_bindings().await {
            tracing::warn!(error = %e, "F4 表单绑定种子失败（待办打开表单将退回硬编码兜底）");
        }
        // 2e) 事件订阅域三表（20260902 重构方案）：流程分组 + 定义分组列 + 事件订阅者/
        //     投递队列，幂等自举。
        if let Err(e) = crate::event_store::ensure_schema(&flow_db).await {
            tracing::warn!(error = %e, "事件订阅域建表失败（出站事件投递将不可用）");
        }
        // 注：订阅者以库中订阅表为唯一真源（管理页/REST 维护）；env 种子导入已移除，
        // 新环境须在管理端显式创建订阅者。
    })
    .await;

    // 3) 装载库里已发布的定义（设计器产物）。编译失败项跳过不阻断整体启动。
    //    R4.1 装载协议：load_published_definitions 已回填 def.version，此处
    //    deploy_versioned(promote_active=true) 双写 active 槽 + pinned[active_version]——
    //    发起按 active 取并冻结版本，在跑实例（含刚发起的）按 pin 版本推进。
    let mut definitions: Vec<ProcessDefinition> = Vec::new();
    match def_svc.load_published_definitions().await {
        Ok((loaded, errors)) => {
            for (k, e) in &errors {
                tracing::warn!(def = %k, error = %e, "已发布定义编译失败，跳过装载");
            }
            for def in loaded {
                tracing::info!(key = %def.key, version = ?def.version, "装载已发布流程定义");
                if let Err(e) = engine.deploy_versioned(def.clone(), true) {
                    tracing::warn!(error = %e, "装载流程定义失败");
                    continue;
                }
                definitions.push(def);
            }
        }
        Err(e) => tracing::warn!(error = %e, "读取已发布定义失败"),
    }

    // 3a) R4.1 装载扩展：在跑实例 pin 的历史版本也装载（pinned 槽 + rt.definitions 双入）。
    //     作用：① 重启后在跑实例立即可推进（不依赖惰性 loader 兜底）；② rt.definitions
    //     覆盖「active + 在跑 pin」全集，供待办表单投影与 FORM_KEY 引用检查按版本取数。
    //     与 active 相同的版本已由上一步 promote 双写，跳过；失败仅告警不阻断启动。
    //     只装 state='ACTIVE' 的实例——终态实例的 pin 版本不装（投影退 active，文档声明）。
    //     实例表跨域只读查询放 app 层直查（def crate 只管定义域表，同文件 incident 扫描先例）。
    match load_running_pins(flow_db_id).await {
        Ok(pins) => {
            for (key, version) in pins {
                if definitions
                    .iter()
                    .any(|d| d.key == key && d.version == Some(version))
                {
                    continue;
                }
                let pin_def = match def_svc.get_version(&key, version).await {
                    Ok(Some(rec)) => match cmx_flow_bpmn::compile(&rec.bpmn_xml) {
                        Ok(mut def) => {
                            def.version = Some(version);
                            def
                        }
                        Err(e) => {
                            tracing::warn!(key = %key, version, error = %e, "pin 历史版本编译失败（推进时走惰性 loader）");
                            continue;
                        }
                    },
                    Ok(None) => {
                        tracing::warn!(key = %key, version, "pin 版本快照不存在（推进时走惰性 loader）");
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(key = %key, version, error = %e, "读 pin 版本快照失败（推进时走惰性 loader）");
                        continue;
                    }
                };
                if let Err(e) = engine.deploy_versioned(pin_def.clone(), false) {
                    tracing::warn!(key = %key, version, error = %e, "装载 pin 历史版本失败");
                    continue;
                }
                tracing::info!(key = %key, version, "装载在跑实例 pin 的历史版本");
                definitions.push(pin_def);
            }
        }
        Err(e) => tracing::warn!(error = %e, "查询在跑实例 pin 集合失败"),
    }

    // 3a-2) R4.1 惰性装载器注入：启动后仍有 pin 版本不在内存时（如上面装载失败的行），
    //       推进路径经 loader 按需装载驻留。Arc<engine> 前注入（&mut 阶段）。
    engine.set_definition_loader(Arc::new(DefSvcLoader { svc: def_svc.clone() }));

    // 3b) 决策表持久化：建表兜底 + 装载库里已落库的决策表回引擎注册表（businessRuleTask 依赖）。
    //     决策表是设计态产物，与定义同库同租户（flow 库）。失败仅告警，不阻断启动。
    let decision_store = PgDecisionStore::new(flow_db_id);
    if let Err(e) = decision_store.ensure_schema().await {
        tracing::warn!(error = %e, "决策表建表失败（决策表持久化不可用，仅内存热注册）");
    }
    match decision_store.load_all().await {
        Ok((tables, errors)) => {
            for (k, e) in &errors {
                tracing::warn!(decision = %k, error = %e, "决策表解析失败，跳过装载");
            }
            let n = tables.len();
            for t in tables {
                engine.register_decision(t);
            }
            if n > 0 {
                tracing::info!(count = n, "装载已落库决策表");
            }
        }
        Err(e) => tracing::warn!(error = %e, "读取已落库决策表失败"),
    }

    // 3c) 变量历史表兜底建表（flow 库；start/complete/set-variables 捕获变更）。失败仅告警。
    let var_history_store = PgVarHistoryStore::new(flow_db_id);
    if let Err(e) = var_history_store.ensure_schema().await {
        tracing::warn!(error = %e, "变量历史表建表失败（变量历史不可用）");
    }

    Ok(FlowRuntime {
        engine: Arc::new(engine),
        definitions: Arc::new(RwLock::new(definitions)),
        def_svc,
        binding_store: Arc::new(binding_store),
        decision_store: Arc::new(decision_store),
        var_history_store: Arc::new(var_history_store),
        dimension_specs: Arc::new(dim_regs),
        org_graph,
        approval_resolver,
        tenant: tenant.to_string(),
    })
}

/// 查在跑实例 pin 的 (definition_key, definition_version) 去重集合（R4.1 装载扩展）。
///
/// 只取 `state='ACTIVE'`——终态实例的 pin 版本不装载（已办/CC 等终态投影退 active 近似，
/// 避免装载集合随历史实例无限膨胀，文档显式声明）。NULL（存量回填前行）排除。
async fn load_running_pins(flow_db_id: &str) -> Result<Vec<(String, i32)>, String> {
    let sql = "SELECT DISTINCT definition_key, definition_version FROM cmx_flow_instance \
               WHERE state = 'ACTIVE' AND definition_version IS NOT NULL";
    let ds = cmx_database_pg::query_sql(flow_db_id, None, sql, "flow_running_pins")
        .await
        .map_err(|e| format!("查询在跑实例 pin 失败: {e}"))?;
    let schema = ds.schema.as_ref();
    let mut out = Vec::with_capacity(ds.row_count());
    for row in ds.iter() {
        let key = row
            .get_by_name(schema, "definition_key")
            .and_then(|v| match v {
                cmx_core::model::cell::DataValue::String(s) => Some(s.clone()),
                cmx_core::model::cell::DataValue::ShortStr(s)
                | cmx_core::model::cell::DataValue::LongStr(s) => Some(s.to_string()),
                _ => None,
            });
        let ver = row
            .get_by_name(schema, "definition_version")
            .and_then(|v| match v {
                cmx_core::model::cell::DataValue::Int(i) => Some(*i as i32),
                _ => None,
            });
        if let (Some(k), Some(v)) = (key, ver) {
            out.push((k, v));
        }
    }
    Ok(out)
}

/// R4.1 定义惰性装载器：在跑实例 pin 的历史版本不在内存时按 (key, version) 从版本快照表
/// 重编译装载（命中后由引擎驻留 pinned 槽）。None = 版本不存在/编译失败——引擎报
/// DefinitionNotFound，不重试（轮询指纹兜底会周期性再触发装载，R4.2）。
struct DefSvcLoader {
    svc: Arc<DefinitionService<PgDefinitionStore>>,
}

#[async_trait]
impl cmx_flow_model::DefinitionLoader for DefSvcLoader {
    async fn load(&self, key: &str, version: i32) -> Option<ProcessDefinition> {
        let rec = self.svc.get_version(key, version).await.ok()??;
        match cmx_flow_bpmn::compile(&rec.bpmn_xml) {
            Ok(mut def) => {
                def.version = Some(version);
                Some(def)
            }
            Err(e) => {
                tracing::warn!(key, version, error = %e, "惰性装载 pin 版本编译失败");
                None
            }
        }
    }
}

/// 启动后台定时器 poller：每 5 秒推进一次**所有已建租户运行时**的到期边界定时器。
///
/// db-per-tenant：task_local 不跨 spawn，故 poller 不靠请求租户，而是遍历运行时缓存
/// （`RUNTIMES`）逐个 `trigger_due_timers`。宿主先调 [`flow`]/[`flow_for_tenant`] 让默认租户
/// 运行时就绪（fail-fast 暴露 DB/schema 问题），后续新租户首访时进缓存、poller 下一 tick 自动纳入。
pub async fn spawn_timer_poller() -> crate::resp::Result<()> {
    // fail-fast：先建默认租户运行时（暴露 DB/schema 问题；与单租户旧行为一致）。
    let _ = flow_for_tenant(DEFAULT_TENANT).await?;
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(5));
        loop {
            ticker.tick().await;
            // 快照当前所有**已建成**租户运行时（读锁短持有；引擎调用在锁外做）。
            // cell 未初始化（租户已登记但 build 尚未完成）的跳过。
            let rts: Vec<Arc<FlowRuntime>> = runtimes()
                .read()
                .await
                .values()
                .filter_map(|cell| cell.get().cloned())
                .collect();
            for rt in rts {
                match rt.engine.trigger_due_timers(100).await {
                    Ok(fired) if !fired.is_empty() => {
                        for f in &fired {
                            tracing::info!(
                                tenant = %rt.tenant,
                                instance = %f.instance_id,
                                boundary = %f.boundary_bpmn_id,
                                interrupting = f.cancel_activity,
                                "⏰ 流程定时器触发"
                            );
                        }
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!(tenant = %rt.tenant, error = %e, "流程定时器推进出错"),
                }
            }
        }
    });
    tracing::info!("✅ 流程引擎已就绪（多租户定时器 poller 已启动）");
    Ok(())
}

/// 启动后台异步 Job 执行器：每 3 秒抢占并执行一批**所有已建租户**的异步服务任务作业（P1）。
///
/// 与定时器 poller 同构：遍历运行时缓存逐个 `run_async_jobs`。集群安全靠 store 侧
/// `acquire_async_jobs` 的 SKIP LOCKED——多进程各自跑本 poller，拿到互不相交的作业集，
/// 不会重复执行同一作业。`worker_id` 进程内唯一（pid + 启动纳秒），作为锁持有者标识。
pub async fn spawn_async_job_poller() -> crate::resp::Result<()> {
    let _ = flow_for_tenant(DEFAULT_TENANT).await?;
    // 进程唯一 worker 标识：同一 pid 内两次启动（理论上不会）也因纳秒不同而区分。
    let worker_id = format!(
        "async-worker-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    );
    tracing::info!("✅ 流程引擎异步 Job 执行器已启动（SKIP LOCKED 集群安全，worker={worker_id}）");
    tokio::spawn(async move {
        // 锁定时长 60s：单个 delegate 应远快于此；崩溃/超时后锁自然过期，作业可被重抢（至少一次语义）。
        const LOCK_SECS: i64 = 60;
        const BATCH: usize = 50;
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(3));
        loop {
            ticker.tick().await;
            let rts: Vec<Arc<FlowRuntime>> = runtimes()
                .read()
                .await
                .values()
                .filter_map(|cell| cell.get().cloned())
                .collect();
            for rt in rts {
                match rt.engine.run_async_jobs(&worker_id, LOCK_SECS, BATCH).await {
                    Ok(n) if n > 0 => {
                        tracing::info!(tenant = %rt.tenant, completed = n, "⚙️ 异步服务任务已执行")
                    }
                    Ok(_) => {}
                    Err(e) => {
                        tracing::warn!(tenant = %rt.tenant, error = %e, "异步 Job 执行出错")
                    }
                }
            }
        }
    });
    Ok(())
}

/// 启动后台投递 poller（每 2 秒）：对所有已建租户运行态抢占并投递一批到期的事件行。
///
/// 与异步 Job 执行器同构的多副本安全：租约列（claim 打锁 + 逐行续租 + 持有者守卫落结果，
/// `event_outbox::LEASE_SECS`）+ SKIP LOCKED——N 副本各自跑本 poller，租约有效期内抢到
/// 互不相交的行集；投递语义 at-least-once（接收方按 delivery_id 或业务键幂等）。
pub async fn spawn_event_delivery_poller() -> crate::resp::Result<()> {
    use crate::event_outbox::poll_once;
    let _ = flow_for_tenant(DEFAULT_TENANT).await?;
    let worker_id = format!(
        "event-worker-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    );
    tracing::info!("✅ 事件投递 poller 已启动（租约 + SKIP LOCKED 集群安全，worker={worker_id}）");
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(2));
        loop {
            ticker.tick().await;
            let rts: Vec<Arc<FlowRuntime>> = runtimes()
                .read()
                .await
                .values()
                .filter_map(|cell| cell.get().cloned())
                .collect();
            for rt in rts {
                poll_once(&rt, &worker_id).await;
            }
        }
    });
    Ok(())
}

/// 启动后台投递流水 retention 清理（v2.4 批次 1 轻量项）：每小时对**所有已建租户运行态**
/// 清理终态（DONE/SKIPPED）超过 [`DELIVERY_RETENTION_DAYS`] 天的投递行——delivery 行自 M1
/// 上线起无限增长，不等批次 6 的 010 清理框架；默认 30 天（`[flow] retention.delivery_days`
/// 可配，0 = 禁用）。仅 outbox 模式生效（legacy 无投递行）。
pub const DELIVERY_RETENTION_DAYS: i64 = 30;

/// 终态实例运行态行保留天数（技术债 010：hi 表归档后 N 天删运行态行）。
/// `[flow] retention.instance_days` 可配，默认 30，0 = 禁用。
pub const INSTANCE_RETENTION_DAYS: i64 = 30;

/// retention 配置快照（启动时读定）。
fn retention_days(env_key: &str, default_days: i64) -> i64 {
    cmx_utils::ConfigManager::try_global()
        .and_then(|cm| cm.get_string(env_key).ok())
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(default_days)
}

/// 删除一批终态实例的**全部运行态行**（hi 归档保留，审计不断链）。
/// 返回 (实例数, 删除总行数)。单实例 10 表同事务删除（007 剥离后 cc/台账也一并清理——
/// 它们只随 010 的终态清理物理删除）。
pub async fn purge_terminal_instances(db_id: &str, days: i64) -> Result<(usize, usize), String> {
    use cmx_core::model::cell::DataValue;
    use cmx_database_pg::{SqlParams, query_sql_with_params};
    // 先取一批候选（每轮最多 200 实例，防长事务）。
    let ds = query_sql_with_params(
        db_id,
        None,
        "SELECT id FROM cmx_flow_instance \
         WHERE state IN ('COMPLETED','TERMINATED') AND ended_at < now() - make_interval(days => $1) \
         ORDER BY ended_at LIMIT 200",
        SqlParams::DataValues(vec![DataValue::Int(days)]),
        "flow_retention_candidates",
    )
    .await
    .map_err(|e| format!("查终态实例失败: {e}"))?;
    let ids: Vec<String> = ds
        .iter()
        .filter_map(|row| match row.get_by_name(ds.schema.as_ref(), "id") {
            Some(cmx_core::model::cell::DataValue::String(s)) => Some(s.clone()),
            _ => None,
        })
        .collect();
    let mut total_rows = 0usize;
    for iid in &ids {
        let tables = [
            "cmx_flow_token",
            "cmx_flow_task",
            "cmx_flow_mi_scope",
            "cmx_flow_job",
            "cmx_flow_task_candidate",
            "cmx_flow_cc",
            "cmx_flow_task_delegation",
            "cmx_flow_message_subscription",
            "cmx_flow_async_job",
            // 审查 O-02 补齐：incident 台账（OPEN 行指向已删实例成幽灵、RESOLVED 无限累积）
            // 与死信行（实例已删则重投必败，随实例按同一保留期清理）。
            "cmx_flow_incident",
            "cmx_flow_deadletter_job",
            "cmx_flow_instance",
        ];
        let mut ops: Vec<(String, SqlParams)> = Vec::new();
        let params_of = |iid: &str| {
            SqlParams::DataValues(vec![DataValue::String(iid.to_string())])
        };
        // 子表按 instance_id 删；instance 表最后按主键删。
        for t in tables.iter().take(tables.len() - 1) {
            ops.push((format!("DELETE FROM {t} WHERE instance_id = $1"), params_of(iid)));
        }
        ops.push(("DELETE FROM cmx_flow_instance WHERE id = $1".to_string(), params_of(iid)));
        let manager = cmx_database_pg::get_default_pg_db_manager();
        let txn = manager.get_transaction_context();
        let txn_id = txn.begin(db_id).await.map_err(|e| format!("开事务失败: {e}"))?;
        let mut rows = 0usize;
        let mut ok = true;
        for (sql, params) in ops {
            // SqlParams 未实现 Clone，按值消费；失败即回滚跳出。
            match cmx_database_pg::execute_sql_with_params(db_id, Some(&txn_id), &sql, params).await {
                Ok(n) => rows += n as usize,
                Err(e) => {
                    let _ = txn.rollback(&txn_id).await;
                    tracing::warn!(instance = %iid, error = %e, "终态实例清理失败（本轮跳过）");
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            txn.commit(&txn_id).await.map_err(|e| format!("提交失败: {e}"))?;
            total_rows += rows;
        }
    }
    Ok((ids.len(), total_rows))
}

/// 技术债 010：运行态数据生命周期治理——统一清理任务（一框架两用）。
///
/// 每小时 tick，遍历所有已建租户：
/// 1. 终态实例运行态行清理（`[flow] retention.instance_days`，默认 30 天，0 = 禁用）——
///    hi_instance/hi_task 归档保留，运行态 10 表行删除，待办/定时器扫描的活性数据集不再被终态数据稀释；
/// 2. webhook 投递流水终态行清理（`[flow] retention.delivery_days`，默认 30 天，0 = 禁用）——
///    001-M3 的 DONE/SKIPPED 清理复用本框架（原独立 spawn_delivery_retention 并入）。
///
/// 每轮清理行数打 info 日志（可观测）。
pub async fn spawn_delivery_retention() -> crate::resp::Result<()> {
    // 001-M3：legacy 已删，投递行恒存在——delivery 清理不再依赖模式判断。
    let instance_days = retention_days("flow.retention.instance_days", INSTANCE_RETENTION_DAYS);
    let delivery_days = retention_days("flow.retention.delivery_days", DELIVERY_RETENTION_DAYS);
    if instance_days <= 0 && delivery_days <= 0 {
        tracing::info!("retention 全部禁用（instance_days={instance_days}, delivery_days={delivery_days}），清理任务未启动");
        return Ok(());
    }
    let _ = flow_for_tenant(DEFAULT_TENANT).await?;
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(3600));
        loop {
            ticker.tick().await;
            let rts: Vec<Arc<FlowRuntime>> = runtimes()
                .read()
                .await
                .values()
                .filter_map(|cell| cell.get().cloned())
                .collect();
            for rt in rts {
                let db_id = crate::tenancy::TenancyConfig::global().flow_db_id(&rt.tenant);
                // ① 终态实例运行态行清理。
                if instance_days > 0 {
                    match purge_terminal_instances(&db_id, instance_days).await {
                        Ok((0, _)) => {}
                        Ok((n, rows)) => tracing::info!(
                            tenant = %rt.tenant, instances = n, rows, days = instance_days,
                            "🧹 终态实例运行态行 retention 清理完成（hi 归档保留）"
                        ),
                        Err(e) => tracing::warn!(tenant = %rt.tenant, error = %e, "终态实例清理失败"),
                    }
                }
                // ② 投递流水清理。
                if delivery_days > 0 {
                    match crate::event_store::purge_deliveries(&db_id, delivery_days, None).await {
                        Ok(0) => {}
                        Ok(n) => tracing::info!(
                            tenant = %rt.tenant, purged = n, days = delivery_days,
                            "🧹 事件投递流水 retention 清理完成"
                        ),
                        Err(e) => tracing::warn!(tenant = %rt.tenant, error = %e, "投递流水清理失败"),
                    }
                }
            }
        }
    });
    tracing::info!("✅ 运行态 retention 清理已启动（终态实例 {instance_days} 天 / 投递流水 {delivery_days} 天，0=禁用）");
    Ok(())
}

/// 技术债 011：incident 可配置自动重试（对标 Camunda/Flowable 失败作业自动重试）。
///
/// `[flow] incident_auto_retry_secs` 间隔轮询 OPEN incident（秒；默认 0 = 关闭——自动重试
/// 对未修复的外部依赖是无效重试，默认交人工 `POST /instances/{id}/retry-incident`）。
/// 每轮最多重试 20 个实例；重试仍失败则令牌再落 Incident（台账 retries 累加，下轮再试）。
///
/// **多副本抢占**（R4.5，技术债 008④）：每实例重试前经 [`try_acquire_incident`] 条件 UPDATE
/// 抢租约（同一实例同时只有一个副本在 retry——否则 delegate 外部副作用会被多副本重复执行）；
/// 手动 `POST /instances/retry-incident` **不参与抢占**（人工语义优先，且手动场景天然低频）。
pub async fn spawn_incident_retry() -> crate::resp::Result<()> {
    let interval_secs = cmx_utils::ConfigManager::try_global()
        .and_then(|cm| cm.get_string("flow.incident_auto_retry_secs").ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0);
    if interval_secs == 0 {
        return Ok(());
    }
    let _ = flow_for_tenant(DEFAULT_TENANT).await?;
    tracing::info!("✅ incident 自动重试已启动（间隔 {interval_secs}s，每轮至多 20 实例，多副本租约抢占）");
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(interval_secs.max(5)));
        loop {
            ticker.tick().await;
            let rts: Vec<Arc<FlowRuntime>> = runtimes()
                .read()
                .await
                .values()
                .filter_map(|cell| cell.get().cloned())
                .collect();
            for rt in rts {
                // 取该租户库 OPEN incident 的实例 id（每轮限 20）。P0：config_missing 类
                // （审批定义缺失/auto_pass 成环）不自动重试——配置不修重试必然再失败，仅人工
                // retry-incident；resolve_empty 保留自动重试（组织数据修复后可自愈）。
                let db_id = crate::tenancy::TenancyConfig::global().flow_db_id(&rt.tenant);
                // DISTINCT + ORDER BY 非选择列在 PG 报错（审查 O-01）：聚合等价改写，
                // 最旧 OPEN 优先（FIFO）；失败必须可见——静默 continue 会让该功能整体失效零信号。
                let ds = cmx_database_pg::query_sql(
                    &db_id,
                    None,
                    "SELECT instance_id FROM cmx_flow_incident \
                     WHERE state = 'OPEN' AND reason NOT LIKE 'config_missing:%' \
                     GROUP BY instance_id \
                     ORDER BY max(updated_at) LIMIT 20",
                    "flow_incident_retry_scan",
                )
                .await;
                let Ok(ds) = ds else {
                    tracing::warn!(tenant = %rt.tenant, "incident 重试扫描查询失败（本轮跳过）");
                    continue;
                };
                let ids: Vec<String> = ds
                    .iter()
                    .filter_map(|row| {
                        match row.get_by_name(ds.schema.as_ref(), "instance_id") {
                            Some(cmx_core::model::cell::DataValue::String(s)) => Some(s.clone()),
                            _ => None,
                        }
                    })
                    .collect();
                let node = crate::def_invalidate::node_id().to_string();
                for iid in ids {
                    if !try_acquire_incident(&db_id, &iid, &node).await {
                        tracing::debug!(tenant = %rt.tenant, instance = %iid, "incident 重试租约被其它副本持有，本轮跳过");
                        continue;
                    }
                    // retry 仍失败 → 令牌落 Incident（台账累加）；CAS 冲突（另一副本在推进）
                    // 视为本轮放弃。两者都不向 poller 传错。
                    match rt.engine.retry_incident(&iid, cmx_flow_model::Variables::new()).await {
                        Ok(_) => {
                            tracing::info!(tenant = %rt.tenant, instance = %iid, "🔁 incident 自动重试已触发");
                            release_incident_lease(&db_id, &iid, &node, false).await;
                        }
                        Err(e) => {
                            // 分级释放：CAS Conflict（瞬态——另一操作正在推进）保留租约到过期，
                            // 防下轮立刻重抢造成写放大；真实失败立即释放（下轮可重试）。
                            let keep = incident_retry_keep_lease(&e);
                            tracing::debug!(tenant = %rt.tenant, instance = %iid, keep_lease = keep, error = ?e, "incident 自动重试未成功（仍 OPEN，下轮再试）");
                            release_incident_lease(&db_id, &iid, &node, keep).await;
                        }
                    }
                }
            }
        }
    });
    Ok(())
}

// —— R4.5：incident 自动重试多副本租约（技术债 008④）——

/// 租约时长（秒）：retry 期间实例的 incident 行被本节点独占；节点崩溃后租约自然过期可重抢。
const INCIDENT_LEASE_SECS: i64 = 60;

/// 条件 UPDATE 抢占某实例的 incident 重试租约（实例粒度——该实例全部 OPEN 行一起锁）。
///
/// 抢占条件：state=OPEN 且（无租约 / 本节点重入 / 租约已过期）。返回 false = 被其它副本
/// 持有（本轮跳过）。SQL 失败按未抢到处理（warn——下轮重试，不阻塞 poller）。
/// pub 供 PG 门控测试直调。
pub async fn try_acquire_incident(db_id: &str, instance_id: &str, node: &str) -> bool {
    use cmx_database_pg::{SqlParams, execute_sql_with_params};
    use cmx_core::model::cell::DataValue;
    let sql = "UPDATE cmx_flow_incident SET locked_by = $1, \
               lock_expires_at = now() + make_interval(secs => $2::int) \
               WHERE instance_id = $3 AND state = 'OPEN' \
               AND (locked_by IS NULL OR locked_by = $1 OR lock_expires_at < now())";
    let params = SqlParams::DataValues(vec![
        DataValue::String(node.to_string()),
        DataValue::Int(INCIDENT_LEASE_SECS),
        DataValue::String(instance_id.to_string()),
    ]);
    match execute_sql_with_params(db_id, None, sql, params).await {
        Ok(n) => n > 0,
        Err(e) => {
            tracing::warn!(instance = %instance_id, error = %e, "incident 租约抢占 SQL 失败（按未抢到处理）");
            false
        }
    }
}

/// 释放租约（分级）：`keep = true` **保留租约到过期**（CAS Conflict——另一操作正在推进该
/// 实例，立即释放会让下轮 poller 重抢造成写放大）；`keep = false` 立即释放（成功/真实失败，
/// 下轮可重试）。只清自己持有的行（locked_by = 本节点），不动他节点租约。
/// pub 供 PG 门控测试直调。
pub async fn release_incident_lease(db_id: &str, instance_id: &str, node: &str, keep: bool) {
    if keep {
        return; // 保留租约：什么都不做，等 lock_expires_at 自然过期。
    }
    use cmx_database_pg::{SqlParams, execute_sql_with_params};
    use cmx_core::model::cell::DataValue;
    let sql = "UPDATE cmx_flow_incident SET locked_by = NULL, lock_expires_at = NULL \
               WHERE instance_id = $1 AND locked_by = $2";
    let params = SqlParams::DataValues(vec![
        DataValue::String(instance_id.to_string()),
        DataValue::String(node.to_string()),
    ]);
    if let Err(e) = execute_sql_with_params(db_id, None, sql, params).await {
        tracing::warn!(instance = %instance_id, error = %e, "incident 租约释放失败（残留至租约过期）");
    }
}

/// 分级决策（纯 fn，测试直调）：重试错误是否为「瞬态并发冲突」（→ 保留租约）。
/// CAS Conflict（`Error::Store(StoreError::Conflict)`，另一副本/操作在推进）= true；
/// 其余（真实失败：delegate 错、解析错、DB 错）= false（立即释放）。
pub fn incident_retry_keep_lease(err: &cmx_flow_engine::Error) -> bool {
    matches!(
        err,
        cmx_flow_engine::Error::Store(cmx_flow_model::StoreError::Conflict(_))
    )
}

/// serviceTask delegate：按金额算风险等级写回变量（从 demo 移植）。
struct RiskDelegate;
#[async_trait]
impl JavaDelegate for RiskDelegate {
    async fn execute(&self, ctx: &mut DelegateContext<'_>) -> Result<(), cmx_flow_engine::DelegateError> {
        let amount = ctx
            .variables
            .get("amount")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let level = if amount > 50000.0 {
            "高"
        } else if amount > 10000.0 {
            "中"
        } else {
            "低"
        };
        ctx.variables.set("riskLevel", json!(level));
        Ok(())
    }
}

/// 把任意错误消息桥成 FlowError（同抽核前 BizError 桥语义：业务错误）。
fn bridge(msg: String) -> crate::resp::FlowError {
    crate::resp::biz_err(msg)
}

// ———————— E2E/测试用 delegate（真机验证服务任务三条路径） ————————

/// 成功 delegate：写标记变量（配 flowable:async="true" 验 P1 异步执行器）。
struct E2eOkDelegate;
#[async_trait]
impl JavaDelegate for E2eOkDelegate {
    async fn execute(&self, ctx: &mut DelegateContext<'_>) -> Result<(), cmx_flow_engine::DelegateError> {
        ctx.variables.set("e2eDelegateRan", json!(true));
        Ok(())
    }
}

/// 抛类型化 BPMN 错误 E_RISK 的 delegate（验 A8 错误边界 / A3 错误事件子流程）。
struct E2eBpmnErrDelegate;
#[async_trait]
impl JavaDelegate for E2eBpmnErrDelegate {
    async fn execute(&self, _ctx: &mut DelegateContext<'_>) -> Result<(), cmx_flow_engine::DelegateError> {
        Err(cmx_flow_engine::DelegateError::bpmn("E_RISK", "E2E 业务异常"))
    }
}

/// 恒失败 delegate（验 P2 死信队列：配 async 后重试耗尽转死信 + Incident）。
struct E2eAlwaysFailDelegate;
#[async_trait]
impl JavaDelegate for E2eAlwaysFailDelegate {
    async fn execute(&self, _ctx: &mut DelegateContext<'_>) -> Result<(), cmx_flow_engine::DelegateError> {
        Err("E2E 外部服务持续不可达".into())
    }
}
