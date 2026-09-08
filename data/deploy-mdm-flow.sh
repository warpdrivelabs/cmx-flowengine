#!/usr/bin/env bash
#
# MDM 主数据审批流程部署脚本（M7）——幂等，可重复执行。
#
# 步骤：
#   0) 自检：表单绑定已注册则提示（--force 重跑）
#   1) 自检：mdm_approver 角色成员 > 0（候选在 start 时物化，无成员 = 任务对所有人不可见）
#   2) POST /definitions/draft（key 由 BPMN <process id> 派生，body 无 key 字段）
#   3) POST /definitions/validate：断言编译 key 与两个防退化属性
#   4) POST /definitions/publish（key 进 body，热装载）
#   5) POST /forms/save：注册表单绑定（nativeView 留空 → 待办中心回退 content 视图）
#   6) POST /approval-defs/save：写入默认组织审批定义（apply=[发起人] 真审批；
#      review=[mdm_approver 角色]），并断言 /approval-defs/detail 可读回（P0 提交闸要求
#      每个审批节点都有生效配置，否则发起被拦截）。
#   发起侧（D6）：发起参数建议显式带 orgId（回退链 param → 发起人主属 → [flow].default_org_id）；
#   系统键（M2M）发起必须显式 orgId。
#
# 用法：
#   ./deploy-mdm-flow.sh            # 经门户 :8080（反代/内嵌双模式透明）
#   ./deploy-mdm-flow.sh --force    # 忽略已部署提示强制重跑
#
# 前置：门户已启动（默认 http://127.0.0.1:8080）；流程引擎可用（内嵌或反代均可）。
set -euo pipefail
cd "$(dirname "$0")"

PORTAL="${PORTAL_BASE:-http://127.0.0.1:8080}"
API_KEY="${X_API_KEY:-cmx_sk_dev_A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6}"
BPMN_FILE="definitions/mdm_cr_approval.bpmn"
DEF_KEY="mdm_cr_approval"
FORM_KEY="mdm.cr.review"
# 审批定义写入的组织（P0 组织维度）：缺省 org-root（开发环境根组织）；测试库按实际组织树传
# APPROVAL_ORG_ID 覆盖（如 org-e2e-root）。
APPROVAL_ORG_ID="${APPROVAL_ORG_ID:-org-root}"

AUTH=(-H "X-API-Key: ${API_KEY}" -H "Content-Type: application/json")

echo "== MDM 审批流程部署（${PORTAL}）=="

# 0) 已部署自检（技术债016 收敛后全部 POST+body：/forms/detail，key 进 body）
EXISTING=$(curl -s "${AUTH[@]}" -X POST "${PORTAL}/api/flow/forms/detail" -d "{\"formKey\":\"${FORM_KEY}\"}")
if echo "${EXISTING}" | grep -q '"code":0' && ! echo "${EXISTING}" | grep -q '"data":null'; then
  if [[ "${1:-}" != "--force" ]]; then
    echo "表单绑定 ${FORM_KEY} 已注册（${EXISTING}）。如需重跑：$0 --force"
    exit 0
  fi
  echo "--force：继续重新部署…"
fi

# 1) 角色成员自检（候选 start 时物化——无成员则任务无人可见，必须先补角色分配）
echo "== 步骤1：检查 mdm_approver 角色成员（经 startable 校验流程可用性）=="
if ! curl -s "${AUTH[@]}" -X POST "${PORTAL}/api/flow/startable" -d '{}' | grep -q "${DEF_KEY}"; then
  echo "提示：${DEF_KEY} 尚未发布（首次部署正常）；若为重跑失败，请先给 mdm_approver 角色分配成员"
fi
echo "（角色成员请经 IAM 管理界面核对：cmx_role.code='mdm_approver' 的用户数须 > 0）"

