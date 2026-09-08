# 04 · 组织机架 · 用户 · 角色 · 岗位对接

本篇讲**「谁能办这个任务」**：如何把审批人写成角色/岗位/组织/关系型，引擎怎么把它解析成具体用户，以及三种身份后端（内置 / 平台 PG / 外部 HTTP）如何对接。

## 4.1 核心理念：身份是可注入扩展点

引擎内核**不硬编码任何主数据**。userTask 上的审批人可以是静态用户 id，也可以是**候选人表达式**（`role(finance)`、`position(cfo)`、`orgLeader`、`initiator` …）。令牌到达任务时，引擎调用注入的 `AssigneeResolver` 把表达式解析成真实用户集。

```
userTask 候选人表达式 ──令牌到达──► AssigneeResolver.resolve() ──► [用户id...]
                                          │
              ┌───────────────────────────┼───────────────────────────┐
        LocalAssigneeResolver      PgIamAssigneeResolver        HttpAssigneeResolver
        （内置 fid_* 表）           （平台 cmx_* 表）             （外部 IAM HTTP）
```

解析结果：**0 人**→回退静态 assignee；**1 人**→直派；**≥2 人**→落候选池待认领（`claim`）。

> **⚠ P0 起（2026-09-07）候选人表达式不再写在 BPMN 节点上**——「节点零审批属性」是新契约，同样的表达式语义（七种 CandidateKind）迁移到**审批定义**的 `objects[].kind / value`（见 §4.10）。§4.2 的 XML 写法保留为历史语法参考；解析器与三种身份后端不变，只是调用点从编译期 BPMN 属性变为运行期审批定义配置。

## 4.2 候选人表达式语法

写在 userTask 属性上（前缀无关）：

```xml
<bpmn:userTask id="review" name="审批"
    flowable:candidateUsers="u1,u2"
    flowable:candidateGroups="finance,legal"
    cmx:candidates="position(cfo), org(d_fin), orgLeader"
    cmx:cc="role(dept_head)"/>
```

语法：逗号分隔的项，每项是 `kind(value)` 或裸 token。

### 七种候选人类型 CandidateKind

| 类型 | 写法 | 含义 | 解析成 |
|------|------|------|--------|
| User | `user(u1)` / `u(u1)` | 具体用户 id | 该 id 本身（不查库） |
| Role | `role(finance)` / `group(finance)` | 角色 code | 拥有该角色的所有用户 |
| Position | `position(cfo)` / `pos(cfo)` / `post(cfo)` | 岗位 code | 在该岗位上的所有用户 |
| Org | `org(d_fin)` / `dept(d_fin)` / `department(d_fin)` | 组织 id | 该组织**及其子树**的所有用户 |
| OrgLeader | `orgLeader(d_fin)` / `leader` / `deptLeader` | 组织领导 | 该组织的 `leader_user_id`；省略参数则取实例组织 |
| Initiator | `initiator` / `starter` | 流程发起人 | 发起人本人（值忽略） |
| InitiatorLeader | `initiatorLeader` / `starterLeader` | 发起人上级 | 发起人所属组织的领导 |

**前缀同义词**（大小写不敏感）：见上表第二列。未知前缀如 `foo(bar)` → 回退到调用点的默认类型，整串作为值。

**裸 token 规则**：

- 裸关系型关键字（`initiator` / `initiatorLeader` / `orgLeader`）→ 该类型 + **空值**（锚点来自运行期上下文）。
- 其它裸 token → 默认类型 + token 作为值。

**调用点默认类型**：

| 来源属性 | 默认 CandidateKind |
|----------|-------------------|
| `candidateUsers` | User |
| `candidateGroups` | Role |
| `candidates`（`cmx:`） | User |
| `cc`（`cmx:`） | User |

所以 `candidateGroups="finance,legal"` = 两条 Role；`candidateUsers="u1,u2"` = 两条 User；`cmx:candidates="cfo"` 裸 token = 一条 User(cfo)（要岗位得写 `position(cfo)`）。

