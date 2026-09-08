# 06 · REST API 调用说明

生产服务 `cmx-flow-server`（默认 `http://<host>:8091`）的完整 HTTP 契约。本篇是**逐端点参考**；任务办理动作的场景化用法见 [07](07-task-operations.md)，外部集成见 [08](08-external-integration.md)，运维见 [09](09-operations-and-admin.md)。

## 6.1 基址与双前缀

所有业务路由**同时**挂在两个前缀下：

| 前缀 | 定位 | 建议 |
|------|------|------|
| `/api/flow/v1/...` | 正式契约（headless 版本化） | ✅ 新集成一律用 v1 |
| `/api/flow/...` | 历史兼容（零回归并存） | 老代码可继续用 |

例：办结任务 = `POST /api/flow/v1/tasks/complete`（= `POST /api/flow/tasks/complete`）。

**唯一例外**：SSE 事件流 `GET /api/flow/v1/events` 只在 v1 下。

## 6.2 路由契约（R3 · 2026-09-03 收敛）

**全部业务端点为 `POST + JSON body`**（零可变路径段、零 DELETE/PUT/PATCH；资源标识与过滤参数一律进 body）。GET 仅剩例外清单：

| GET 端点 | 保留原因 |
|----------|----------|
| `GET /metrics` | Prometheus 抓取惯例 |
| `GET /events`、`GET /design/collab` | SSE——EventSource API 只能 GET |

> **破坏性变更声明**：收敛前的 Path Variable 路由（`/instances/{id}` 等 45 条）、GET 读接口（53 条）、DELETE（8 条）**已全部移除**，不留兼容层。旧调用方一次性迁移到本篇契约（前端资产 / cmx-flow-sdk / worker-sdk / mdm 已同步完成）。

**请求体统一 camelCase**——收敛时已消灭历史的 snake_case 端点（claim/transfer/delegate/addsign 原 `instance_id` 等字段名全部改驼峰）。

路由表与 OpenAPI 文档由 `cmx-flow-app/src/lib.rs::route_defs` **单一真源派生**（新增路由自动进文档，漏登会被单测拦截）。

## 6.3 统一信封

### 成功

```json
{ "code": 0, "msg": "success", "data": <T> }
```

`code:0` = 成功；`data` 为 `null` 时该键从 JSON 里省略。

### 错误

```json
{ "code": 1, "msg": "错误描述" }     // 无 data 键
```

| 类型 | HTTP 状态 | code | 何时 |
|------|-----------|------|------|
| 业务错误 Business | 200 | 1 | 大多数校验/操作失败（如「任务不可办结」「决策求值失败」） |
| 未找到 NotFound | 404 | 4 | 资源不存在 |
| 内部错误 Internal | 500 | 5 | 服务器内部 |
| 未认证 | 401 | 401 | 鉴权失败（`{"code":401,"msg":...}`） |
| 提交闸未过 `ApprovalGateMissing` | 400 | 400 | 发起时审批定义逐节点解析缺配（msg 一次列全缺失节点，见 §6.8） |

> ⚠ **软失败仍是 HTTP 200 code:0**：BPMN 校验、条件语法校验等把结果放在 `data.valid` 里（`{valid:false, error}`），不走错误信封。集成时判 `data.valid` 而非 HTTP 状态。

## 6.4 鉴权

`auth.mode`（toml `[auth]` 段，env 覆盖 `AUTH__MODE`）：

| 模式 | 说明 | 请求头 |
|------|------|--------|
| `off`（默认） | 无验签，租户/用户取头 | `X-Tenant: <t>`、`X-User: <u>` |
| `jwt` | 必须带 JWT | `Authorization: Bearer <jwt>`（HS256/RS256） |

- **服务间调用**：`X-Api-Key: <key>`（由 `[auth].api_keys = "k1:tenantA,k2:tenantB"` 映射到租户），命中即免 JWT。
- **委托用户令牌**：`X-Delegated-User-Token: Bearer <jwt>`（S6，始终验签，把待办归到真实登录用户）。
- 401 体：`{"code":401,"msg":"缺少 Authorization: Bearer <token>" | "JWT 校验失败: ..." | "无效 API Key"}`。

鉴权细节（JWT claim、多租户、平台反代）见 [08](08-external-integration.md)。

### 免认证路径

`/`（大盘 HTML）、`/api/flow/v1/docs`（Swagger UI）、`/api/flow/v1/openapi.json`、前端页面路由、`/_mon*`（技术监控）。**无 `/health` 端点**——健康探测用 `POST /api/flow/v1/definitions/list`。

## 6.5 全量路由表（126 条业务端点 + 例外）

METHOD | PATH（相对前缀，前缀 = `/api/flow/v1` 或 `/api/flow`）| 说明

### 定义（12）

