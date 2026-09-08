/*
 * @Describe: 审批定义（组织关联）——类型化契约与运行时解析 trait（P0）。
 *
 * 模型（v5 方案 §2.1）：一条审批定义 = （流程 def_key × 组织 org_id）的**整体配置文档**，
 * 内含该流程全部审批节点的审批对象（NodeApproval）。存储为双表（definition + definition_version
 * 范式），内容 JSON 反序列化为本模块的 `ApprovalDefContent`。BPMN 节点**零审批属性**——
 * 绑定 = def_key + 节点 bpmn_id + 组织（隐式关联）。
 *
 * 运行时继承语义：节点 `inherit=true`（缺省）表示「本组织不单独配置，沿组织树向上查找」；
 * 解析时从生效组织出发逐级向上，第一个 `inherit=false` 的节点配置即命中（附 resolved_from_org）。
 *
 * 本模块只放**中立契约**（引擎与 app 共用的类型 + trait），Pg 实现落 cmx-flow-app
 * （直连 iam_db / 租户库），内存实现落 cmx-flow-engine::testing（测试装配）。
 */

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::ir::CandidateRef;

/// 一份审批定义内容：该流程全部审批节点的配置，key = 节点 bpmn_id。
///
/// BTreeMap 保证序列化键序稳定（版本 diff / 契约测试友好）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalDefContent {
    /// 审批节点配置表（key = 节点 bpmn_id）。
    #[serde(default)]
    pub nodes: BTreeMap<String, NodeApproval>,
}

/// 单个审批节点的配置（对应审批定义工作台的节点面板）。
///
/// 全字段带缺省值：JSON 省略即取缺省——`inherit=true` / `mode=Single` / `empty_policy=Incident`
/// / `self_approval=Normal`（**显式勾选才自动通过**，防「发起人确认」类节点整体静默空转）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeApproval {
    /// true（缺省）= 继承上级（本组织不单独配置，解析时向上查找）；false = 本地配置生效。
    #[serde(default = "default_true")]
    pub inherit: bool,
    /// 处理方式四态（缺省 Single 单签）。
    #[serde(default)]
    pub mode: ApprovalMode,
    /// 办理人规则（对象列表）。value 支持 `${item.xxx}` 元素插值（元素驱动-插值场景）。
    #[serde(default)]
    pub objects: Vec<CandidateRef>,
    /// 人员指定方式（D2：P0 仅 None；「由制单节点指定」「由上级节点指定」为 P1）。
    #[serde(default)]
    pub assign_way: AssignWay,
    /// 元素驱动集合变量名。与 objects 为**组合语义**非互斥（§2.5 双通道矩阵）：
    /// 空+objects 非空 → objects 解析人集即 collection；有值+objects 空 → 元素值即用户 id 直派；
    /// 有值+objects 非空 → 元素插值后逐条解析。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collection_var: Option<String>,
    /// 每个子任务携带当前元素的变量名（元素驱动场景）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element_var: Option<String>,
    /// 完成条件表达式（可空）。缺省按 mode 折叠：Any 注入 `nrOfCompletedInstances >= 1`
    /// （注入点在引擎 MI 展开臂，编译器不参与）；其余 mode None = 自然完成。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_condition: Option<String>,
    /// 空审批人策略（缺省 Incident，可见可处置，不静默跳过）。
    #[serde(default)]
    pub empty_policy: EmptyPolicy,
    /// 空策略 = Assign 时的兜底办理人（user id）。空/无效引用 → Incident。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_assignee: Option<String>,
    /// 发起人自审（缺省 Normal 照常审批）。**仅 Single 通道消费**——MI 域（含解析恰为一人的域）
    /// 一律不消费，保留发起人一票。
    #[serde(default)]
    pub self_approval: SelfApproval,
    /// 节点表单（live 语义：查看待办时读最新）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub form: Option<FormConfig>,
    /// 抄送（live 语义：办结时读最新展开）。
    #[serde(default)]
    pub cc: Vec<CandidateRef>,
}

fn default_true() -> bool {
    true
}

impl Default for NodeApproval {
    fn default() -> Self {
        Self {
            inherit: true,
            mode: ApprovalMode::Single,
            objects: Vec::new(),
            assign_way: AssignWay::None,
            collection_var: None,
            element_var: None,
            completion_condition: None,
            empty_policy: EmptyPolicy::Incident,
            fallback_assignee: None,
            self_approval: SelfApproval::Normal,
            form: None,
            cc: Vec::new(),
        }
    }
}

