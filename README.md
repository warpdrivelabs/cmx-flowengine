# cmx-flowengine —— 独立流程引擎微服务

从 cmx-container 抽出的**独立 Cargo workspace**，承载 cmx-flow 流程引擎与框架无关的全部 crate。目标：可独立部署、独立运行、独立升级、支持多租户的纯流程引擎微服务（身份/组织/表单外部化，前端一芯三壳）。

> 完整架构方案见 [`docs/standalone-microservice-design.html`](docs/standalone-microservice-design.html)（v2：身份/组织/表单外部化 + 一芯三壳 + headless 契约 + S0–S6 路线）。

## 现状：可独立部署的完整流程引擎

S0–S6 迁移里程碑已收敛完毕，本库当前是一个可直接部署运行的流程引擎微服务（主应用 `cmx-flow-server`，默认 :8091；平台 cmx-container 经 `cmx-flow-api` 适配层跨 workspace 引用）。能力面概览，细节以 `docs/usage/` 11 篇使用说明为准：

- **引擎内核**：BPMN 子集编译执行——用户 / 服务 / 业务规则任务，排他 / 并行 / 包容 / 事件四种网关，定时器 / 错误 / 消息的边界与中间捕获事件，调用活动（子流程维度路由），嵌入 + 事件子流程，多实例（会签 / 顺序）与完成条件；
- **审批操作**：同意 / 驳回（合法退回目标，可退发起人）/ 转办 / 委派 / 前后加签 / 抄送（已读未读）/ 催办 / 审批意见 / 发起人撤回 / 实例挂起恢复；
- **版本与迁移**：发布版本 +1、历史版本激活 / 删除、实例发起时 pin 版本、运行实例跨版本迁移（含干跑校验与 violation 清单）；
- **异步与容错**：定时器与异步作业均为租约抢占（SKIP LOCKED，多副本安全）、失败重试、死信队列 + 运维处置、Incident 台账 + 自动重试；
- **事件与集成**：SSE 实时推送（多副本经 Redis pubsub 桥）+ outbox 持久化外发（webhook HMAC-SHA256 / Kafka / RabbitMQ，指数退避，死信处置，订阅规则 glob）+ 外部 Worker SDK + 决策表（可外接 cmx-rulesengine）；
- **身份与多租户**：身份双模——内建 `fid_*` 六表或外接 IAM；租户 single / multi（db-per-tenant）；
- **可观测性**：实例运维台（令牌位置 / incident 高亮 / SSE 实时刷新）、节点时效分析（`/analytics/node-timing`）、Prometheus `/metrics`、设计态模拟试跑；
- **前端**：`web/ui-native/` 13 个原生页（设计 / 定义双工作台、待办中心、任务表单宿主、运维台、身份、表单注册、决策设计器、事件订阅与投递监控）。

### 能力边界（BPMN 支持子集）

编译器对未支持元素**显式报错**（`cmx-flow-bpmn` Unsupported），不静默降级：

- ✅ 支持：startEvent（普通 / 消息）、endEvent（含 terminate）、userTask / serviceTask / businessRuleTask、四类网关、timer / error / message 的 boundaryEvent 与 intermediateCatchEvent、callActivity、subProcess（嵌入 + 事件子流程）、multiInstance；
- ❌ 不支持：scriptTask / sendTask / receiveTask / manualTask、intermediateThrowEvent、complexGateway、信号事件（广播）、补偿事件、事务 / adHoc 子流程、subProcess 块级边界事件、定时 / 信号 / 错误启动事件（技术债 020 登记）。

> S0–S6 原始规划见 [`docs/standalone-microservice-design.html`](docs/standalone-microservice-design.html)；实际演进以本节与 `docs/usage/` 为准。

## crate 布局