| M | PATH | body | 说明 |
|---|------|------|------|
| POST | `/definitions/list` | — | 列已装载定义（画图用） |
| POST | `/design/definitions` | — | 列定义（设计器视图，含版本历史） |
| POST | `/definitions/draft` | `{name, domain?, …, bpmnXml}` | 存草稿 |
| POST | `/definitions/validate` | `{xml}` | 校验 BPMN |
| POST | `/definitions/simulate` | `{bpmnXml? \| key?+version?…}` | 设计态模拟试跑 |
| POST | `/definitions/detail` | `{key, version?}` | 定义详情 |
| POST | `/definitions/variables` | `{key, version?}` | 变量声明 + 摊平路径 |
| POST | `/definitions/variables/validate` | `{schema}` | 校验变量声明 shape |
| POST | `/definitions/publish` | `{key, note?, publishedBy?}` | 发布（版本+1，热装载） |
| POST | `/definitions/versions/list` | `{key}` | 列版本 |
| POST | `/definitions/versions/activate` | `{key, version}` | 激活版本 |
| POST | `/definitions/versions/delete` | `{key, version}` | 删版本（R4.1 起在跑实例引用该版本即拒 `DEF_VERSION_REFERENCED`） |

### 审批定义（10，P0）

| M | PATH | body | 说明 |
|---|------|------|------|
| POST | `/approval-defs/orgs` | — | 组织扁平行（组树用） |
| POST | `/approval-defs/flows` | `{keyword?}` | 已发布流程清单（含审批节点 + 任一组织已配徽标 `anyOrgConfigured`） |
| POST | `/approval-defs/detail` | `{defKey, orgId, version?}` | 取 (defKey, orgId) 激活（或指定历史）版本内容 |
| POST | `/approval-defs/coverage` | `{defKey, orgId}` | 继承解析预览：每节点生效配置来自哪个组织 |
| POST | `/approval-defs/startable` | `{defKey, orgId?}` | 发起预检（双口径：带 orgId 逐节点 / 不带任一组织 EXISTS） |
| POST | `/approval-defs/save` | `{defKey, orgId, content:{nodes}, note?}` | 保存（整体新版本+激活；服务端身份审计） |
| POST | `/approval-defs/versions/list` | `{defKey, orgId}` | 修改记录（版本列表即审计视图） |
| POST | `/approval-defs/versions/activate` | `{defKey, orgId, version}` | 激活历史版本（回滚） |
| POST | `/approval-defs/delete` | `{defKey, orgId}` | 删除该组织对该流程的审批定义 |
| POST | `/approval-defs/dangling` | — | 悬空对账（组织树已删除但配置残留） |

### 实例（22）

| M | PATH | body | 说明 |
|---|------|------|------|
| POST | `/instances/start` | `{definitionKey, businessKey?, orgId?, dimensions?, variables?, bizLink?}` | 发起实例 |
| POST | `/instances/query` | `{definitionKey?, state?, initiator?, keyword?, page?, pageSize?}` | 实例清单分页 |
| POST | `/instances/detail` | `{id}` | 实例详情 |
| POST | `/instances/children` | `{id}` | 子实例 |
| POST | `/instances/activities` | `{id}` | 活动历史（A6） |
| POST | `/instances/cancel` | `{id, reason?}` | 取消/撤单 |
| POST | `/instances/withdraw` | `{id, user, reason?}` | 撤回/取回 |
| POST | `/instances/withdrawable` | `{id, user}` | 是否可撤回 |
| POST | `/instances/retry-incident` | `{id, variables?}` | 重试异常 |
| POST | `/instances/set-variables` | `{id, variables}` | 改变量 |
| POST | `/instances/suspend` | `{id}` | 挂起 |
| POST | `/instances/resume` | `{id}` | 恢复 |
| POST | `/instances/jump` | `{id, targetBpmnId, reason?}` | 自由跳转 |
| POST | `/instances/migrate` | `{instanceId, targetDefinitionKey, activityMappings?}` | 实例迁移 |
| POST | `/instances/migrate/validate` | 同上 | 迁移干运行校验 |
| POST | `/instances/variables` | `{id}` | 读实例变量 |
| POST | `/instances/variables/history` | `{id, limit?}` | 变量变更历史 |
| POST | `/instances/biz` | `{id}` | 关联业务单据 |
| POST | `/instances/comments` | `{id}` | 审批意见 |
| POST | `/biz/instances` | `{bizTable, bizId}` | 按业务单据反查实例 |
| POST | `/admin/var-history/sweep` | `{days?}` | 变量历史 TTL 归档 |
| POST | `/timers/trigger` | — | 手动触发到期定时器 |

### 任务与待办（18）