### 关系型候选人（P0）

关系型解析依赖运行期上下文 `ResolveContext { initiator, org_id }`：

- `initiator` = 发起人 user id（引擎从实例变量 `initiator` 取）。
- `org_id` = 实例所属组织（发起时传的 `orgId`）。

例：

```xml
<!-- 发起人的直属上级审批 -->
<bpmn:userTask id="approve" name="上级审批" cmx:candidates="initiatorLeader"/>

<!-- 本实例组织的领导审批 -->
<bpmn:userTask id="dept" name="部门领导审批" cmx:candidates="orgLeader"/>

<!-- 指定组织 d_fin 的领导审批 -->
<bpmn:userTask id="fin" name="财务领导审批" cmx:candidates="orgLeader(d_fin)"/>
```

## 4.3 三种身份后端

`FLOW_IDENTITY_MODE` 环境变量决定用哪个（注意 `local` 是特殊值，其余走适配器）：

| 值 | 后端 | 数据源 | 何时用 |
|----|------|--------|--------|
| `local` | `LocalAssigneeResolver` | 内置 `fid_*` 表 | 独立部署、开箱即用、不想接外部 IAM |
| `pg`（默认） | `PgIamAssigneeResolver` | 平台 `cmx_*` 表 | 内嵌平台 / 回连平台库 |
| `http` | `HttpAssigneeResolver` | 外部 IAM HTTP 服务 | 独立部署、对接企业既有 IAM |
| `mock` | `MockAssigneeResolver` | 无（确定性假数据） | 测试 / demo |

> `local` 模式下额外开放身份管理 CRUD 端点 + 四区身份工作台；其余模式该 crate 不接入（零回归）。

## 4.4 内置身份模块（`fid_*` 表，local 模式）

独立部署、无外部 IAM 时用内置身份。6 张表，前缀 `fid_`（flow-identity，刻意不叫 `cmx_user` 以免冒充平台 IAM），无外键，`ensure_schema()` 幂等自建。

### 表结构

**`fid_org`** —— 组织树（`parent_id` + `path` 物化路径；`leader_user_id` 支撑关系型解析）

```sql
CREATE TABLE IF NOT EXISTS fid_org (
    id             VARCHAR(64)  PRIMARY KEY,
    code           VARCHAR(100) NOT NULL,
    name           VARCHAR(200) NOT NULL,
    parent_id      VARCHAR(64),
    path           VARCHAR(500),       -- 物化路径，如 /root/fin/ap；子树匹配靠前缀
    leader_user_id VARCHAR(64),        -- 组织领导，orgLeader/initiatorLeader 解析用
    sort_order     INTEGER      NOT NULL DEFAULT 0,
    archived       INTEGER      NOT NULL DEFAULT 0,
    created_at     TIMESTAMPTZ  NOT NULL DEFAULT now(),
    updated_at     TIMESTAMPTZ  NOT NULL DEFAULT now()
);
```

**`fid_role`** / **`fid_position`** —— 角色 / 岗位（结构相同）

```sql
CREATE TABLE IF NOT EXISTS fid_role (
    id VARCHAR(64) PRIMARY KEY, code VARCHAR(100) NOT NULL, name VARCHAR(200) NOT NULL,
    archived INTEGER NOT NULL DEFAULT 0,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(), updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
-- fid_position 同构
```

**`fid_user`** —— 用户（`org_id` 指向所属组织，一对一）

```sql
CREATE TABLE IF NOT EXISTS fid_user (
    id VARCHAR(64) PRIMARY KEY, username VARCHAR(100) NOT NULL, name VARCHAR(200),
    org_id VARCHAR(64),
    archived INTEGER NOT NULL DEFAULT 0,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(), updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
```

**`fid_user_role`** / **`fid_user_position`** —— 用户↔角色 / 用户↔岗位（多对多，复合主键）

