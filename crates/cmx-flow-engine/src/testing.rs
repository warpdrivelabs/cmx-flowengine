/*
 * @Describe: 审批定义的内存测试装配（P0）——MemApprovalResolver + MemOrgGraph。
 *
 * 供单测 / 集成测试（cmx-flow-tests）注入 Engine：HashMap 存（def_key, org_id) → 配置内容、
 * 显式指定组织祖先链与用户主属组织。解析语义与 Pg 实现一致（继承向上、D1 回退链），
 * 测试因此可在无 DB 的前提下覆盖提交闸 / 继承链 / 四态 / 空策略全部分支。
 */

use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::RwLock;

use cmx_flow_model::{
    ApprovalDefContent, ApprovalResolver, OrgGraph, OrgSource, ResolvedNodeApproval,
    resolve_by_ancestry,
};

/// 内存组织图：显式注册祖先链（近→远）与用户主属组织。
#[derive(Default)]
pub struct MemOrgGraph {
    /// org_id → 祖先链（**含自身**、由近及远）。
    pub ancestors: HashMap<String, Vec<String>>,
    /// user_id → 主属组织。
    pub user_org: HashMap<String, String>,
    /// 存在的组织集合（org_exists 用；未注册但出现在 ancestors 里的 org 视为存在）。
    pub exists: std::collections::BTreeSet<String>,
}

impl MemOrgGraph {
    /// 注册组织祖先链：`chain[0]` 为自身，其后为各级上级（由近及远）。链上组织全部视为存在。
    pub fn set_ancestors(&mut self, chain: &[&str]) {
        let ids: Vec<String> = chain.iter().map(|s| s.to_string()).collect();
        if let Some(self_org) = ids.first() {
            self.exists.insert(self_org.clone());
        }
        self.ancestors.insert(ids[0].clone(), ids);
    }

    /// 注册用户主属组织。
    pub fn set_user_org(&mut self, user: &str, org: &str) {
        self.user_org.insert(user.to_string(), org.to_string());
        self.exists.insert(org.to_string());
    }
}

#[async_trait]
impl OrgGraph for MemOrgGraph {
    async fn ancestors(&self, org_id: &str) -> Result<Vec<String>, String> {
        Ok(self.ancestors.get(org_id).cloned().unwrap_or_default())
    }

    async fn org_exists(&self, org_id: &str) -> Result<bool, String> {
        Ok(self.exists.contains(org_id))
    }

    async fn user_primary_org(&self, user_id: &str) -> Result<Option<String>, String> {
        Ok(self.user_org.get(user_id).cloned())
    }
}

/// 内存审批解析器：(def_key, org_id) → 配置内容 + 内存组织图。
///
/// 解析算法走 [`resolve_by_ancestry`] 共享核，与 Pg 实现同一语义。
/// `default_primary_org` 是**测试便利**：未显式登记主属的用户按此组织为主属（避免几百个
/// 存量用例逐一登记）；生产 D1 链没有默认组织兜底，两级链尽即 Err。
pub struct MemApprovalResolver {
    inner: RwLock<MemInner>,
    default_primary_org: Option<String>,
}

struct MemInner {
    defs: HashMap<(String, String), ApprovalDefContent>,
    /// 通配兜底（按节点存）：链上查无命中时按此解析——动态 def_key 测试场景用。
    fallback: HashMap<String, cmx_flow_model::NodeApproval>,
    org: MemOrgGraph,
}

impl MemApprovalResolver {
    /// 新建（D1 两级链；未登记主属的用户无缺省时链尽即 Err）。
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(MemInner {
                defs: HashMap::new(),
                fallback: HashMap::new(),
                org: MemOrgGraph::default(),
            }),
            default_primary_org: None,
        }
    }

    /// 测试便利：未显式登记主属的用户按此组织为主属（`set_user_org`/`with_user_org` 登记优先）。
    pub fn set_default_primary_org(&mut self, org: &str) {
        self.default_primary_org = Some(org.to_string());
    }

    /// 同上，builder 形态。
    pub fn with_default_primary_org(mut self, org: &str) -> Self {
        self.set_default_primary_org(org);
        self
    }
}