| M | PATH | body | 说明 |
|---|------|------|------|
| POST | `/tasks/my` | `{assignee, kind?, keyword?, definitionKey?, nodeBpmnId?, page?, pageSize?}` | 我的待办 |
| POST | `/todos/initiated` | `{user?, …, page?, pageSize?}` | 我发起的 |
| POST | `/todos/cc` | `{user?, …}` | 抄送我的 |
| POST | `/todos/done` | `{user?, …}` | 我已办 |
| POST | `/todos/filters` | — | 待办筛选器（定义/节点） |
| POST | `/tasks/complete` | `{taskId, instanceId, variables?, decision?, comment?, operator?}` | 办结（提交） |
| POST | `/tasks/reject` | `{taskId, instanceId, fromUser?, targetBpmnId?, reason?, variables?}` | 退回/驳回 |
| POST | `/tasks/reject-targets` | `{taskId, instanceId}` | 合法退回目标 |
| POST | `/tasks/claim` | `{taskId, instanceId, userId}` | 认领 |
| POST | `/tasks/transfer` | `{taskId, instanceId, fromUser, toUser, reason?}` | 转办 |
| POST | `/tasks/delegate` | `{taskId, instanceId, fromUser, toUser, reason?}` | 委派 |
| POST | `/tasks/addsign` | `{taskId, instanceId, fromUser, toUser, before?, reason?}` | 加签 |
| POST | `/tasks/removesign` | `{taskId, instanceId, fromUser, toUser, reason}` | 减签（P0：减某人+连带其下游；**reason 必填**） |
| POST | `/tasks/urge` | `{taskId, instanceId, fromUser?, message?}` | 催办 |
| POST | `/messages/correlate` | `{messageName, instanceId?, correlationKey?, variables?}` | 相关消息（唤醒等待令牌） |
| POST | `/cc` | `{user, unread?}` | 抄送我的（旧） |
| POST | `/cc/read` | `{ccId}` | 标记抄送已读 |
| POST | `/users` | `{keyword?, limit?}` | 列用户（IAM） |

### 表单（5）

| M | PATH | body | 说明 |
|---|------|------|------|
| POST | `/forms/query` | — | 列表单绑定 |
| POST | `/forms/save` | `{formKey, kind, …}` | 存表单绑定 |
| POST | `/forms/detail` | `{formKey}` | 单个表单绑定 |
| POST | `/forms/delete` | `{formKey}` | 删表单绑定（被定义引用拒绝） |
| POST | `/startable` | — | 列可发起定义 |

### 子流程路由 / 维度（8）

| M | PATH | body | 说明 |
|---|------|------|------|
| POST | `/orgs` | — | 列组织树 |
| POST | `/dimensions` | — | 列可选路由维度 |
| POST | `/dimensions/entries` | `{dimKey}` | 维度条目 |
| POST | `/dimensions/ancestors` | `{dimKey?, dimValue}` | 维度祖先链（裸 JSON） |
| POST | `/identity/resolve` | `{kind, value?, initiator?, orgId?}` | 身份解析 |
| POST | `/subflow-bindings/save` | `{calledKey, dimKey?, dimValue?, targetKey, enabled?}` | 存子流程绑定 |
| POST | `/subflow-bindings/list` | `{calledKey}` | 列绑定 |
| POST | `/subflow-bindings/delete` | `{id}` | 删绑定 |

### 条件 / 决策（8）

| M | PATH | body | 说明 |
|---|------|------|------|
| POST | `/conditions/eval` | `{expr, variables?}` | 条件试算 |
| POST | `/conditions/validate` | `{expr}` | 条件校验 |
| POST | `/conditions/functions` | — | 内置函数目录 |
| POST | `/decisions/register` | `{table, updatedBy?}` | 注册决策表 |
| POST | `/decisions/list` | — | 决策表元数据列表 |
| POST | `/decisions/detail` | `{key}` | 决策表全表 |
| POST | `/decisions/delete` | `{key}` | 删决策表 |
| POST | `/decisions/evaluate` | `{table, variables?}` | 决策表试算 |

### 身份（local 模式，5）

| M | PATH | body | 说明 |
|---|------|------|------|
| POST | `/identity/mode` | — | 身份模式 |
| POST | `/identity/list` | `{entity}` | 列（orgs/roles/positions/users） |
| POST | `/identity/upsert` | `{entity, data}` | upsert |
| POST | `/identity/delete` | `{entity, id}` | 软删 |
| POST | `/identity/users/roles` | `{userId, roleIds?}` | 设用户角色 |

### 异步作业 / 死信（7）

| M | PATH | body | 说明 |
|---|------|------|------|
| POST | `/async-jobs/acquire` | `{workerId, topic?, lockSecs?, limit?}` | worker 抢占作业 |
| POST | `/async-jobs/complete` | `{jobId, variables?}` | 作业完成回调 |
| POST | `/async-jobs/fail` | `{jobId, error?}` | 作业失败回调 |
| POST | `/external-worker/jobs/acquire` | `{workerId, topic, lockSecs?, limit?}` | 外部 Worker 按 topic 拉取 |
| POST | `/dead-letter-jobs/list` | — | 死信列表 |
| POST | `/dead-letter-jobs/retry` | `{jobId}` | 死信重投 |
| POST | `/dead-letter-jobs/discard` | `{jobId}` | 死信丢弃 |