```sql
CREATE TABLE IF NOT EXISTS fid_user_role (
    user_id VARCHAR(64) NOT NULL, role_id VARCHAR(64) NOT NULL, archived INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (user_id, role_id)
);
-- fid_user_position 同构（user_id, position_id）
```

> 组织是 1:N（用户经 `fid_user.org_id` 属于恰好一个组织，无 user_org 关联表）；角色/岗位是 M:N。

### 关系型解析逻辑（`LocalAssigneeResolver`）

| 候选人 | 解析 SQL 逻辑 |
|--------|--------------|
| `user(id)` | 直接返回 id，不查库 |
| `role(code)` | `fid_user_role ⋈ fid_role`（按 **code** 匹配，非 id），取 user_id |
| `position(code)` | `fid_user_position ⋈ fid_position`（按 code），取 user_id |
| `org(id)` | `fid_user.org_id ∈ 子树`（`fid_org.path LIKE root.path‖'%' OR id=root`），取 user_id |
| `orgLeader(id)` | `fid_org.leader_user_id`（id 非空且非''） |
| `orgLeader`（空值） | 取 `ctx.org_id` 的领导 |
| `initiator` | `ctx.initiator` |
| `initiatorLeader` | 发起人所属组织（`fid_user.org_id ⋈ fid_org`）的 `leader_user_id` |

组织无领导时返空（宽容语义，不报错）。

### 身份 CRUD API（local 模式）

`entity` ∈ `orgs | roles | positions | users`。

```bash
# 身份模式探测
curl http://127.0.0.1:8091/api/flow/v1/identity/mode
# → {code:0, data:{mode:"local", editable:true}}   external 模式 editable:false 只读

# 列组织
curl http://127.0.0.1:8091/api/flow/v1/identity/orgs
# → {code:0, data:{items:[{id,code,name,parentId,path,leaderUserId,sortOrder}]}}

# 建/改组织（upsert by id）
curl -X POST http://127.0.0.1:8091/api/flow/v1/identity/orgs \
  -H 'Content-Type: application/json' \
  -d '{"id":"fin","code":"FIN","name":"财务部","parentId":null,"leaderUserId":"u_leader","sortOrder":1}'
# → {code:0, data:{id:"fin"}}

# 建/改用户（org_id 指定所属组织）
curl -X POST http://127.0.0.1:8091/api/flow/v1/identity/users \
  -H 'Content-Type: application/json' \
  -d '{"id":"u_staff","username":"staff","name":"王职员","orgId":"fin"}'

# 给用户设角色（全量覆盖）
curl -X POST http://127.0.0.1:8091/api/flow/v1/identity/users/u_staff/roles \
  -H 'Content-Type: application/json' \
  -d '{"roleIds":["r_finance","r_reviewer"]}'
# → {code:0, data:{userId:"u_staff", roleCount:2}}

# 软删（archived=1）
curl -X DELETE http://127.0.0.1:8091/api/flow/v1/identity/users/u_staff
# → {code:0, data:{deleted:"u_staff"}}
```

| 端点 | 作用 |
|------|------|
| `POST /identity/mode` | `{mode:"local"\|"external", editable}` |
| `POST /identity/list`（body `{entity}`） | 列非归档行 `{items:[...]}` |
| `POST /identity/upsert`（body `{entity, data}`） | upsert（external 模式返业务错误，只读） |
| `POST /identity/delete`（body `{entity, id}`） | 软删 |
| `POST /identity/users/roles` | 全量设角色，body `{userId, roleIds:[...]}` |

**能力边界**：内置模块提供组织/角色/岗位/用户 CRUD + 用户设角色。用户设岗位（`fid_user_position`）目前**无写入端点**（表被解析器读，但 store 只暴露 `set_user_roles`）；组织领导经组织 upsert 的 `leaderUserId` 设置。`path` 简化写成 `/{id}`，需要真实层级路径时应用侧重算（demo 用 `UPDATE fid_org SET path=...` 手工修）。

