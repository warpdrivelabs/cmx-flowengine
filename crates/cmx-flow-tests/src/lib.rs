//! cmx-flow-tests 共享夹具：BPMN 资源 + P0 审批定义内存装配。
//!
//! P0（审批定义抽离）后：BPMN 节点零审批属性，办理人/处理方式全部来自「审批定义」。
//! 存量测试经 [`install_approval`] 按清单（scripts/strip_bpmn_approval.py 生成）把原
//! 遗留属性**直译**为内存审批定义——语义等价改造，断言（assignee 等）保持不变。

/// M1 样例流程（请款审批）。
pub const LEAVE_REQUEST_BPMN: &str = include_str!("../resources/leave_request.bpmn20.xml");

use std::sync::Arc;

use cmx_flow_engine::{
    Engine, RuntimeStore,
    testing::{MemApprovalResolver, MemAssigneeResolver},
};
use cmx_flow_model::candidate::parse_candidate_expr;
use cmx_flow_model::{ApprovalDefContent, ApprovalMode, CandidateKind, NodeApproval, EmptyPolicy, SelfApproval};

/// 一个审批节点的装配规格（脚本生成的直译清单条目）。
#[derive(Clone, Debug)]
pub struct ApprovalSpec {
    /// 节点 bpmn_id。
    pub node: &'static str,
    /// 审批对象表达式（原 candidates/candidateUsers/assignee 直译；空 = 元素直派通道）。
    pub objects: &'static str,
    /// 处理方式：single | any | parallel | sequential。
    pub mode: &'static str,
    /// 元素驱动集合变量（空 = objects 驱动）。
    pub collection_var: &'static str,
    /// 元素变量名。
    pub element_var: &'static str,
    /// 完成条件表达式（空 = 缺省：Any 注入首成，其余自然完成）。
    pub completion: &'static str,
    /// 抄送表达式（空 = 无；原 BPMN cc 属性直译）。
    pub cc: &'static str,
    /// 空解析策略（空 = 缺省 incident；"auto_pass" = AutoPass）。
    pub empty_policy: &'static str,
    /// 发起人自审（空 = 缺省 normal；"auto_pass" = AutoPass，仅 Single 通道消费）。
    pub self_approval: &'static str,
}

impl ApprovalSpec {
    /// 基础规格（单签 + 对象表达式）。`.mi(...)` 叠加会签/或签字段。
    pub const fn spec(node: &'static str, objects: &'static str) -> Self {
        Self {
            node,
            objects,
            mode: "single",
            collection_var: "",
            element_var: "",
            completion: "",
            cc: "",
            empty_policy: "",
            self_approval: "",
        }
    }

    /// 叠加抄送表达式（脚本生成形态：原 cc 属性直译）。
    #[must_use]
    pub const fn cc(mut self, expr: &'static str) -> Self {
        self.cc = expr;
        self
    }

    /// 空解析跳过（empty_policy=auto_pass）：空集合/0 人解析 → 域跳过直达完成。
    #[must_use]
    pub const fn auto_pass(mut self) -> Self {
        self.empty_policy = "auto_pass";
        self
    }

    /// 发起人自审自动通过（self_approval=auto_pass，仅 Single 通道消费）。
    #[must_use]
    pub const fn self_approval_auto(mut self) -> Self {
        self.self_approval = "auto_pass";
        self
    }

    /// 叠加 MI 字段（脚本生成形态）：mode/集合/元素变量/完成条件。
    #[must_use]
    pub const fn mi(
        mut self,
        mode: &'static str,
        collection_var: &'static str,
        element_var: &'static str,
        completion: &'static str,
    ) -> Self {
        self.mode = mode;
        self.collection_var = collection_var;
        self.element_var = element_var;
        self.completion = completion;
        self
    }
}