### 统计 / 监控 / 事件订阅 / 运维（27）

| M | PATH | body | 说明 |
|---|------|------|------|
| POST | `/stats` | — | 聚合统计（大盘） |
| POST | `/analytics/node-timing` | `{definitionKey?, slaSecs?}` | 节点耗时分析 |
| POST | `/stats/detail` | `{dim, key?, limit?}` | 统计下钻 |
| POST | `/clients` | — | 客户端遥测 |
| POST | `/event-subscribers/query` | `{page?, …}` | 订阅者分页 |
| POST | `/event-subscribers/detail` | `{id}` | 订阅者详情 |
| POST | `/event-subscribers/save` | `{id?, name, channel, …}` | 新建/更新订阅者 |
| POST | `/event-subscribers/delete` | `{id}` | 删订阅者 |
| POST | `/event-subscribers/set-active` | `{id, active}` | 启停订阅者 |
| POST | `/event-subscribers/test` | `{id}` | 测试投递 |
| POST | `/event-subscribers/channels` | — | 可用通道 |
| POST | `/event-subscribers/rules/preview` | `{rules, …}` | 规则预演 |
| POST | `/event-subscribers/rebuild` | `{sinceDays?, …}` | 缺行补发 |
| POST | `/event-deliveries/query` | `{subscriberId?, state?, …}` | 投递流水分页 |
| POST | `/event-deliveries/stats` | `{sinceDays?, …}` | 投递统计 |
| POST | `/event-deliveries/retry` | `{ids \| …}` | 死信重发 |
| POST | `/event-deliveries/skip` | `{ids \| …}` | 死信处置 |
| POST | `/event-deliveries/purge` | `{beforeDays?}` | 清理终态行 |
| POST | `/definition-groups` | — | 流程分组列表 |
| POST | `/definition-groups/save` | `{id?, name, …}` | 存分组 |
| POST | `/definition-groups/delete` | `{id}` | 删分组 |
| POST | `/definitions/query` | `{key?, name?, state?, groupId?, …}` | 定义分页（事件订阅视角） |
| POST | `/definitions/set-group` | `{keys, groupId?}` | 批量设分组 |
| POST | `/jobs/query` | `{instanceId?, …}` | 定时器作业清单 |
| POST | `/incidents/query` | `{state?, …}` | 故障清单 |
| GET | `/metrics` | — | **例外**：Prometheus text 指标 |
| GET | `/events` | — | **例外（仅 v1）**：SSE 事件流 |

### v1 专属（7）

| M | PATH | body | 说明 |
|---|------|------|------|
| GET | `/events` | — | SSE 生命周期事件流 |
| POST | `/sse/ticket` | — | SSE 短期票据（自包含 JWT·60s·任意副本可核销） |
| GET | `/design/collab` | — | 设计器协同 SSE |
| POST | `/design/presence/join` | `{defKey, user}` | 协同加入 |
| POST | `/design/presence/heartbeat` | `{defKey, user}` | 协同心跳 |
| POST | `/design/presence/select` | `{defKey, user, nodeIds?}` | 选中上报 |
| POST | `/design/presence/leave` | `{defKey, user}` | 协同离开 |
| POST | `/design/op` | `{defKey, user, op}` | 协同操作广播（服务端盖 per-(tenant,defKey) 单调 seq） |

> **协同多副本**（R4.4，2026-09-03）：配置 `[redis]` 后协同三态全部外置——op seq 走 Redis INCR（跨副本全局单调）、presence 会话存 Redis HASH（roster 为全集群视图）、op/presence/draft.saved 事件经 `cmx:flow:collab:{tenant}:{defKey}` 频道跨副本转发（不同副本上的编辑者互相可见）。未配置维持进程内单副本语义（零行为变化）。key/切换语义详见 [11 配置参考 §11.4.5](11-configuration-reference.md)。

## 6.6 三个共享响应视图

多数端点返回同一套视图，先在此定义，后文不再重复展开。

### `instance_view`（实例详情，办理动作后都返回它）

```json
{
  "id": "…", "definitionKey": "…", "businessKey": "…",
  "state": "ACTIVE|SUSPENDED|COMPLETED|TERMINATED",
  "variables": { … },
  "parentInstanceId": null, "waitingSubflow": false,
  "hasIncident": false,
  "incidents": [ {"nodeBpmnId":"…","reason":"…","retries":1,"since":"…"} ],
  "tokens": [ {"nodeBpmnId":"…","state":"WAITING|ACTIVE|JOINING|WAITING_SUBFLOW|WAITING_MESSAGE|INCIDENT|ENDED"} ],
  "tasks": [ {
    "id":"…","nodeBpmnId":"…","name":"…","assignee":"…",
    "ownerUserId":null,"parentTaskId":null,"delegationState":null,
    "elementValue":null,
    "candidates":[ {"userId":"…","type":"USER|ROLE|POSITION|ORG|ORG_LEADER|INITIATOR|INITIATOR_LEADER","ref":"…"} ],
    "completed": false
  }],
  "activeNodes": ["…"],
  "jobs": [ {"boundaryBpmnId":"…","cancelActivity":true,"dueAt":"…"} ],
  "ccRecords": [ {"toUserId":"…","nodeBpmnId":"…","read":false} ],
  "delegations": [ {"kind":"TRANSFER|DELEGATE|ADDSIGN_BEFORE|ADDSIGN_AFTER|REJECT|URGE|JUMP","fromUserId":"…","toUserId":"…","reason":"…","createdAt":"…"} ],
  "openTasks": [ /* tasks 里 completed==false 的子集 */ ]
}
```