### 上手示例（对齐 P0-b 测试）

```
1. 建组织：财务部 fin(领导=u_leader) → 子部门 应付组 ap(parentId=fin)
2. 修 path：fin='/fin'，ap='/fin/ap'（让子树前缀匹配成立）
3. 建角色 finance；建用户 u_leader(org=fin)、u_staff(org=ap)
4. u_staff 设角色 [finance]
→ role(finance)     解析出 u_staff
→ org(fin)          解析出子树全用户 {u_staff, u_leader}
→ orgLeader(fin)    解析出 u_leader
→ initiator(=u_staff)         解析出 u_staff
→ initiatorLeader（ap 无领导）  解析出空 → 给 ap 设领导后 = 该领导
```

## 4.5 平台 IAM 后端（`cmx_*` 表，pg 模式，默认）

内嵌平台或回连平台库时用 `PgIamAssigneeResolver`（连 `IAM_DB_ID`，默认 `primary`/demo 里是 `cmx` 库）：

| 候选人 | 平台表 |
|--------|--------|
| Role | `cmx_role` + `cmx_user_role` |
| Position | `cmx_position` + `cmx_user_position` |
| Org | `cmx_org`（部门树，含 `path`）+ `cmx_user.org_id`（含子树） |

角色/岗位/组织表复用平台既有 IAM（`cmx_role`/`cmx_user_role` 沿用不重造，`cmx_org`/`cmx_position`/`cmx_user_position` 由 flow M4.1 补建）。这些表可与 flow 运行态表同库或分库。

## 4.6 外部 IAM 后端（HTTP 模式）

独立部署、对接企业既有 IAM 时，设 `FLOW_IDENTITY_MODE=http` + `FLOW_IDENTITY_TARGET`（服务目录键，实际地址登记在 `[service_rpc.services]`——无注册中心时目录里配静态 url 直连），引擎用 `HttpAssigneeResolver` 经 cmx-service-rpc 基座外呼：

**请求** `POST {目标服务}/identity/resolve`：

```json
{
  "kind": "ROLE",          // USER|ROLE|POSITION|ORG|ORG_LEADER|INITIATOR|INITIATOR_LEADER
  "value": "finance",      // 用户id/角色code/岗位code/组织id（关系型为""）
  "initiator": "u_boss",   // 可选，关系型解析用（None 时不带）
  "orgId": "d_fin"         // 可选，关系型解析用
}
```

**响应**：

```json
{ "userIds": ["u1", "u2"] }
```

短路优化（不发 HTTP）：`kind=User` 直接返回 `[value]`；`kind=Initiator` 直接返回 `ctx.initiator`。其余打 HTTP。

错误处理：`4xx` → `InvalidRef`（身份服务拒绝）；其它非 2xx / 请求失败 / 解析失败 → `Backend`。

> 企业接入模板：实现一个 `/identity/resolve` 端点，输入候选人类型+值+上下文，返回用户 id 数组，即可让 flow 用你的组织架构做审批人解析，无需把组织数据同步进 flow。

## 4.7 认领（多人候选 → 据为己有）

候选人解析出 ≥2 人时任务落**候选池**，任一候选人认领后据为己有、其余候选作废：

```bash
curl -X POST http://127.0.0.1:8091/api/flow/v1/tasks/<taskId>/claim \
  -H 'Content-Type: application/json' \
  -d '{"instance_id":"<iid>","user_id":"u_staff"}'
```

> ⚠ claim 的请求体用 **snake_case**（`instance_id`/`user_id`），是少数几个非 camelCase 端点之一，详见 [06](06-rest-api-reference.md) 与 [07](07-task-operations.md)。

任务详情里 `candidates` 展示当前候选池：

```json
"candidates":[{"userId":"u1","type":"ROLE","ref":"finance"},
              {"userId":"u2","type":"ROLE","ref":"finance"}]
```

## 4.8 完整示例：候选人认领审批（candidate_approval）

