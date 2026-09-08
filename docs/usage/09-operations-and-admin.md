# 09 · 运维与管理

本篇面向**运维/管理员**：流程卡住怎么办、异常怎么恢复、如何人工干预（挂起/恢复/跳转/改变量/取消）、定时器如何推进、统计与监控。所有实例干预动作返回最新 `instance_view`（见 [06 §6.6](06-rest-api-reference.md)）。

## 9.1 运维动作全景

| 动作 | 端点 | 用途 | 台账 |
|------|------|------|------|
| 挂起 | `POST /instances/suspend`（body `{id}`） | 暂停实例，冻结所有办理 | — |
| 恢复 | `POST /instances/resume`（body `{id}`） | 解冻 | — |
| 跳转 | `POST /instances/jump`（body `{id, targetBpmnId}`） | 把令牌强制拉到某 userTask | `JUMP` |
| 改变量 | `POST /instances/set-variables`（body `{id, variables}`） | 修正实例变量（不推进） | — |
| 重试异常 | `POST /instances/retry-incident`（body `{id}`） | serviceTask 失败后重跑 | — |
| 取消 | `POST /instances/cancel`（body `{id, reason?}`） | 撤单/终止 | — |

内置**流程运维台**（`portal.flow.ops-console`）：explorer 实例列表（异常高亮）、content 详情 + 干预工具条、property 异常明细 + 流转台账。

## 9.2 挂起 / 恢复

临时冻结实例（如排查问题、等外部条件）：

```bash
# 挂起 → 实例 SUSPENDED，所有办理动作被拒
curl -X POST http://127.0.0.1:8091/api/flow/v1/instances/<iid>/suspend

# 恢复 → ACTIVE，可继续办理
curl -X POST http://127.0.0.1:8091/api/flow/v1/instances/<iid>/resume
```

语义（对齐 A7 测试）：

- 挂起：`ACTIVE → SUSPENDED`，令牌/任务保留；挂起态办结任务报错。
- 恢复：`SUSPENDED → ACTIVE`，然后推进任何 `Active` 令牌。
- **幂等**：恢复未挂起的实例无操作；重复挂起无害。

## 9.3 跳转 jump（强制改变令牌位置）

管理员把令牌强制移到某个 userTask（跳过/回退若干环节）：

```bash
curl -X POST http://127.0.0.1:8091/api/flow/v1/instances/<iid>/jump \
  -H 'Content-Type: application/json' \
  -d '{"targetBpmnId":"fin", "reason":"运维跳过经理环节"}'
```

请求（camelCase）：`{targetBpmnId, reason?}`。

语义（对齐 A7 测试）：

- 目标**必须是 userTask**（跳到 endEvent/不存在节点 → 报错）。
- 作废所有未完成任务、清候选人/定时器作业、收口多实例域、结束所有非目标令牌，把第一个非 ended 令牌移到目标 `Active`，`run_to_wait`。
- 记 `JUMP` 台账（发起人记为 `admin`）。
- 仅 `Active` 实例可跳（否则 `TaskNotActionable`）。
- 简化：单主令牌跳转。

> 跳转是「大锤」——会作废现有待办、重排令牌。日常「打回上一步」用 [07](07-task-operations.md) 的 reject（更精细、留 REJECT 台账、走正常回退语义）。

## 9.4 改变量 set-variables

修正实例变量而不推进流程（配合重试异常用）：

```bash
curl -X POST http://127.0.0.1:8091/api/flow/v1/instances/<iid>/set-variables \
  -H 'Content-Type: application/json' \
  -d '{"variables":{"amount":75000,"fixed":true}}'
```

请求（camelCase）：`{variables}`（必填）。语义：合入变量（同名覆盖），保存。**不推进令牌**——安全的最小干预。

## 9.5 Incident：serviceTask 失败的安全网

serviceTask 的 delegate 失败时，引擎**不终止流程、不丢实例**，而是把该令牌挂在 `INCIDENT` 态，等人工修复重试。这是生产可用性硬门槛。

### 机制（对齐 H2 测试）

```
serviceTask delegate 返回 Err
  → 令牌转 INCIDENT（停在故障节点）
  → 实例仍 ACTIVE（其它分支照常跑，整个运行不中止）
  → 原因 + 重试次数记进实例变量 __incident
      __incident = { "<节点bpmn_id>": { "reason": "外部依赖不可用", "retries": 1 } }
```