> P0 统一作废口径：作废任务**保留行**——`completed:true` + `delegationState:"CANCELED"`（细分原因看 `task.canceled` 事件与 `delegations` 台账，见 [07 §7.13](07-task-operations.md)）。

### `summary_view`（列表用）

```json
{ "id","definitionKey","businessKey","applicant","amount","riskLevel",
  "state","openTaskCount" }
```

### `definition_view`（画图用）

```json
{ "key","name",
  "nodes":[{"id","name","kind","multiInstance","boundaryTimer","calledElement"}],
  "edges":[{"from","to","condition","isDefault"}],
  "startable": true }
```

## 6.7 逐端点：定义

### `POST /definitions/draft` — 存草稿

```jsonc
// 请求
{ "name":"请假审批", "domain":"hr", "application":"leave", "module":"approve",
  "category":"审批类", "bpmnXml":"<?xml ...>", "updatedBy":"designer" }
// 响应 data
{ "key":"leave_request", "name":"请假审批", "state":"DRAFT", "activeVersion":0 }
```

### `POST /definitions/validate` — 校验

请求 `{ "xml":"<?xml ...>" }` → `data`：`{valid:true, key}` 或 `{valid:false, error}`（均 HTTP 200 code:0）。

### `POST /definitions/detail` — 详情

body `{key, version?}`（`version` 缺省看草稿）。`data`：`{key,name,domain,application,module,category,state,activeVersion,shownVersion,versions:[{version,note,publishedAt,publishedBy}],bpmnXml,updatedAt}`。

### `POST /definitions/publish` — 发布

请求 `{key, note?, publishedBy?}` → `data`：`{key, version, hotLoaded:true, note}`。

> **R4.1 起发布语义（行为变更，2026-09-03）**：**发布/激活新版本不再影响在跑实例**——
> 实例在发起时刻冻结 `definitionVersion`（该 key 主表当时的 `active_version`），之后
> 推进、任务表单投影、撤回/退回/跳转均按 pin 版本取定义产物，直至终态；需要让在跑
> 实例换用新版本须显式走 A9 迁移端点（`POST /instances/validate-migration` +
> `POST /instances/migrate`，迁移会把 pin 切到目标版本）。删版本受在跑实例引用检查
> 保护（`DEF_VERSION_REFERENCED`，对齐 `FORM_KEY_REFERENCED` 模式）；删表单绑定的
> 引用检查覆盖「active + 在跑 pin」全部版本。已办/抄送等**终态**投影按 active 近似
> （终态实例的 pin 版本不装载，避免装载集合无限膨胀）。历史行为（发布即全量切走在跑
> 实例）属技术债 006 残余，已随 R4.1 修复。

### `POST /design/definitions` — 设计器列表

`data`：`{definitions:[{key,name,domain,application,module,state,activeVersion,versionCount,versions:[…],startable}]}`。

### `POST /startable` — 可发起定义

`data`：`{definitions:[{key,name,startFormKey}]}`。

### `POST /approval-defs/*` — 审批定义（P0：组织 × 流程维度，10 端点）

审批配置从 BPMN 节点抽离后的配置面。模型 / NodeApproval 结构 / 继承与运行语义见 [04 §4.10–4.14](04-organization-and-identity.md)；前端入口「流程管理 → 审批定义」两级页面（列表页 →「审批定义」独立配置页签，见 [04 §4.13](04-organization-and-identity.md)）。全部 POST + JSON body，鉴权与其他端点一致。