```xml
<bpmn:process id="candidate_approval" name="候选人认领审批" isExecutable="true">
  <bpmn:startEvent id="start" name="提交报销"/>
  <bpmn:sequenceFlow id="f0" sourceRef="start" targetRef="manager"/>

  <!-- 岗位候选：解析「部门经理」岗的人（demo 播种 1 人 → 直派） -->
  <bpmn:userTask id="manager" name="部门经理初审" cmx:candidates="position(df_mgr)"/>
  <bpmn:sequenceFlow id="f1" sourceRef="manager" targetRef="finance"/>

  <!-- 角色候选 + 抄送：财务组多人 → 落候选池待认领；办结时抄送财务组 -->
  <bpmn:userTask id="finance" name="财务组审批" flowable:candidateGroups="df_finance"
                 cmx:cc="role(df_finance)"/>
  <bpmn:sequenceFlow id="f2" sourceRef="finance" targetRef="done"/>
  <bpmn:endEvent id="done" name="审批完成"/>
</bpmn:process>
```

- `manager` 用 `position(df_mgr)` → 岗位「部门经理」（1 人）→ 直派。
- `finance` 用 `candidateGroups="df_finance"` → 角色「财务组」（多人）→ 落候选池，某人 claim 后独占；`cmx:cc="role(df_finance)"` 使办结时抄送整个财务组。

## 4.9 发起人上下文怎么传

关系型候选人（`initiator`/`initiatorLeader`）依赖 `ResolveContext`：

- **发起人**：发起流程时把 `initiator` 放进变量，或由前端/网关注入当前登录用户；引擎从实例变量 `initiator` 取。
- **组织**：发起时传 `orgId`（同时驱动子流程组织路由，见 [03](03-subprocess.md)）。P0 起未传 `orgId` 时按生效组织回退链解析（发起参数 → 发起人主属组织，两者皆缺即提交闸 400，见 §4.12）。

```bash
curl -X POST http://127.0.0.1:8091/api/flow/v1/instances \
  -H 'Content-Type: application/json' \
  -d '{"definitionKey":"leave_request",
       "orgId":"ap",
       "variables":{"initiator":"u_staff","days":3}}'
# 后续 initiatorLeader 节点 → 解析出 u_staff 所属组织(ap)的领导
```

## 4.10 审批定义：组织 × 流程维度的审批配置（P0 抽离）

P0 起**审批配置不再写死在 BPMN 上**：一条**审批定义** =（流程 `def_key` × 组织 `org_id`）的整体配置文档，内含该流程全部审批节点的 `NodeApproval`。同一份流程定义被多个组织共享时，审批配置各自独立、互不影响；子组织缺省**继承**上级组织的配置。

### 双表版本化模型（落租户运行态库，与 `cmx_flow_*` 同库）

| 表 | 键 | 内容 |
|----|----|------|
| `cmx_flow_approval_def` | PK `(def_key, org_id)` | 激活指针 `active_version` + 服务端身份审计 `updated_by` / `updated_at` |
| `cmx_flow_approval_def_version` | `id` VARCHAR(36) PK，`UNIQUE(def_key, org_id, version)` | 内容 JSONB 全量快照 `{nodes:{bpmnId:NodeApproval}}` + `note` / `activated_at` / `activated_by` |

- **保存即整体落新版本并激活**；版本列表即修改记录（审计视图），可激活历史版本**回滚**。
- 组织树在 IAM 库（跨库无外键）：**组织删除会产生悬空配置**——合法状态，靠 `/approval-defs/dangling` 对账兜底处置（§4.13）。

### NodeApproval 节点配置（JSON camelCase + 枚举 SCREAMING_SNAKE_CASE）