impl Default for MemApprovalResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl MemApprovalResolver {
    /// 注册/覆盖一份审批定义内容（保存接口的测试等价物）。
    pub fn set_def(&self, def_key: &str, org_id: &str, content: ApprovalDefContent) {
        self.inner
            .write()
            .expect("审批定义锁中毒")
            .defs
            .insert((def_key.to_string(), org_id.to_string()), content);
    }

    /// 便捷注册：单节点配置。
    pub fn set_node(
        &self,
        def_key: &str,
        org_id: &str,
        node_bpmn_id: &str,
        cfg: cmx_flow_model::NodeApproval,
    ) {
        let mut content = ApprovalDefContent::default();
        content.nodes.insert(node_bpmn_id.to_string(), cfg);
        // 与已有内容合并（同 (def,org) 多节点逐个注册）。
        let mut inner = self.inner.write().expect("审批定义锁中毒");
        let entry = inner
            .defs
            .entry((def_key.to_string(), org_id.to_string()))
            .or_default();
        entry.nodes.extend(content.nodes);
    }

    /// 注册通配兜底节点：任意 def_key 链上查无命中时按此解析（resolved_from_org 记发起组织）。
    pub fn set_fallback_node(&self, node_bpmn_id: &str, cfg: cmx_flow_model::NodeApproval) {
        self.inner
            .write()
            .expect("审批定义锁中毒")
            .fallback
            .insert(node_bpmn_id.to_string(), cfg);
    }

    /// 注册祖先链便捷方法。
    pub fn set_ancestors(&mut self, chain: &[&str]) {
        self.inner
            .write()
            .expect("审批定义锁中毒")
            .org
            .set_ancestors(chain);
    }

    /// 注册用户主属组织便捷方法。
    pub fn set_user_org(&mut self, user: &str, org: &str) {
        self.inner
            .write()
            .expect("审批定义锁中毒")
            .org
            .set_user_org(user, org);
    }

    /// 注册祖先链（共享引用形态，链上组织视为存在）。
    pub fn with_ancestors(mut self, chain: &[&str]) -> Self {
        self.set_ancestors(chain);
        self
    }

    /// 注册用户主属组织（builder 形态）。
    pub fn with_user_org(mut self, user: &str, org: &str) -> Self {
        self.set_user_org(user, org);
        self
    }
}

#[async_trait]
impl ApprovalResolver for MemApprovalResolver {
    async fn effective_org(
        &self,
        param_org: Option<&str>,
        initiator: Option<&str>,
    ) -> Result<(String, OrgSource), String> {
        // D1 回退链：param → 发起人主属（两级）。default_primary_org 是测试便利缺省：
        // 未登记主属的用户（乃至无发起人的测试发起）落此组织，避免非审批关注点的存量
        // 用例逐一登记；生产实现无此路径（链尽即 Err，要求显式 orgId）。
        if let Some(o) = param_org.filter(|s| !s.trim().is_empty()) {
            return Ok((o.to_string(), OrgSource::Param));
        }
        {
            let inner = self.inner.read().expect("审批定义锁中毒");
            if let Some(initiator) = initiator
                && let Some(o) = inner.org.user_org.get(initiator)
            {
                return Ok((o.clone(), OrgSource::Primary));
            }
        }
        if let Some(o) = &self.default_primary_org {
            return Ok((o.clone(), OrgSource::Primary));
        }
        Err("发起未指定组织且发起人无主属组织：请在发起参数显式携带 orgId".to_string())
    }

    async fn resolve_node(
        &self,
        def_key: &str,
        node_bpmn_id: &str,
        org_id: &str,
    ) -> Result<Option<ResolvedNodeApproval>, String> {
        // 同步查表（无 await 点），读锁守卫活到函数尾即可。
        let inner = self.inner.read().expect("审批定义锁中毒");
        let chain = inner
            .org
            .ancestors
            .get(org_id)
            .cloned()
            .unwrap_or_else(|| vec![org_id.to_string()]);
        let lookup = |org: &str| -> Option<ApprovalDefContent> {
            inner.defs.get(&(def_key.to_string(), org.to_string())).cloned()
        };
        if let Some(hit) = resolve_by_ancestry(node_bpmn_id, &chain, &lookup) {
            return Ok(Some(hit));
        }
        // 链上无命中 → org-root 万能兜底：install_approval 把直译配置固定注册在 org-root，
        // 任意发起组织（如按 org 路由子流程的 hq/bj）都命中同一份缺省配置。
        if org_id != "org-root"
            && let Some(content) = inner.defs.get(&(def_key.to_string(), "org-root".to_string()))
            && let Some(cfg) = content.nodes.get(node_bpmn_id)
            && !cfg.inherit
        {
            return Ok(Some(ResolvedNodeApproval {
                node_bpmn_id: node_bpmn_id.to_string(),
                resolved_from_org: "org-root".to_string(),
                approval: cfg.clone(),
            }));
        }
        // 仍无命中 → 通配兜底（动态 def_key 测试场景）。
        if let Some(cfg) = inner.fallback.get(node_bpmn_id) {
            return Ok(Some(ResolvedNodeApproval {
                node_bpmn_id: node_bpmn_id.to_string(),
                resolved_from_org: org_id.to_string(),
                approval: cfg.clone(),
            }));
        }
        Ok(None)
    }
}