| 端点 | 请求 body | 响应 data |
|------|-----------|-----------|
| `/approval-defs/orgs` | — | `{orgs:[{id,code,name,parentId,path}]}`（组织扁平行，组树用） |
| `/approval-defs/flows` | `{keyword?, groupId?, ungrouped?, page?, pageSize?}` | `{flows:[{key,name,state,version,groupId,groupName,approvalNodes:[{id,name}],anyOrgConfigured}], total, page, pageSize}`（**后端分页**；定义库全量口径对齐 `definitions/query`；`groupId` 按流程分组过滤、`ungrouped=true` 仅未分组；默认 page=1/pageSize=10） |
| `/approval-defs/detail` | `{defKey, orgId, version?}` | `{defKey,orgId,activeVersion,nodes:{bpmnId:NodeApproval},nodeNames:{id:name}}`；**无配置返回空文档**（全节点缺省继承） |
| `/approval-defs/coverage` | `{defKey, orgId}` | `{nodes:[{nodeBpmnId,nodeName,resolved,resolvedFromOrg,mode}]}`（继承解析预览） |
| `/approval-defs/startable` | `{defKey, orgId?}` | 双口径：带 `orgId` → `{nodes:[{nodeBpmnId,ok}]}`（逐节点校验）；不带 → `{anyOrgConfigured}`（EXISTS） |
| `/approval-defs/save` | `{defKey, orgId, content:{nodes}, note?}` | `{version}`（**整体新版本+激活**；`updated_by`/`activated_by` 服务端身份审计） |
| `/approval-defs/versions/list` | `{defKey, orgId}` | `{versions:[{version,note,activatedAt,activatedBy}]}`（修改记录 = 审计视图） |
| `/approval-defs/versions/activate` | `{defKey, orgId, version}` | `{activeVersion}`（激活历史版本 = 回滚） |
| `/approval-defs/delete` | `{defKey, orgId}` | 删除该组织该流程全部版本 |
| `/approval-defs/dangling` | — | `{dangling:[{defKey,orgId,activeVersion,updatedAt,updatedBy}]}`（组织已删的悬空配置对账） |

保存示例：

```bash
curl -X POST http://127.0.0.1:8091/api/flow/v1/approval-defs/save \
  -H 'Content-Type: application/json' \
  -d '{"defKey":"leave_request","orgId":"fin","note":"初版",
       "content":{"nodes":{"review":{"inherit":false,"mode":"SINGLE",
         "objects":[{"kind":"POSITION","value":"df_mgr"}]}}}}'
# → {code:0, data:{version:1}}
```

## 6.8 逐端点：实例

### `POST /instances/start` — 发起

```jsonc
{
  "definitionKey": "credit_approval",   // 必传（缺省回落已废除，空值 400）
  "businessKey": "CR-2026-001",         // 只认显式入参（CR-{applicant} 兜底已随 014 垫片下线）
  "orgId": "df_root",                    // 子流程路由/关系型候选人上下文/审批定义生效组织（建议显式携带；系统键发起必须显式携带）
  "variables": { "applicant":"张三", "amount":80000, "initiator":"u_zhang" },
  "bizLink": { "bizTable":"t_loan", "bizId":"L-001", "bizKey":"CR-001", "role":"main" }
}
```

→ `instance_view`。`bizLink` 用于绑定业务单据（见 [08](08-external-integration.md)）；绑定失败会回滚（取消）实例。
业务变量一律走 `variables`（顶层 `applicant/amount/approvers` 扁平字段垫片已于 2026-09-03 下线——仓内零调用方）。

> **P0 审批定义抽离后的发起语义**（模型见 [04 §4.12](04-organization-and-identity.md)）：
> - **生效组织回退链（D1）**：发起参数 `orgId` → 发起人主属组织，两级回退；闸通过后回写
>   `instance.org_id` 并留痕 `__orgSource`（`param`/`primary`）。**两者皆缺（或解析不到）→ 发起被拒（400）**
>   ——M2M 系统键发起（无用户身份）**必须显式 `orgId`**。
> - **提交闸**：发起时对该流程全部 userTask 节点逐个解析审批定义，缺一即 **HTTP 400
>   `ApprovalGateMissing`**，msg 一次列全缺失节点（`组织「…」尚未配置流程「…」以下节点的审批定义：bpmn_id(节点名)、…`）；
>   `callActivity` 子流程在子闸失败时转 Incident（见 [09](09-operations-and-admin.md)）。发起前可用
>   `POST /approval-defs/startable` 预检。

### `POST /instances/query` — 实例清单分页

body `{definitionKey?, state?, initiator?, keyword?, page?, pageSize?}` → `{rows:[summary_view], total, page, pageSize}`。

### `POST /instances/detail` — 详情（body `{id}`）→ `instance_view`

### `POST /instances/children` — 子实例（body `{id}`）→ `{children:[instance_view]}`

### `POST /instances/variables` — 变量（body `{id}`，裸对象）

`data` = 实例变量 JSON 对象本身（不再套一层）。

### `POST /instances/biz` — 关联单据（body `{id}`）→ `{links:[{bizTable,bizId,bizKey,role}]}`

### `POST /instances/comments` — 审批意见（body `{id}`）→ `{comments:[{taskId,nodeBpmnId,userId,decision,comment,createdAt}]}`

### `POST /biz/instances` — 按单据反查（body `{bizTable, bizId}`）→ `{instances:[{instanceId,definitionKey,state,businessKey,role}]}`

实例的运维动作（cancel / retry-incident / set-variables / suspend / resume / jump）见 [09](09-operations-and-admin.md)。

## 6.9 逐端点：任务办理