- 实例详情里 `hasIncident:true`，`incidents:[{nodeBpmnId, reason, retries, since}]`。
- `retry_incident` 重跑：仍失败 → 重试次数累加、仍 Incident；修好（如改数据）→ 令牌越过故障节点继续到下一等待态。
- 成功执行时清除该节点的 incident 痕迹（`__incident` 里对应键移除）。

> 数据准确性说明：`__incident` 实际形状是 `{reason, retries}`（源码注释里提到的 `lastAt` 字段实际不存在）。

### 审批相关 reason 前缀（P0）

审批定义抽离后，提交闸/空审批人产生的 Incident，`reason` 带分类前缀——告警与自动重试按前缀区分处置方式：

| 前缀 | 含义 | 恢复方式 |
|------|------|---------|
| `config_missing:` | 配置缺失（如空审批人策略 = ASSIGN 但未配有效兜底人）。**自动重试应排除**——`[flow] incident_auto_retry_secs` 的自动重试已内置排除该前缀 | 审批定义工作台补配 → `retry-incident` |
| `resolve_empty:` | 审批对象解析为空（如角色无人、组织无领导；emptyPolicy=INCIDENT） | 修组织/身份数据 → `retry-incident` 恢复（自动重试保留该类，数据修复后可自愈） |

### 重试

```bash
# 不改数据直接重试（仍失败则 retries+1）
curl -X POST http://127.0.0.1:8091/api/flow/v1/instances/<iid>/retry-incident \
  -H 'Content-Type: application/json' -d '{"variables":{}}'

# 修正数据后重试（成功 → 越过故障节点继续）
curl -X POST http://127.0.0.1:8091/api/flow/v1/instances/<iid>/retry-incident \
  -H 'Content-Type: application/json' -d '{"variables":{"fixed":true}}'
```

请求（camelCase）：`{variables}`（合入的修正变量）。语义：合入变量 → 把**所有** `INCIDENT` 令牌翻回 `Active` → 重跑 `run_to_wait`。无 incident 令牌时幂等无操作。

### 典型运维流程

```
1. 大盘/运维台发现异常实例（hasIncident:true）
2. 看 incidents[].reason 定位故障（如「外部依赖不可用」）
3. 修外部依赖，或用 set-variables 修正数据
4. retry-incident 重试 → 恢复推进
5. 仍失败则看 retries 累加，继续排查
```

## 9.6 取消 / 撤单

终止实例：

```bash
curl -X POST http://127.0.0.1:8091/api/flow/v1/instances/<iid>/cancel \
  -H 'Content-Type: application/json' -d '{"reason":"申请人撤回"}'
```

请求：`{reason?}`（snake 无关，键 `reason`）。语义：结束所有非 ended 令牌、作废未完成任务（保留已完成供归档）、收口多实例域、清作业/候选人，记 `_cancelReason` 变量，实例转 `TERMINATED` + `ended_at`，同事务归档到 HI 表。已是终态则幂等。

## 9.7 定时器推进

引擎**无后台线程**，边界定时器（见 [02 §2.10](02-process-definition.md)）靠宿主推进：

- **自动**：`cmx-flow-server` 内建 poller，每 5 秒调一次 `trigger_due_timers`，跨所有租户运行时扫描到期作业。
- **手动**：立即触发（免等 5 秒轮询）：

```bash
curl -X POST http://127.0.0.1:8091/api/flow/v1/timers/trigger
# → {code:0, data:{firedCount:1, fired:[{instanceId,boundaryBpmnId,cancelActivity,instanceState}]}}
```

语义：`clock.now()` → 扫 `due_at <= now` 的作业（按 due_at 索引跨实例）→ 逐个触发：

- **中断型**（cancelActivity=true）：作废宿主令牌的待办、删其全部定时器作业、令牌移到边界节点。
- **非中断型**（false）：只删本作业，在边界节点起一个旁路 `Active` 令牌（parent=宿主令牌），宿主继续等。

令牌离开宿主（办结/取消/被中断）即撤销其定时器作业。

## 9.8 统计大盘

`POST /api/flow/v1/stats`（无 body）一次聚合全景（子查询失败降级为 0，保证总能出盘）：