/// 处理方式四态（§2.5）。运行态折叠为零 DDL：Single→无 MI 域；Any→并行 + 缺省条件注入；
/// ParallelCountersign→并行；SequentialCountersign→顺序。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ApprovalMode {
    /// 单签：无 MI 域，单任务，办结即过。
    #[default]
    Single,
    /// 或签：**并发派发**，一人通过即整体通过（缺省条件 `nrOfCompletedInstances >= 1`）。
    Any,
    /// 并行会签：齐头并进，全员完成（或显式条件命中）收口。
    ParallelCountersign,
    /// 串行会签：逐个办理（顺序 MI，懒展开）。
    SequentialCountersign,
}

/// 人员指定方式（D2：P0 仅 None，schema 预留，保存校验拦截其余值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum AssignWay {
    /// 不指定（缺省）：办理人完全由 objects / collection_var 决定。
    #[default]
    None,
    /// 由制单节点指定（P1，本批保存校验拒绝）。
    ByInitiatorNode,
    /// 由上级节点指定（P1，本批保存校验拒绝）。
    ByPreviousNode,
}

/// 空审批人策略（R2 修复：解析不出人 → 可见可处置，不静默走错）。
/// 域级（MI 展开前人集/集合为空）与元素级（元素插值解析 0 人）双粒度消费。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum EmptyPolicy {
    /// 落 Incident（缺省）：令牌停故障态 + 台账，运维可见，改配置/组织数据后 retry 恢复。
    #[default]
    Incident,
    /// 自动通过：建 system 已办结任务留痕，流程继续。
    AutoPass,
    /// 转指定人：直派 fallback_assignee；兜底为空/无效 → 仍落 Incident。
    Assign,
}

/// 发起人自审策略（缺省 Normal——「审批人恰为发起人即自动通过」是防死循环特例，必须显式勾选）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SelfApproval {
    /// 照常审批（缺省）：发起人也在审批链里就正常审批。
    #[default]
    Normal,
    /// 自动通过：仅 Single 通道且解析结果恰为发起人一人时生效。
    AutoPass,
}

/// 节点表单配置（原 BPMN formKey/formMode/formFields 内联字段的迁入地）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct FormConfig {
    /// 表单逻辑名（宿主页坐标注册表键）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub form_key: Option<String>,
    /// 表单模式：edit | readonly | approve（缺省 approve）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub form_mode: Option<String>,
    /// 本环节可写字段白名单。空 = 不限制。
    #[serde(default)]
    pub form_fields: Vec<String>,
}

/// 继承解析结果：节点配置 + 它来自哪个组织（coverage 高亮 / 留痕用）。
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedNodeApproval {
    /// 节点 bpmn_id。
    pub node_bpmn_id: String,
    /// 最终生效配置来自的组织（含自身命中的情况）。
    pub resolved_from_org: String,
    /// 生效的节点配置。
    pub approval: NodeApproval,
}

/// 组织来源（D7 留痕）：生效组织是怎么来的。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OrgSource {
    /// 发起参数显式传入（含子流程继承父实例）。
    Param,
    /// 回退发起人主属组织（首个 position 归属组织）。
    Primary,
}

impl OrgSource {
    /// 稳定文本（落实例内部变量 `__orgSource` 与意见 JSON）。
    pub fn as_str(&self) -> &'static str {
        match self {
            OrgSource::Param => "param",
            OrgSource::Primary => "primary",
        }
    }
}

/// 组织图能力（P0 最小面）：审批定义继承解析与发起人主属回退所需。
///
/// Pg 实现落 cmx-flow-app（直连 iam_db，双表名按 identity_mode 切换；祖先链 TTL 缓存
/// 在实现内），测试内存实现落 cmx-flow-engine::testing。引擎只依赖本 trait，不触碰 IAM。
#[async_trait]
pub trait OrgGraph: Send + Sync {
    /// 组织祖先链：**含自身**、由近及远。组织不存在 = Ok(vec![])（向上解析自然 NotFound）。
    async fn ancestors(&self, org_id: &str) -> core::result::Result<Vec<String>, String>;

    /// 组织是否存在（保存校验防「隐形配置」）。
    async fn org_exists(&self, org_id: &str) -> core::result::Result<bool, String>;

    /// 用户主属组织 = 首个 position 归属组织。无岗位归属 → None。
    async fn user_primary_org(&self, user_id: &str)
        -> core::result::Result<Option<String>, String>;
}