```jsonc
{
  "inherit": true,               // 缺省 true=继承上级组织；false=本组织本地配置生效
  "mode": "SINGLE",              // SINGLE | ANY | PARALLEL_COUNTERSIGN | SEQUENTIAL_COUNTERSIGN
  "objects": [                   // 办理人对象（kind 语义同 §4.2 七种 CandidateKind）
    { "kind": "POSITION", "value": "df_mgr" },
    { "kind": "ORG_LEADER", "value": "" }
  ],
  "assignWay": "NONE",           // P0 仅 NONE；「由制单/上级节点指定」为 P1（保存校验拒绝）
  "collectionVar": "approvers",  // 元素驱动集合变量（与 objects 为组合语义，见 §4.12）
  "elementVar": "approver",      // 每个子任务携带当前元素的变量名
  "completionCondition": null,   // 完成条件（缺省按 mode 折叠，见 §4.12）
  "emptyPolicy": "INCIDENT",     // INCIDENT | AUTO_PASS | ASSIGN
  "fallbackAssignee": null,      // emptyPolicy=ASSIGN 的兜底人（空/无效仍 INCIDENT）
  "selfApproval": "NORMAL",      // NORMAL | AUTO_PASS（发起人自审自动通过）
  "form": { "formKey": "review_form", "formMode": "approve", "formFields": ["amount", "remark"] },
  "cc": [ { "kind": "USER", "value": "u_9" } ]
}
```

全字段带缺省值，JSON 省略即取缺省：`inherit=true` / `mode=SINGLE` / `emptyPolicy=INCIDENT` / `selfApproval=NORMAL`（**显式勾选才自动通过**，防「发起人确认」类节点整体静默空转）。`form` 与 `cc` 为 **live 语义**：查看待办/办结抄送时读最新激活版本，不随实例冻结。

## 4.11 继承解析与组织树

- **`resolve_by_ancestry`**：解析某节点生效配置时，从生效组织出发沿组织祖先链**向上**（近 → 远，深度上限 **32**），第一个 `inherit=false` 的节点配置即命中（附生效来源 `resolvedFromOrg`）；全链无任何配置 = **未解析**。
- 组织树来源 **IAM 库**：identity local 模式查 `fid_org`（§4.4），外接查 `cmx_org`（§4.5）——两表同构（`parent_id` + `path` 物化路径）。
- 组织祖先链有**进程内 TTL 60s 缓存**：组织树变更后，继承关系的传播延迟 **≤60s**。
- **组织删除**是审批定义悬空的合法来源之一（跨库无外键），悬空项由对账接口兜底暴露（§4.13）。

## 4.12 运行语义（双通道 / mode 折叠 / 空策略 / 自审 / 生效组织与提交闸）

### 双通道组合语义（objects × collectionVar）

| objects | collectionVar | 行为 |
|---------|---------------|------|
| 非空 | 空 | 对象解析出人集，按人展开任务 |
| 空 | 非空 | 元素值即用户 id，直派 |
| 非空 | 非空 | **元素插值后逐条解析**——`objects[].value` 支持 `${item.xxx}` 引用当前元素 |

### mode 折叠（运行态）

| mode | 行为 |
|------|------|
| `SINGLE` | 无多实例域，单任务，办结即过 |
| `ANY`（或签） | 并发派发，缺省注入完成条件 `nrOfCompletedInstances >= 1`——**一人通过即收口**，其余未办结任务作废（CANCELED，见 [07 §7.13](07-task-operations.md)） |
| `PARALLEL_COUNTERSIGN` | 并行会签：齐头并进，全员完成（或显式 `completionCondition` 命中）收口 |
| `SEQUENTIAL_COUNTERSIGN` | 串行会签：逐个办理（顺序 MI 懒展开） |

### 空审批人策略 emptyPolicy

| 值 | 行为 |
|----|------|
| `INCIDENT`（缺省） | 令牌停故障态（Incident）+ 台账，可见可处置；改配置/组织数据后 retry 恢复（见 [09 §9.5](09-operations-and-admin.md)） |
| `AUTO_PASS` | 以 system 身份落一条已办结任务留痕，流程继续 |
| `ASSIGN` | 转 `fallbackAssignee`；兜底人空/无效仍落 INCIDENT |