```bash
curl http://127.0.0.1:8091/api/flow/v1/stats
```

`data` 结构：

| 分组 | 字段 |
|------|------|
| `overview` | totalInstances / activeInstances / totalTasks / openTasks / doneTasks / totalDefinitions / distinctUsers / pendingTimers |
| 分布数组 | instancesByState / byDefinition / topAssignees / timeline / byOrg / nodeBottleneck / performance（各 `[{label,value}]`） |
| `archive` | hiInstances / hiTasks / avgInstanceSecs / avgTaskSecs |
| `collaboration` | cc / comments / delegations / subprocesses / multiInstance |
| `runtime` | tenant / dbId / engine |

`cmx-flow-server` 根路径 `/`（免认证）是**内置监控大盘**（自包含单页，5 秒轮询 `/stats`，light/dark 双主题、环图/折线/榜单/KPI）。

## 9.9 下钻与节点耗时

### 统计下钻

```bash
curl 'http://127.0.0.1:8091/api/flow/v1/stats/detail?dim=definition&key=credit_approval&limit=50'
```

query（⚠ snake：`dim`/`key`/`limit`）。`dim` 白名单：`instanceState | definition | instances | assignee | openTasks | doneTasks | tasks | timelineDay | definitions | users | cc | comment | delegation | subprocess | multiInstance | org | node | hiInstance | hiTask | performance | timer`。`limit` 夹 [1,1000] 默认 200。→ `{dim, key, title, count, rows:[…]}`。

### 节点耗时分析（找瓶颈 / SLA 超时）

```bash
curl 'http://127.0.0.1:8091/api/flow/v1/analytics/node-timing?definitionKey=credit_approval&slaSecs=86400'
```

query（camelCase）：`{definitionKey?, slaSecs?}`（默认 86400=1天）。→ `{slaSecs, definitionKey, totalTasks, slaBreachedTotal, nodes:[{node,name,cnt,avg_ms,max_ms,min_ms,sla_breached}]}`。用于识别哪个环节办理最慢、多少超 SLA。

## 9.10 技术监控 `/_mon`

chassis 自带技术监控（免认证）：

| 端点 | 内容 |
|------|------|
| `GET /_mon` | 技术监控页（系统内存/CPU/load/网络/磁盘 + DB 池 + 请求遥测） |
| `GET /_mon/tech-stats` | 技术指标 JSON |
| `GET /_mon/deps` | 依赖拓扑（flow 是单个内嵌依赖 `{key:"flow", mode:"embedded", proxiable:true}`） |
| `POST /api/flow/v1/clients` | 客户端遥测（业务侧） |

## 9.10b Prometheus 指标 `GET /api/flow/ops/metrics`（013）

ops 域暴露 Prometheus 文本格式指标（抓取不会 500——DB 不可达时计数类照常、快照类回 0）：

| 指标 | 类型 | 含义 |
|------|------|------|
| `cmx_flow_business_errors_total` | counter | **全站业务失败数**（HTTP 200 + 信封 code=1；业务错误统一经 `resp::biz_err` 构造打点，R2 起为全站口径。⚠️ `engine_err`/`def_err` 兜底映射把引擎/持久化技术错误也计入——DB 抖动会推高计数，告警时结合 5xx 与 DB 侧指标判别） |
| `cmx_flow_outbox_insert_errors_total` | counter | 事件投递行入队失败次数 |
| `cmx_flow_emit_no_match_total` | counter | 事件零订阅命中次数（活跃订阅者存在但无规则命中） |
| `cmx_flow_emit_null_defkey_total` | counter | 事件缺 definitionKey 次数 |
| `cmx_flow_side_effect_errors_total` | counter | 旁路写失败次数（留痕/补偿） |
| `cmx_flow_instances_running` | gauge | 运行中实例数 |
| `cmx_flow_incidents_open` | gauge | OPEN incident 数 |
| `cmx_flow_deadletter_jobs` | gauge | 异步作业死信数 |
| `cmx_flow_delivery_*` | gauge | 事件投递行分状态存量 |

**告警姿势（重点：业务错误是 HTTP 200）**——请求遥测中间件只采 HTTP 状态码，业务失败
（信封 `code=1`）在状态码维度**计为成功**，不能用 5xx 告警兜住：