/// 内存候选人解析器（P0 测试夹具配套）：把审批定义 objects 表达式求值为用户 id。
///
/// - User → 该 id 本身（`user(张三)` → ["张三"]，与生产 Pg/Http 语义一致）；
/// - Role / Position / Org → 查显式注册表，**未注册返回空**（等价旧测试「无 resolver →
///   解析为空 → 裸任务」行为，不悄悄合成用户）；
/// - Initiator → 上下文发起人；OrgLeader / InitiatorLeader → 查表缺省空。
pub struct MemAssigneeResolver {
    /// 关系型引用注册表：`"ROLE:finance"` → 用户列表（kind 前缀见 [`kind_key`]）。
    pub refs: RwLock<HashMap<String, Vec<String>>>,
}

/// 注册表 key 前缀（关系型 kind → 稳定文本）。
fn kind_key(kind: cmx_flow_model::CandidateKind, value: &str) -> String {
    use cmx_flow_model::CandidateKind as K;
    let p = match kind {
        K::User => "USER",
        K::Role => "ROLE",
        K::Position => "POSITION",
        K::Org => "ORG",
        K::OrgLeader => "ORG_LEADER",
        K::Initiator => "INITIATOR",
        K::InitiatorLeader => "INITIATOR_LEADER",
    };
    format!("{p}:{value}")
}

impl MemAssigneeResolver {
    /// 注册一条关系型引用（如 `("ROLE:finance", &["u1", "u2"])`）。
    pub fn with_ref(self, key: &str, users: &[&str]) -> Self {
        self.refs
            .write()
            .expect("候选人解析锁中毒")
            .insert(
                key.to_string(),
                users.iter().map(|s| s.to_string()).collect(),
            );
        self
    }

    fn lookup(&self, key: &str) -> Vec<String> {
        self.refs
            .read()
            .expect("候选人解析锁中毒")
            .get(key)
            .cloned()
            .unwrap_or_default()
    }
}

impl Default for MemAssigneeResolver {
    fn default() -> Self {
        Self {
            refs: RwLock::new(HashMap::new()),
        }
    }
}

#[async_trait]
impl cmx_flow_model::AssigneeResolver for MemAssigneeResolver {
    async fn resolve(
        &self,
        candidate: &cmx_flow_model::CandidateRef,
    ) -> cmx_flow_model::ResolveResult<Vec<String>> {
        use cmx_flow_model::CandidateKind as K;
        Ok(match candidate.kind {
            K::User => vec![candidate.value.clone()],
            K::Role | K::Position | K::Org | K::OrgLeader => {
                self.lookup(&kind_key(candidate.kind, &candidate.value))
            }
            K::Initiator | K::InitiatorLeader => Vec::new(),
        })
    }

    async fn resolve_with(
        &self,
        candidate: &cmx_flow_model::CandidateRef,
        ctx: &cmx_flow_model::ResolveContext,
    ) -> cmx_flow_model::ResolveResult<Vec<String>> {
        use cmx_flow_model::CandidateKind as K;
        Ok(match candidate.kind {
            K::Initiator => ctx.initiator.clone().into_iter().collect(),
            K::InitiatorLeader => self.lookup(&kind_key(candidate.kind, &ctx.initiator.clone().unwrap_or_default())),
            _ => cmx_flow_model::AssigneeResolver::resolve(self, candidate).await?,
        })
    }
}