### 发起人自审 selfApproval

- `NORMAL`（缺省）：发起人恰为办理人时照常审批。
- `AUTO_PASS`：**仅 Single 通道且解析恰为发起人一人**时自动通过；多实例域（含解析恰为一人的域）一律不消费，保留发起人一票。

### 生效组织回退链（D1）与提交闸

发起时按 **发起参数 `orgId` → 发起人主属组织** 两级回退确定生效组织；闸通过后回写 `instance.org_id` 并留痕变量 `__orgSource`（`param` / `primary`）。**两者皆缺（或解析不到）→ 发起被拒（400）**——M2M 系统键发起（无用户身份）**必须显式指定 `orgId`**。

**提交闸**：`start_process` 时对该流程**全部 userTask 节点逐个解析**审批定义，缺一即 **HTTP 400 `ApprovalGateMissing`**（响应一次列全缺失节点）；`callActivity` 子流程在子闸失败时转 Incident（见 [09](09-operations-and-admin.md)）。

## 4.13 REST 端点与前端工作台

REST 十端点（全部 POST + JSON body，逐端点契约见 [06 §6.7](06-rest-api-reference.md)）：

`POST /approval-defs/orgs`（组织扁平行）｜ `/flows`（**后端分页**流程清单：keyword + 分组过滤（groupId/ungrouped）+ page/pageSize，定义库全量口径，行含审批节点 + anyOrgConfigured）｜ `/detail`｜ `/coverage`（继承解析预览）｜ `/startable`（发起预检，双口径）｜ `/save`（整体新版本+激活）｜ `/versions/list`｜ `/versions/activate`（回滚）｜ `/delete`｜ `/dangling`（悬空对账）

前端：门户菜单「**流程管理 → 审批定义**」，两级页面（对齐经典「组织树 + 流程列表 + 审批定义入口」）——**第一级 列表页**（`approval-def-list.js`）：左侧组织树（单选当前组织，子组织未配置时向上继承）+ 右侧已发布流程表格（关键字查询，行内「审批定义」入口）；**第二级 配置页**（`approval-def-config.js`，点「审批定义」经 `openNode` 打开的**独立门户页签**，`initialContext` 传 `orgId`/`defKey`，同组织×流程复用页签）——顶栏（返回列表｜组织机构 + 流程名称 + 版本徽标｜覆盖面/修改记录/删除｜悬空对账/保存）+ bpmn-js 只读画布（点击节点选中；**coverage overlays** 标注每节点生效来源；流程 XML 无 DI 图形段时**按流程结构自动分层布局注入 `BPMNDiagram`**，画布角标提示，不再降级清单）+ 右侧「基本属性 / 审批对象」面板（未显式配置的节点缺省勾选「继承上级」，上级链无配置时警示提交闸拦截）→ 保存（覆盖面 diff 确认）→ 修改记录（版本审计 + 回滚）。配置页保存/删除后广播 `cmx-approval-defs-changed`，列表页据此刷新「审批配置」列。

## 4.14 存量迁移（旧 BPMN 剥离）

- DDL（`cmx-container/docs/sql/v2/biz/migrations/`）：`20260907_001_流程审批定义抽离.up.sql`（审批定义双表）；`20260907_002_hi_task归档时机扩展与作废标记.up.sql`（`cmx_flow_hi_task.delegation_state` 列 + `cmx_flow_mi_scope.approval` 域级配置快照列）。
- 旧 BPMN 的审批属性需**剥离**：`cmx-flowengine/scripts/strip_bpmn_approval.py` 可辅助剥离并输出审批定义注册清单，随后在工作台 / REST 按清单补配。
- **不做存量数据自动转换**：原 BPMN 属性不走自动迁移——存量流程须按清单补配审批定义后才能过提交闸发起。

---

上一篇 ← [03 子流程定义](03-subprocess.md) ｜ 下一篇 → [05 分支条件与决策表](05-conditions-and-decisions.md)