```promql
# 全站业务失败速率（business_errors 是 counter，用 increase 求速率）
increase(cmx_flow_business_errors_total[5m]) > 20
# 旁路写失败（留痕/补偿链路）即报
increase(cmx_flow_side_effect_errors_total[5m]) > 0
# 投递链路健康
increase(cmx_flow_outbox_insert_errors_total[5m]) > 10
```

注意：计数器为**进程内 AtomicU64**——多副本部署时各副本独立计数，Prometheus 侧按
instance 求和聚合（R4 多副本专项前的现状口径）。

**多副本聚合姿势**（R4.5 定稿，2026-09-03）——指标分两类，聚合方式不同：

| 类别 | 指标 | Prometheus 聚合 |
|------|------|----------------|
| **counter**（进程内累计，各副本独立计数） | `*_total` 全系 | **按 instance 求和**：`sum(rate(cmx_flow_business_errors_total[5m]))` |
| **gauge**（全库存量快照，各副本查同一 DB 值相同） | `instances_running` / `incidents_open` / `deadletter_jobs` / `delivery_*` | **不可求和**（求和按副本数翻倍虚高）——取 `max by (job)`（任一副本即可，DB 瞬时差异下 max 最稳） |

```promql
# gauge 示例：集群 OPEN incident 总量（不是各副本之和——每副本报的都是全库值）
max(cmx_flow_incidents_open)
```

**incident 自动重试多副本抢占**（R4.5，技术债 008④）：`[flow] incident_auto_retry_secs`
启用自动重试后，多副本部署下每实例重试前经 `cmx_flow_incident.locked_by/lock_expires_at`
条件 UPDATE 抢租约（60s）——同一实例同时只有一个副本在 retry（否则 delegate 外部副作用会被
重复执行）；CAS 冲突（另一操作在推进）保留租约到过期，真实失败立即释放；节点崩溃后租约自然
过期可重抢。手动 `POST /instances/retry-incident` **不参与抢占**（人工语义优先，并发由 store
层 CAS 409 兜底）。

## 9.11 崩溃恢复

「等待态即提交点」保证崩溃安全：

- 每个等待态对应一次 `save_snapshot`，进程重启后从库装载聚合，用同一套推进代码继续。
- 令牌记 `node_bpmn_id`（稳定锚点），非内存下标——重启后位置精确。
- 定时器作业随聚合持久化，重启后不丢；多实例计数、子流程父子链、候选池、转签台账全部落库。
- 重启时 flow-server 的 `engine` 钩子重新装载已发布定义、重建定时器 poller。

无需额外操作——重启即恢复。

## 9.12 运维动作与令牌关系速记

```
suspend/resume  ──► 冻结/解冻，不动令牌位置
jump            ──► 令牌强制到目标 userTask（作废现有待办，大锤）
set-variables   ──► 改变量，不动令牌
retry-incident  ──► INCIDENT 令牌翻回 Active 重跑
cancel          ──► 所有令牌结束，实例 TERMINATED
timers/trigger  ──► 推进到期定时器（中断型移令牌/非中断型起旁路令牌）
```

## 9.13 常见运维问答

| 现象 | 排查 |
|------|------|
| 实例卡住不动 | 看 `tokens[].state`：`WAITING`=等办理；`INCIDENT`=serviceTask 失败（看 `incidents`）；`WAITING_MESSAGE`=等外部消息（`correlate`）；`WAITING_SUBFLOW`=等子流程（看 children） |
| serviceTask 一直失败 | `incidents[].reason` 定位；修依赖或 `set-variables` 后 `retry-incident` |
| 定时器不触发 | 确认 poller 在跑（日志）或手动 `POST /timers/trigger`；检查 `jobs[].dueAt` |
| 发起报 `ApprovalGateMissing`（400） | 审批定义没配全：msg 已列全缺失节点清单，去「流程管理 → 审批定义」工作台补配（发起前可用 `POST /approval-defs/startable` 预检，见 [06 §6.8](06-rest-api-reference.md)） |
| 审批人为空 | P0 起按节点 `emptyPolicy` 处置：INCIDENT 停故障态（reason 带 `resolve_empty:` / `config_missing:` 前缀，见 §9.5）/ AUTO_PASS 留痕 / ASSIGN 转兜底人；查该组织审批定义配置与身份数据（见 [04 §4.10](04-organization-and-identity.md)） |
| 审批定义改了没生效 | 流程级保存即激活；但**组织祖先链有 TTL 60s 缓存**——组织树变更后继承关系传播 ≤60s |
| 已办里出现「已作废」任务 | P0 统一作废口径：`delegationState=CANCELED` 保留行（或签收口/减签/驳回否决/管理员/撤回/终止），见 [07 §7.13](07-task-operations.md) |
| 网关走错分支 | 用 `/conditions/eval` 代入实例变量试算条件（见 [05](05-conditions-and-decisions.md)） |
| 想跳过某环节 | 单实例用 `jump`；批量/结构性改动应改定义重发布 |