/// 把直译清单装配为内存审批定义并注入引擎（默认全节点装配——提交闸放行）。
///
/// `defs`：该引擎涉及的 (def_key, specs) 列表（**一次调用装配全部**——本函数整体
/// 替换引擎的 approval_resolver，重复调用会覆盖前次注册）。
/// 组织口径：固定祖先链 `["org-root"]`（含自身）+ 未登记主属用户缺省主属 `org-root`——
/// 测试发起不带 org 时 D1 链落主属命中（生产无此缺省，须显式传 orgId）。
/// 专门测闸/继承的用例自行另装 resolver。
pub fn install_approval<S: RuntimeStore>(
    engine: &mut Engine<S>,
    defs: &[(&str, &[ApprovalSpec])],
) {
    let mut resolver = MemApprovalResolver::new();
    resolver.set_default_primary_org("org-root");
    resolver.set_ancestors(&["org-root"]);
    fill_defs(&mut resolver, defs);
    engine.set_approval_resolver(Arc::new(resolver));
    // 审批对象表达式求值器：user(x) 直派、关系型查表缺省空（旧裸任务行为等价）。
    engine.set_resolver(Arc::new(MemAssigneeResolver::default()));
}

/// 把 (def_key, specs) 直译清单装配进 resolver（org 固定 org-root；install_approval 与
/// mixed 变体共用）。
fn fill_defs(resolver: &mut MemApprovalResolver, defs: &[(&str, &[ApprovalSpec])]) {
    for (def_key, specs) in defs {
        let mut content = ApprovalDefContent::default();
        for s in specs.iter() {
            let mut n = NodeApproval {
                inherit: false,
                ..NodeApproval::default()
            };
            n.mode = match s.mode {
                "any" => ApprovalMode::Any,
                "parallel" => ApprovalMode::ParallelCountersign,
                "sequential" => ApprovalMode::SequentialCountersign,
                _ => ApprovalMode::Single,
            };
            if !s.objects.is_empty() {
                n.objects = parse_candidate_expr(s.objects, CandidateKind::User);
            }
            if !s.collection_var.is_empty() {
                n.collection_var = Some(s.collection_var.to_string());
            }
            if !s.element_var.is_empty() {
                n.element_var = Some(s.element_var.to_string());
            }
            if !s.completion.is_empty() {
                n.completion_condition = Some(s.completion.to_string());
            }
            if !s.cc.is_empty() {
                n.cc = parse_candidate_expr(s.cc, CandidateKind::User);
            }
            if s.empty_policy == "auto_pass" {
                n.empty_policy = EmptyPolicy::AutoPass;
            }
            if s.self_approval == "auto_pass" {
                n.self_approval = SelfApproval::AutoPass;
            }
            if n.mode != ApprovalMode::Single && n.collection_var.is_none() && n.objects.is_empty() {
                // MI 域 objects/集合双空 → 域级 Incident；防御性改 AutoPass 避免直译清单意外踩中。
                n.empty_policy = EmptyPolicy::AutoPass;
            }
            if n.mode == ApprovalMode::Single && n.collection_var.is_none() && n.objects.is_empty() {
                // 旧引擎零属性 userTask = 建无 assignee 裸任务（complete 不校验人）。直译为
                // 占位用户直派，保持「任务建出、可办结」行为等价（脚本对裸节点生成空 objects）。
                n.objects = parse_candidate_expr("user(__legacy_open)", CandidateKind::User);
            }
            content.nodes.insert(s.node.to_string(), n);
        }
        resolver.set_def(def_key, "org-root", content);
    }
}

/// 组合装配：静态 def 清单 + 动态 def_key 通配 fallback 节点（同文件混用两种场景，
/// 如「静态主流程 def + 模板构造的动态子流程 def」）。
/// `fallback`：(节点 bpmn_id, 审批对象表达式)——任意 def_key 查无命中时按此解析。
pub fn install_approval_mixed<S: RuntimeStore>(
    engine: &mut Engine<S>,
    defs: &[(&str, &[ApprovalSpec])],
    fallback: &[(&str, &str)],
) {
    let mut resolver = MemApprovalResolver::new();
    resolver.set_default_primary_org("org-root");
    resolver.set_ancestors(&["org-root"]);
    fill_defs(&mut resolver, defs);
    for (node, objects) in fallback {
        let mut n = NodeApproval {
            inherit: false,
            ..NodeApproval::default()
        };
        if objects.is_empty() {
            n.objects = parse_candidate_expr("user(__legacy_open)", CandidateKind::User);
        } else {
            n.objects = parse_candidate_expr(objects, CandidateKind::User);
        }
        resolver.set_fallback_node(node, n);
    }
    engine.set_approval_resolver(Arc::new(resolver));
    engine.set_resolver(Arc::new(MemAssigneeResolver::default()));
}