# 2) 草稿（key 由 BPMN process id 派生）
echo "== 步骤2：保存流程定义草稿 =="
BPMN_JSON=$(python3 -c "
import json,sys
xml = open('${BPMN_FILE}', encoding='utf-8').read()
print(json.dumps({ 'name': '主数据变更审批', 'module': 'mdm', 'bpmnXml': xml }, ensure_ascii=False))
")
curl -s "${AUTH[@]}" -X POST "${PORTAL}/api/flow/definitions/draft" -d "${BPMN_JSON}" | head -c 400; echo

# 3) 校验（编译 key + 防退化属性断言）
echo "== 步骤3：校验 BPMN =="
VALIDATE=$(curl -s "${AUTH[@]}" -X POST "${PORTAL}/api/flow/definitions/validate" \
  -d "$(python3 -c "
import json
xml = open('${BPMN_FILE}', encoding='utf-8').read()
print(json.dumps({ 'bpmnXml': xml }, ensure_ascii=False))
")")
echo "${VALIDATE}" | head -c 400; echo
echo "${VALIDATE}" | grep -q "\"code\":0" || { echo "校验失败，中止"; exit 1; }
# 防退化断言：lenient 取回策略（缺失则四眼防线退化，见 BPMN 头注释）；
grep -q 'cmx:withdrawPolicy="lenient"' "${BPMN_FILE}" || { echo "BPMN 缺少 cmx:withdrawPolicy=\"lenient\"（防退化断言失败）"; exit 1; }
if grep -qE 'flowable:(assignee|candidateUsers|candidateGroups)=|cmx:(candidates|approval)=' "${BPMN_FILE}"; then
  echo "BPMN 仍含审批属性（P0 契约：节点零审批属性，审批对象一律走审批定义）"; exit 1
fi

# 4) 发布（key 进 body；热装载，立即生效）
echo "== 步骤4：发布 ${DEF_KEY} =="
curl -s "${AUTH[@]}" -X POST "${PORTAL}/api/flow/definitions/publish" \
  -d "{ \"key\": \"${DEF_KEY}\", \"note\": \"MDM M7 首版部署\" }" | head -c 400; echo

# 5) 表单绑定（nativeView 留空 → content 视图；console='none' → 待办中心不挂平台审批
#    控制台、全屏打开 cr-form——M7.1 决议：审批动作全收口 MDM 业务端点）。
#    apply/review 两节点共用。
echo "== 步骤5：注册表单绑定 ${FORM_KEY} =="
curl -s "${AUTH[@]}" -X POST "${PORTAL}/api/flow/forms/save" -d "$(cat <<'EOF'
{
  "formKey": "mdm.cr.review",
  "kind": "native",
  "nativePage": "portal.mdm.cr-form",
  "bizTable": "cv_mdm_apply",
  "domain": "basic",
  "application": "dataplatform",
  "module": "mdm",
  "pkField": "id",
  "title": "主数据变更审批",
  "console": "none"
}
EOF
)" | head -c 400; echo

# 6) 审批定义（P0 组织维度抽离）：默认组织写入两节点审批对象 + 断言可读回。
echo "== 步骤6：写入审批定义（组织 ${APPROVAL_ORG_ID}）=="
curl -s "${AUTH[@]}" -X POST "${PORTAL}/api/flow/approval-defs/save" -d "$(python3 -c "
import json
print(json.dumps({
  'defKey': '${DEF_KEY}',
  'orgId': '${APPROVAL_ORG_ID}',
  'note': 'deploy 脚本默认组织配置（apply=发起人真审批；review=mdm_approver 角色）',
  'content': {'nodes': {
    'apply': {
      'inherit': False, 'mode': 'SINGLE', 'assignWay': 'NONE',
      'objects': [{'kind': 'INITIATOR', 'value': ''}],
      'emptyPolicy': 'INCIDENT', 'selfApproval': 'NORMAL',
      'form': {'formKey': 'mdm.cr.review', 'formMode': 'edit', 'formFields': []},
      'cc': []
    },
    'review': {
      'inherit': False, 'mode': 'SINGLE', 'assignWay': 'NONE',
      'objects': [{'kind': 'ROLE', 'value': 'mdm_approver'}],
      'emptyPolicy': 'INCIDENT', 'selfApproval': 'NORMAL',
      'form': {'formKey': 'mdm.cr.review', 'formMode': 'approve', 'formFields': []},
      'cc': []
    }
  }}
}, ensure_ascii=False))
")" | head -c 400; echo
DETAIL=$(curl -s "${AUTH[@]}" -X POST "${PORTAL}/api/flow/approval-defs/detail" -d "{\"defKey\":\"${DEF_KEY}\",\"orgId\":\"${APPROVAL_ORG_ID}\"}")
echo "${DETAIL}" | grep -q '"code":0' || { echo "审批定义写入失败（detail 读回非 0），中止"; exit 1; }
echo "${DETAIL}" | grep -q 'INITIATOR' || { echo "审批定义断言失败（apply 节点对象缺失），中止"; exit 1; }
echo "${DETAIL}" | grep -q 'mdm_approver' || { echo "审批定义断言失败（review 节点对象缺失），中止"; exit 1; }

echo "== 完成 =="
echo "验收：${PORTAL}/api/flow/startable（orgId=${APPROVAL_ORG_ID}）两节点应 ok；新建 CR 提交（发起参数带 orgId）后待办中心应出现 review 任务。"