---

上一篇 ← [08 外部系统集成](08-external-integration.md) ｜ 下一篇 → [10 流程变量声明](10-variable-declaration.md)

## 9.14 事件订阅与投递管理（20260902 重构终态：订阅者 + 订阅规则 + outbox 租约投递）

生命周期事件的出站投递支持**订阅入库 + 管理页面**（门户菜单「事件订阅管理 / 投递记录」，
源码 `flow/event-subscription-manager.js` / `event-delivery-monitor.js`）：每订阅者独立目标/
独立密钥、**订阅规则匹配**（规则内 事件类型 × 流程分组 × definitionKey glob 三维 AND、跨规则
OR、数组序首个命中；三维全空 = 网关形态匹配全部）、投递持久化（重启不丢）、死信可查可重发
可处置。以下为 REST/curl 运维形态（全部 POST + JSON body，无 Path Variable；写端点在 auth
中间件未生效时 fail-close 拒绝）。

### 端点速查（前缀 `/api/flow/v1`）

| 端点 | 说明 |
|------|------|
| `POST /event-subscribers/query` | 订阅者分页（keyword/channel/active 过滤；secret 掩码） |
| `GET  /event-subscribers/detail?id=` | 订阅者详情（secret 掩码） |
| `POST /event-subscribers/save` | 新建/更新（rules 整体校验；secret 留空或回传掩码 = 沿用旧值） |
| `POST /event-subscribers/delete` | 删除（**仅停用态且无待投/投递中/死信行**可物理删） |
| `POST /event-subscribers/set-active` | 启停（停用即不再生成新投递行；存量行仍投） |
| `POST /event-subscribers/test` | 测试投递（真实投递 + 审计行，10s 超时；**不校验规则**） |
| `GET  /event-subscribers/channels` | 可用通道及 channel_config schema |
| `POST /event-subscribers/rules/preview` | 规则集 → 命中定义清单（按定义表实数据权威演算） |
| `POST /event-subscribers/rebuild` | 缺行补发（扫终态实例事件按规则重放，支持 since/until 窗口） |
| `POST /event-deliveries/query` | 投递流水分页（subscriberId/state/channel/definitionKey/matchedRule） |
| `POST /event-deliveries/stats` | 投递统计 KPI（时间窗 + emit 侧计数） |
| `POST /event-deliveries/retry` | 死信重发（DEAD / 租约过期 IN_FLIGHT → PENDING，attempts 归零） |
| `POST /event-deliveries/skip` | 死信处置（DEAD → SKIPPED 人工留痕） |
| `POST /event-deliveries/purge` | 清理终态行（DONE/SKIPPED；beforeDays 默认 7，可指定 state） |

### webhook 通道目标双模式（channel_config，二选一）

- `service_key`：服务目录键（`[service_rpc.services]` 登记，内部微服务可走注册发现）+
  `callback_path`（以 / 开头）拼回调路径——经 service_rpc 基座（鉴权/超时/重试/熔断）；
- `target_url`：完整推送 URL（http/https 含路径）**直连**——不经 service_rpc / 服务目录
  （外部系统订阅页自助接入，生产免改 toml）；`callback_path` 不生效；
- `secret`：HMAC-SHA256 共享密钥，每订阅独立（API 掩码回显，编辑留空 = 沿用旧值）。

### 示例 curl