/// 审批定义运行时解析契约（引擎唯一依赖面）。
///
/// D1 回退链与继承算法都封装在实现内；引擎不读配置、不持 OrgGraph。
#[async_trait]
pub trait ApprovalResolver: Send + Sync {
    /// D1 生效组织链：param → 发起人主属（两级；**无默认组织兜底**——发起流程必须
    /// 显式设置组织，见 D6/M2M 口径）。
    ///
    /// Err = 两级皆缺（发起闸直接报错，要求显式传 orgId）。返回 (生效组织, 来源)。
    async fn effective_org(
        &self,
        param_org: Option<&str>,
        initiator: Option<&str>,
    ) -> core::result::Result<(String, OrgSource), String>;

    /// 继承解析单节点（提交闸与任务创建共用）。
    ///
    /// Ok(None) = 沿祖先链到根都未命中（提交闸场景 → 发起报错；任务创建场景 → Incident）。
    async fn resolve_node(
        &self,
        def_key: &str,
        node_bpmn_id: &str,
        org_id: &str,
    ) -> core::result::Result<Option<ResolvedNodeApproval>, String>;

    /// 批量装载（列表场景：待办/已办/抄送分页按页内 distinct(def_key, org_id) 逐对取后内存分配）。
    /// `req` 每项 = (node_bpmn_id, org_id)，返回顺序与输入一致。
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

/// 组织继承解析算法（§2.2，提交闸与任务创建共用的纯函数核）。
///
/// 输入祖先链（含自身、由近及远），逐级查内容表：节点存在且 `inherit=false` → 命中；
/// 否则继续向上。链尽仍无 → None。深度上限 32 防环（祖先链实现方也应自防，双保险）。
pub fn resolve_by_ancestry(
    node_bpmn_id: &str,
    ancestors_near_to_far: &[String],
    lookup: &dyn Fn(&str) -> Option<ApprovalDefContent>,
) -> Option<ResolvedNodeApproval> {
    for (i, org) in ancestors_near_to_far.iter().enumerate() {
        if i >= 32 {
            break; // 深度上限 32，防环。
        }
        if let Some(content) = lookup(org)
            && let Some(cfg) = content.nodes.get(node_bpmn_id)
            && !cfg.inherit
        {
            return Some(ResolvedNodeApproval {
                node_bpmn_id: node_bpmn_id.to_string(),
                resolved_from_org: org.clone(),
                approval: cfg.clone(),
            });
        }
    }
    None
}

impl ApprovalDefContent {
    /// 保存校验（结构族）：返回违规清单（空 = 可保存）。存在性校验（org/引用）在 app 层做。
    pub fn validate(&self) -> Vec<String> {
        let mut v = Vec::new();
        for (node, cfg) in &self.nodes {
            let at = |msg: String| format!("节点 {node}: {msg}");
            // D2：人员指定方式 P0 仅 none（枚举反序列化已拦未知值，防御性再拦一遍）。
            if cfg.assign_way != AssignWay::None {
                v.push(at("人员指定方式 P0 仅支持「不指定」".into()));
            }
            // 双通道组合语义（§2.5）：collection_var 空 → objects 必填；
            // collection_var 有值 → objects 可空（元素直派）或含插值模板。
            let has_objects = !cfg.objects.is_empty();
            match &cfg.collection_var {
                None if !has_objects => {
                    v.push(at("未配置办理人规则（objects）或元素集合变量（collectionVar）".into()));
                }
                Some(var) if var.trim().is_empty() => {
                    v.push(at("collectionVar 不能为空串".into()));
                }
                _ => {}
            }
            // mode 与明细字段匹配：Single 不得带元素驱动字段与完成条件。
            if cfg.mode == ApprovalMode::Single {
                if cfg.collection_var.is_some() {
                    v.push(at("单签（Single）不得配置 collectionVar（会签/或签专用）".into()));
                }
                if cfg.completion_condition.is_some() {
                    v.push(at("单签（Single）不得配置完成条件（completionCondition）".into()));
                }
            }
            // 空策略 Assign 必须给兜底人。
            if cfg.empty_policy == EmptyPolicy::Assign
                && cfg.fallback_assignee.as_deref().map(str::trim).unwrap_or("").is_empty()
            {
                v.push(at("空审批人策略为「转指定人」时必须配置兜底办理人".into()));
            }
        }
        v
    }