/// 共享样例（leave_request）的直译清单：review→manager、director→director。
pub const LEAVE_REQUEST_SPECS: &[ApprovalSpec] = &[
    ApprovalSpec::spec("review", "user(manager)"),
    ApprovalSpec::spec("director", "user(director)"),
];

/// 动态 def_key 场景装配（模板 BPMN / 运行时拼 key，静态清单无法枚举 def_key）：
/// 对给定节点注册**通配 fallback**——任意 def_key 链上查无命中时按占位用户
/// `user(__legacy_open)` 直派（旧裸任务行为等价：任务建出、complete 不校验人）。
/// 专测版本 pin / 迁移 / 注册表语义、审批派发非关注点的文件用。
pub fn install_dynamic_approval<S: RuntimeStore>(engine: &mut Engine<S>, nodes: &[&str]) {
    let mut resolver = MemApprovalResolver::new();
    resolver.set_default_primary_org("org-root");
    resolver.set_ancestors(&["org-root"]);
    for node in nodes {
        let mut n = NodeApproval {
            inherit: false,
            ..NodeApproval::default()
        };
        n.objects = parse_candidate_expr("user(__legacy_open)", CandidateKind::User);
        resolver.set_fallback_node(node, n);
    }
    engine.set_approval_resolver(Arc::new(resolver));
    engine.set_resolver(Arc::new(MemAssigneeResolver::default()));
}

/// 共享样例的现成装配（一键注入：`install_approval(&mut e, LEAVE_REQUEST_DEFS)`）。
pub const LEAVE_REQUEST_DEFS: &[(&str, &[ApprovalSpec])] = &[("leave_request", LEAVE_REQUEST_SPECS)];

/// 自由函数别名（脚本生成代码形态：`cmx_flow_tests::spec(node, objects).mi(...)`）。
pub const fn spec(node: &'static str, objects: &'static str) -> ApprovalSpec {
    ApprovalSpec::spec(node, objects)
}

#[cfg(test)]
mod p0_fixture_tests {
    use super::*;
    use cmx_flow_model::ApprovalResolver as _;

    /// 直译装配 → resolve_node 应命中（多 def 一次装配不互相覆盖）。
    #[tokio::test]
    async fn install_then_resolve_hits() {
        let mut resolver = MemApprovalResolver::new();
        resolver.set_default_primary_org("org-root");
        resolver.set_ancestors(&["org-root"]);
        let mut content = ApprovalDefContent::default();
        content.nodes.insert(
            "submit".to_string(),
            NodeApproval {
                inherit: false,
                objects: parse_candidate_expr("user(u1)", CandidateKind::User),
                ..NodeApproval::default()
            },
        );
        resolver.set_def("race", "org-root", content);
        let mut content2 = ApprovalDefContent::default();
        content2.nodes.insert(
            "result_a".to_string(),
            NodeApproval {
                inherit: false,
                ..NodeApproval::default()
            },
        );
        resolver.set_def("dual_timer_race", "org-root", content2);

        // 夹具缺省主属（org-root）→ primary；生产无此缺省（须显式 orgId/主属）。
        let (org, src) = resolver.effective_org(None, Some("anyone")).await.unwrap();
        assert_eq!((org.as_str(), src.as_str()), ("org-root", "primary"));
        let hit = resolver.resolve_node("race", "submit", "org-root").await.unwrap();
        assert!(hit.is_some(), "应命中直译配置");
        let hit2 = resolver.resolve_node("dual_timer_race", "result_a", "org-root").await.unwrap();
        assert!(hit2.is_some(), "第二 def 不被覆盖");
    }
}