```bash
BASE=http://127.0.0.1:8091/api/flow/v1
H='Content-Type: application/json'
AUTH='Authorization: Bearer <jwt>'   # 或 -H 'X-API-Key: <key>'

# 建订阅者（service_key 须在 [service_rpc.services] 目录登记；三维全空规则 = 订阅全部事件）
curl -s -X POST "$BASE/event-subscribers/save" -H "$H" -H "$AUTH" -d '{
  "name": "mdm 流程回调",
  "channel": "webhook",
  "channelConfig": { "service_key": "mdm", "callback_path": "/api/mdm/flow/callback", "secret": "<32位随机hex>" },
  "rules": [ { "name": "全部生命周期事件", "enabled": true, "eventTypes": [], "groupIds": [], "keyPatterns": [] } ],
  "active": true, "retryMax": 10
}'

# 规则命中预演（按定义表实数据演算；保存前核对规则配得对不对）
curl -s -X POST "$BASE/event-subscribers/rules/preview" -H "$H" -H "$AUTH" -d '{ "rules": [ { "name": "办结", "enabled": true, "eventTypes": ["instance.completed"], "groupIds": [], "keyPatterns": ["mdm_*"] } ] }'

# 测试投递（不校验规则，直达终态审计行；失败在 lastError/lastHttpStatus 留痕）
curl -s -X POST "$BASE/event-subscribers/test" -H "$H" -H "$AUTH" -d '{"id": 123}'

# 死信速查 → 重发 / 处置
curl -s -X POST "$BASE/event-deliveries/query" -H "$H" -H "$AUTH" \
  -d '{"state": "DEAD", "page": 1, "pageSize": 20}'
curl -s -X POST "$BASE/event-deliveries/retry" -H "$H" -H "$AUTH" -d '{"ids": [456]}'
curl -s -X POST "$BASE/event-deliveries/skip"  -H "$H" -H "$AUTH" -d '{"ids": [456]}'
```

### 投递口径（运维须知）

- **语义 at-least-once**：租约式抢占（多副本安全，逐行续租 + 持有者守卫）；发送方长停顿的
  异常窗口可能双投，接收方按 delivery_id 或业务键幂等（对接文档 08 §8.6.1）。
- **同订阅严格保序**：按落库序（seq）；某行退避等待会压住同订阅后续（有序优先），
  终态（DONE/DEAD/SKIPPED）不阻塞。
- **结果分类**：HTTP 408/429/5xx、超时、传输错误 → 退避重试（1s 起指数封顶 5min，
  retry_max 含首发默认 10，首发到死信约 9~14 分钟）；其余 4xx（含 401/403）→ 直达死信。
- **迁移/接入**：订阅以库中订阅表为唯一真源，新环境在管理页面 / REST 显式创建（curl 样例
  见 [08 §8.6](08-external-integration.md)）。legacy 内存链路、`FLOW_WEBHOOK_MODE` 与首启
  env 种子导入（`FLOW_WEBHOOK_TARGETS` / `FLOW_WEBHOOK_SIGNING_KEY`）均已删除（2026-09-02），
  outbox 为唯一投递链路、无回退开关。存量 `source='env'` 种子行照常工作，建议在管理页改配
  每订阅独立密钥并同步接收端。

## 9.15 审批定义运维（P0 抽离）

审批配置抽离为「流程 def_key × 组织 org_id」维度后的运维面（模型见 [04 §4.10](04-organization-and-identity.md)）：

- **覆盖面（coverage）与悬空对账**：入口在审批定义工作台（门户菜单「流程管理 → 审批定义」）**顶栏**——coverage 逐节点展示生效配置来源组织（`resolvedFromOrg`）；悬空对账列出组织已删除但配置残留的 `(defKey, orgId)`（组织树在 IAM 库、跨库无外键，悬空是合法状态，需人工处置或清理）。
- **`mi_scope.approval` 快照列**：多实例域创建时刻固化的 NodeApproval 配置快照（串行会签懒展开、并行域中断续展开从域快照取配置，不回查审批定义）——调试/审计用；存量域为 NULL（不支持懒展开恢复，需管理员跳转处理）。
- **`hi_task.delegation_state` 列**：统一作废口径的归档投影——作废任务 `completed=true + 'CANCELED'` 保留行随归档入历史（细分原因看 `task.canceled` 事件），已办中心可区分「真实办结」与「被作废」。
- **Incident 前缀与自动重试**：`config_missing:`（配置缺失）类不参与自动重试（见 §9.5）；`resolve_empty:` 类保留自动重试，组织数据修复后可自愈。