    /// 保存软警告（不拦截）：objects 含 Initiator 且 self_approval=auto_pass ——
    /// 「发起人确认」类节点极易误勾，提示确认。
    pub fn warnings(&self) -> Vec<String> {
        let mut w = Vec::new();
        for (node, cfg) in &self.nodes {
            if cfg.self_approval == SelfApproval::AutoPass
                && cfg.objects.iter().any(|o| o.kind == crate::ir::CandidateKind::Initiator)
            {
                w.push(format!(
                    "节点 {node}: 审批对象含「发起人」且勾选了自动通过——该节点将整体自动跳过，请确认是否预期"
                ));
            }
        }
        w
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::CandidateKind;

    #[test]
    fn serde_defaults_roundtrip() {
        // 全字段省略 → 缺省值（inherit=true / Single / Incident / Normal）。
        let cfg: NodeApproval = serde_json::from_str("{}").unwrap();
        assert!(cfg.inherit);
        assert_eq!(cfg.mode, ApprovalMode::Single);
        assert_eq!(cfg.empty_policy, EmptyPolicy::Incident);
        assert_eq!(cfg.self_approval, SelfApproval::Normal);
        assert_eq!(cfg.assign_way, AssignWay::None);
        // 序列化稳定（camelCase wire 契约）。
        let j = serde_json::to_string(&cfg).unwrap();
        assert!(j.contains("\"inherit\":true"));
        assert!(j.contains("\"mode\":\"SINGLE\""));
    }

    #[test]
    fn serde_unknown_assign_way_rejected() {
        // D2：非 none 的指定方式可反序列化（schema 预留），但保存校验必须拦截。
        let cfg: NodeApproval =
            serde_json::from_str(r#"{"assignWay":"BY_INITIATOR_NODE"}"#).unwrap();
        assert_eq!(cfg.assign_way, AssignWay::ByInitiatorNode);
        let mut content = ApprovalDefContent::default();
        content.nodes.insert("n1".into(), cfg);
        assert!(
            content.validate().iter().any(|v| v.contains("不指定")),
            "P0 保存校验应拒绝非 none 的指定方式"
        );
    }

    #[test]
    fn validate_rules() {
        let mut content = ApprovalDefContent::default();
        // 空 objects 且无 collection_var → 违规。
        content.nodes.insert("n1".into(), NodeApproval::default());
        assert!(!content.validate().is_empty());
        // 补 objects → 通过。
        content.nodes.get_mut("n1").unwrap().objects =
            vec![CandidateRef { kind: CandidateKind::User, value: "u1".into() }];
        assert!(content.validate().is_empty());
        // Single + collection_var → 违规。
        content.nodes.get_mut("n1").unwrap().collection_var = Some("list".into());
        assert!(content.validate().iter().any(|v| v.contains("collectionVar")));
        // Assign 无兜底人 → 违规。
        content.nodes.insert(
            "n2".into(),
            NodeApproval {
                objects: vec![CandidateRef { kind: CandidateKind::Role, value: "mgr".into() }],
                empty_policy: EmptyPolicy::Assign,
                ..NodeApproval::default()
            },
        );
        assert!(content.validate().iter().any(|v| v.contains("兜底")));
    }

    #[test]
    fn initiator_autopass_warning() {
        let mut content = ApprovalDefContent::default();
        content.nodes.insert(
            "confirm".into(),
            NodeApproval {
                objects: vec![CandidateRef { kind: CandidateKind::Initiator, value: String::new() }],
                self_approval: SelfApproval::AutoPass,
                ..NodeApproval::default()
            },
        );
        assert_eq!(content.warnings().len(), 1);
    }

    #[test]
    fn resolve_by_ancestry_hits_first_local() {
        let mk = |inherit: bool| NodeApproval { inherit, ..NodeApproval::default() };
        let mut parent = ApprovalDefContent::default();
        parent.nodes.insert("n1".into(), mk(false));
        let mut child = ApprovalDefContent::default();
        child.nodes.insert("n1".into(), mk(true)); // 显式继承上级
        let chain = vec!["child".to_string(), "parent".to_string()];
        let hit = resolve_by_ancestry("n1", &chain, &|org| {
            match org {
                "child" => Some(child.clone()),
                "parent" => Some(parent.clone()),
                _ => None,
            }
        })
        .expect("应命中上级");
        assert_eq!(hit.resolved_from_org, "parent");
        // 链尽未命中 → None。
        assert!(resolve_by_ancestry("n1", &["orphan".to_string()], &|_| None).is_none());
    }
}