以下端点全部返回 `instance_view`，请求体统一 camelCase。场景化说明见 [07](07-task-operations.md)。

### `POST /tasks/complete` — 办结

```jsonc
{ "taskId":"…", "instanceId":"…", "variables":{…}, "decision":"agree", "comment":"同意" }
```

### `POST /tasks/reject` — 退回

```jsonc
{ "taskId":"…", "instanceId":"…", "fromUser":"财务", "targetBpmnId":"mgr", "reason":"金额存疑", "variables":{…} }
```

`targetBpmnId` 省略 → 退回直接前驱用户任务。

### `POST /tasks/claim` — 认领

```jsonc
{ "taskId":"…", "instanceId":"…", "userId":"u_staff" }
```

### `POST /tasks/transfer` — 转办 / `POST /tasks/delegate` — 委派

```jsonc
{ "taskId":"…", "instanceId":"…", "fromUser":"张三", "toUser":"李四", "reason":"我出差" }
```

### `POST /tasks/addsign` — 加签

```jsonc
{ "taskId":"…", "instanceId":"…", "fromUser":"张三", "toUser":"王五", "before":true, "reason":"请先过目" }
```

`before` 缺省 true（向前加签）。

### `POST /tasks/removesign` — 减签（P0）

```jsonc
{ "taskId":"…", "instanceId":"…", "fromUser":"张三", "toUser":"王五", "reason":"王五休假" }
```

**`reason` 必填**。语义：减 `toUser` + **连带其下游加签链**（被减任务按统一作废口径保留行，逐条 `task.canceled[remove_sign]`）；被挂起的父任务自动恢复。详见 [07 §7.6b](07-task-operations.md)。

### `POST /tasks/urge` — 催办

```jsonc
{ "taskId":"…", "instanceId":"…", "fromUser":"boss", "message":"尽快处理" }
```

## 6.10 逐端点：待办清单

### `POST /tasks/my` — 我的待办

body `{assignee(必填), kind?(todo|claimable|all), keyword?, definitionKey?, nodeBpmnId?, page?, pageSize?}`。

`data`：`{tasks:[{taskId,instanceId,nodeBpmnId,nodeName,definitionKey,definitionName,businessKey,formKey,formMode,formFields,bizTable,bizId,applicant,amount,claimable,createdAt}], total, page, pageSize}`。

### `POST /todos/initiated` | `/todos/cc` | `/todos/done`

body `{user?, keyword?, definitionKey?, nodeBpmnId?, state?, page?, pageSize?}`。`data`：`{tasks:[{taskId,instanceId,nodeBpmnId,nodeName,definitionKey,businessKey,state,currentNode,formKey,formMode,bizTable,bizId,applicant,amount,createdAt}], total, page, pageSize}`。

### `POST /todos/filters` — 筛选器 → `{definitions:[{key,name,nodes:[{id,name}]}]}`（仅 userTask 节点）

## 6.11 逐端点：表单绑定

### `POST /forms/query` → `{bindings:[form_binding]}`
### `POST /forms/save` — 存绑定

```jsonc
{ "formKey":"pay.review", "kind":"native",
  "nativePage":"portal.fi.pay-review", "nativeView":"content",
  "htmlPage":null, "bizTable":"t_pay", "domain":"fi","application":"gl","module":"pay",
  "file":null, "pkField":"id", "title":"付款复核", "workspaceNode":null }
```

→ `{formKey}`。`form_binding` = `{formKey,kind,nativePage,nativeView,htmlPage,bizTable,domain,application,module,file,pkField,title,workspaceNode}`。

### `POST /forms/detail`（body `{formKey}`）→ 单个 `form_binding` 或 `null`

## 6.12 逐端点：条件 / 决策 / 身份 / 组织 / 子流程绑定

这些在对应主题篇有完整示例，此处只列签名：

| 端点 | 请求 | 响应 data |
|------|------|-----------|
| `POST /conditions/eval` | `{expr, variables}` | `{expr, result, truthy}`；错误→业务错 |
| `POST /conditions/validate` | `{expr}` | `{valid}` 或 `{valid:false,error}` |
| `POST /conditions/functions` | — | `{functions:[{name,category,arity,desc}]}` |
| `POST /decisions/register` | `{table, updatedBy?}` | `{key, rules}`；校验不过→业务错 |
| `POST /decisions/list` | — | `{total, decisions:[…元数据]}` |
| `POST /decisions/detail` | `{key}` | 决策表全表 JSON |
| `POST /decisions/delete` | `{key}` | `{key, deleted:true}` |
| `POST /decisions/evaluate` | `{table, variables}` | `{matchedRules, outputs}` |
| `POST /identity/mode` | — | `{mode, editable}` |
| `POST /identity/list` | `{entity}` | `{items:[…]}` |
| `POST /identity/upsert` | `{entity, data}` | `{id}`；external 模式→业务错 |
| `POST /identity/delete` | `{entity, id}` | `{deleted}` |
| `POST /identity/users/roles` | `{userId, roleIds}` | `{userId, roleCount}` |
| `POST /orgs` | — | `{orgs:[{id,name,parentId,path}]}` |
| `POST /subflow-bindings/save` | `{calledKey, dimKey?, dimValue?, targetKey, enabled}` | `{id}` |
| `POST /subflow-bindings/list` | `{calledKey}` | `{calledKey, bindings:[…]}` |
| `POST /subflow-bindings/delete` | `{id}` | `{deleted}` |

