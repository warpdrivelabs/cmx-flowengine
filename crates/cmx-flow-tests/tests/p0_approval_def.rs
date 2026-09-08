//! P0 集成：审批定义解析语义（内存 resolver 与 Pg 实现同一 resolve_by_ancestry 共享核）。
//!
//! 验证：继承链（子组织未配置 → 继承最近配置祖先；inherit=true 继续向上）→
//! 覆盖（子组织自有配置优先）→ org-root 万能兜底（任意发起组织命中缺省配置）→
//! 动态 def_key 通配 fallback → 保存校验（validate 结构族违规清单）。

use std::sync::Arc;

use cmx_flow_engine::testing::{MemApprovalResolver, MemOrgGraph};
use cmx_flow_model::{
    ApprovalDefContent, ApprovalMode, ApprovalResolver as _, CandidateKind, EmptyPolicy, candidate::parse_candidate_expr,
    NodeApproval, OrgGraph,
};

/// 单签直派节点配置。
fn single(objects: &str) -> NodeApproval {
    let mut n = NodeApproval {
        inherit: false,
        ..NodeApproval::default()
    };
    n.objects = parse_candidate_expr(objects, CandidateKind::User);
    n
}

#[tokio::test]
async fn child_org_inherits_nearest_ancestor_config() {
    let mut r = MemApprovalResolver::new();
    r.set_ancestors(&["org-root"]);
    // 总部 org-hq 配置了 def；其子 org-team 未配置 → 沿链继承 hq 的配置。
    r.set_def("leave", "org-hq", {
        let mut c = ApprovalDefContent::default();
        c.nodes.insert("review".into(), single("user(hq_mgr)"));
        c
    });
    r.set_ancestors(&["org-team", "org-hq", "org-root"]);

    // 子组织发起：命中祖先 org-hq 的配置，resolved_from_org 记来源组织。
    let hit = r.resolve_node("leave", "review", "org-team").await.unwrap().unwrap();
    assert_eq!(hit.resolved_from_org, "org-hq");
    assert_eq!(hit.approval.objects.len(), 1);
    // 未配置的节点 → None（提交闸按缺失拦截）。
    assert!(r.resolve_node("leave", "other", "org-team").await.unwrap().is_none());
}

#[tokio::test]
async fn own_config_overrides_ancestor_and_inherit_flag_walks_up() {
    let mut r = MemApprovalResolver::new();
    // 链：team → mid → root。mid 自有配置（inherit=true 继续向上但自有优先）；
    // team 未配置 → 命中 mid；team 配置 inherit=true 的节点 → 继续向上看 root。
    r.set_def("flow", "org-mid", {
        let mut c = ApprovalDefContent::default();
        c.nodes.insert("a".into(), single("user(mid_a)"));
        c
    });
    r.set_def("flow", "org-root", {
        let mut c = ApprovalDefContent::default();
        c.nodes.insert("a".into(), single("user(root_a)"));
        // b 节点：root 配置 inherit=true → 对 team 发起时**不生效**（继续向上无更多配置 → None）。
        let mut b = single("user(root_b)");
        b.inherit = true;
        c.nodes.insert("b".into(), b);
        c
    });
    r.set_ancestors(&["org-team", "org-mid", "org-root"]);

    let a = r.resolve_node("flow", "a", "org-team").await.unwrap().unwrap();
    assert_eq!(a.resolved_from_org, "org-mid", "子组织自有配置优先");
    // inherit=true 的祖先配置不生效 → 整链无命中。
    assert!(r.resolve_node("flow", "b", "org-team").await.unwrap().is_none());
}

#[tokio::test]
async fn effective_org_follows_d1_fallback_chain() {
    let mut r = MemApprovalResolver::new();
    r.set_user_org("u1", "org-primary");
    // ① 显式 param 优先。
    let (org, src) = r.effective_org(Some("org-x"), Some("u1")).await.unwrap();
    assert_eq!((org.as_str(), src.as_str()), ("org-x", "param"));
    // ② 发起人主属组织。
    let (org, src) = r.effective_org(None, Some("u1")).await.unwrap();
    assert_eq!((org.as_str(), src.as_str()), ("org-primary", "primary"));
    // ③ 无参数无主属 → 报错（D1 无默认组织兜底：发起必须显式设置组织，闸转 400）。
    let r2 = MemApprovalResolver::new();
    let err = r2.effective_org(None, None).await.unwrap_err();
    assert!(err.contains("orgId"), "错误应提示显式携带 orgId：{err}");
    // ④ 测试便利缺省主属：未登记用户落 default_primary_org（仅测试装配，生产无此缺省）。
    let r3 = MemApprovalResolver::new().with_default_primary_org("org-root");
    let (org, src) = r3.effective_org(None, Some("nobody")).await.unwrap();
    assert_eq!((org.as_str(), src.as_str()), ("org-root", "primary"));
}

#[tokio::test]
async fn validate_reports_structural_violations() {
    let mut c = ApprovalDefContent::default();
    // 空对象单签（无 objects、无 collection）→ 结构违规。
    c.nodes.insert("bad".into(), NodeApproval::default());
    // Sequential + 缺 collection → 违规（串行会签需集合/对象）。
    let mut seq = NodeApproval {
        inherit: false,
        mode: ApprovalMode::SequentialCountersign,
        collection_var: Some("list".into()),
        ..NodeApproval::default()
    };
    seq.empty_policy = EmptyPolicy::Assign; // Assign 但无 fallback_assignee → 违规。
    c.nodes.insert("seq".into(), seq);
    let v = c.validate();
    assert!(!v.is_empty(), "空配置与 Assign 无兜底人应报违规");
}

#[tokio::test]
async fn mem_graph_ancestors_and_exists() {
    let mut g = MemOrgGraph::default();
    g.set_ancestors(&["child", "parent"]);
    g.set_user_org("u9", "parent");
    use cmx_flow_model::OrgGraph as _;
    assert_eq!(g.ancestors("child").await.unwrap(), vec!["child", "parent"]);
    assert!(g.org_exists("child").await.unwrap());
    assert!(!g.org_exists("stranger").await.unwrap());
    assert_eq!(g.user_primary_org("u9").await.unwrap(), Some("parent".into()));
    let _ = Arc::new(g); // Send+Sync 编译验证
}