```
crates/
  cmx-flow-model      引擎语义中立内核：ProcessDefinition IR + 运行态 DTO + 表达式 / 候选人语法 + RuntimeStore 契约（零 cmx 依赖）
  cmx-flow-bpmn       BPMN 2.0 XML → IR 编译器（支持子集之外的元素显式 Unsupported）
  cmx-flow-engine     令牌执行内核（等待态即提交点）+ delegate 注册表 + 实例迁移计划 + InMemoryStore
  cmx-flow-def        流程定义持久化（草稿 / 发布 / 版本 / 装载）
  cmx-flow-store-pg   RuntimeStore 的 PostgreSQL 实现 + IAM 候选人 resolver + 子流程组织 router
  cmx-flow-identity   可选内建身份模块（org / role / position / user 六表 + 解析，「身份双模」的内建半）
  cmx-flow-adapters   外部服务适配器：出站事件契约与投递通道（webhook / Kafka / RabbitMQ）+ HttpDelegate + 外接 IAM / 规则
  cmx-flow-app        平台中立应用层（「一芯」）：headless REST 全部路由 + 引擎装配 + outbox / SSE / 设计协作
  cmx-flow-server     独立微服务壳（cmx-web-chassis 装配：鉴权 / 多租户 / 托管 poller，:8091）
  cmx-flow-worker-sdk 外部作业 worker 客户端 SDK（async-jobs 抢占协议）
  cmx-flow-demo       自包含 axum 演示服务（独立可执行，内联 SPA，落 PG）
  cmx-flow-tests      引擎端到端测试（默认内存态，无外部依赖）
```

## 依赖策略

- **域内 flow crate**：纯 `path`。
- **基础设施**（`cmx-database-pg` / `cmx-core`）：以跨 workspace `path` 复用 cmx-container 的成员 crate——它们仍属 cmx-container workspace（对其根解析 `workspace=true` 与 `[patch.nora]`），故本库**无需 nora 私仓**、**不把 infra 纳入 members**。
- **外部 crate**：走 aliyun 镜像（见 `.cargo/config.toml`），版本与 cmx-container 根对齐以便 Cargo 合一。

> 因此：本库构建依赖 `../cmx-container/` 就在旁边（sibling 目录）。

## 快速开始

```bash
# 编译默认构建面（demo 不在内，需 cargo build -p cmx-flow-demo 显式构建）
cargo build

# 引擎测试（内存态，无需 PG）
cargo test -p cmx-flow-tests

# 独立运行 demo（需本地 PG；默认 fico + cmx 两库）
FICO_PG_URL=postgres://postgres:postgres@127.0.0.1:5432/fico \
DEMO_IAM_PG_URL=postgres://postgres:postgres@127.0.0.1:5432/cmx \
  cargo run -p cmx-flow-demo
# 浏览器打开 http://127.0.0.1:8090
```

## 数据读取约定（ZmcDataSet vs DataSet）

flow 读库时按「结果集的形态与去向」二选一，与 cmx-container 平台其它模块（DOC/DCT/RPT）保持一致——**不为统一而统一**：

- ✅ **用 `ZmcDataSet`**：当需要**对外返回一个业务行数据集**——把某表/视图的 N 行（可能很大）整体交给消费方。例：报表取数、单据列表二进制出口、给第三方的批量行导出。
  走 cmx-database-pg 的 `manager.query_sql_zmc(db_id, sql, dataset_id)`（或 `_with_datavalues` / `_stream_chunks` 流式），再 `encode_columnar_binary` 出列式 msgpack。这是驱动无关、零拷贝、可流式的出口（省 `DataValue` 拷贝 + msgpack + 峰值内存 O(单行)）。范例见 `cmx-doc` 的 `/api/doc/data.bin` 家族（`cmx-doc-api/src/handlers.rs` 的 `encode_columnar_binary`）与 `cmx-doc-store-pg/src/zmc_loader.rs`。背景见备忘 `cmx-rowsource-zmc`。

- ⬜ **保留 `DataSet`（`query_sql`）**：控制面的**小行读**——单行 → DTO、聚合快照装载、元数据/绑定查询、候选人解析。`ZmcDataSet` 是位置索引访问（`col_str(row,col)` / `get_i64(col)`），对「首行 → DTO」的小读反而更繁；这类读全平台（91 处）仍用 `query_sql` → `DataSet` 的按名取值（`row.get_by_name(schema, "col")`）。

> 现状：cmx-flowengine 当前**没有**「对外返回业务行数据集」的端点（待办/实例列表是手工投影成 `serde_json::Value` 的小结果），故全部读走 `DataSet`。**待真正新增数据集导出类端点时，按上面第一条用 ZmcDataSet 落地。**