详见 [05](05-conditions-and-decisions.md)（条件/决策）、[04](04-organization-and-identity.md)（身份）、[03](03-subprocess.md)（子流程绑定/组织）。

## 6.13 逐端点：消息 / 抄送 / 定时器 / 用户

| 端点 | 请求 | 响应 data |
|------|------|-----------|
| `POST /messages/correlate` | `{messageName, instanceId?, correlationKey?, variables}` | `instance_view` |
| `POST /users` | `{keyword?, limit?}` | `{users:[{id,name}]}` |
| `POST /cc` | `{user, unread?}` | `{cc:[{id,instanceId,businessKey,definitionKey,nodeBpmnId,reason,read,createdAt}]}` |
| `POST /cc/read` | `{ccId}` | `{ok}` |
| `POST /timers/trigger` | — | `{firedCount, fired:[{instanceId,boundaryBpmnId,cancelActivity,instanceState}]}` |

## 6.14 逐端点：统计 / 监控

### `POST /stats` — 聚合大盘（无 body，子查询失败降级为 0）

```jsonc
{ "overview":{ "totalInstances","activeInstances","totalTasks","openTasks","doneTasks",
               "totalDefinitions","distinctUsers","pendingTimers" },
  "instancesByState":[{label,value}], "byDefinition":[…], "topAssignees":[…],
  "timeline":[…], "byOrg":[…], "nodeBottleneck":[…], "performance":[…],
  "archive":{ "hiInstances","hiTasks","avgInstanceSecs","avgTaskSecs" },
  "collaboration":{ "cc","comments","delegations","subprocesses","multiInstance" },
  "runtime":{ "tenant","dbId","engine":"cmx-flow" } }
```

### `POST /analytics/node-timing` — 节点耗时

body `{definitionKey?, slaSecs?}`（slaSecs 默认 86400）。`data`：`{slaSecs, definitionKey, totalTasks, slaBreachedTotal, nodes:[{node,name,cnt,avg_ms,max_ms,min_ms,sla_breached}]}`。

### `POST /stats/detail` — 下钻

body `{dim, key?, limit?}`。`dim` 白名单：`instanceState | definition | instances | assignee | openTasks | doneTasks | tasks | timelineDay | definitions | users | cc | comment | delegation | subprocess | multiInstance | org | node | hiInstance | hiTask | performance | timer`。未知 dim → 业务错。`limit` 夹在 [1,1000] 默认 200。`data`：`{dim, key, title, count, rows:[…]}`。

### `POST /clients` — 客户端遥测（监控用）

监控与运维详见 [09](09-operations-and-admin.md)；SSE 见 [08](08-external-integration.md)。

## 6.15 OpenAPI / Swagger

- Swagger UI：`GET /api/flow/v1/docs`（免认证）。
- 规范 JSON：`GET /api/flow/v1/openapi.json`（免认证）。

OpenAPI 由 `route_defs` 路由表**单一真源派生，全量覆盖 129 条端点**（含 v1 专属）——每条带 method / tag / 摘要 / body 字段提示。新增路由漏登文档会被 `api_contract::openapi_covers_all_routes` 单测拦截。

## 6.16 curl 端到端最小闭环

```bash
BASE=http://127.0.0.1:8091/api/flow/v1

# 发起
IID=$(curl -s -X POST $BASE/instances/start -H 'Content-Type: application/json' \
  -d '{"definitionKey":"credit_approval","variables":{"applicant":"张三","amount":80000}}' \
  | jq -r '.data.id')

# 查我的待办拿 taskId（credit_approval 首个 userTask assignee=经理）
TID=$(curl -s -X POST $BASE/tasks/my -H 'Content-Type: application/json' \
  -d '{"assignee":"经理"}' | jq -r '.data.tasks[0].taskId')

# 办结（同意）
curl -s -X POST $BASE/tasks/complete -H 'Content-Type: application/json' \
  -d "{\"taskId\":\"$TID\",\"instanceId\":\"$IID\",\"comment\":\"同意\"}" | jq '.data.state'

# 看实例详情
curl -s -X POST $BASE/instances/detail -H 'Content-Type: application/json' \
  -d "{\"id\":\"$IID\"}" | jq '.data | {state, openTasks: [.openTasks[].name]}'
```

---

上一篇 ← [05 分支条件与决策表](05-conditions-and-decisions.md) ｜ 下一篇 → [07 任务操作：提交/回退/取回/转签](07-task-operations.md)
