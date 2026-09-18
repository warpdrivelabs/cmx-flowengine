/*
 * cmx-flow 独立流程微服务 HTTP 服务器（方案 S0「flow-http 脱平台」）。
 *
 * 采用通用骨架 cmx-web-chassis：与 report-server / mdm-server 同一套启动/日志/中间件/优雅关闭/
 * banner。main 只填 ServiceSpec——flow 路由 + 两个启动钩子（注册数据源、起引擎定时器 poller）+
 * flow 专属 banner/配色，交 chassis::run 装配。零 cmx-api 依赖。
 *
 * 配置（flow-server.toml，路径由 CONFIG_FILE 指定；[server] 框架键 env 覆盖 SERVER__*，与 ConfigManager `__` 约定同名）：
 *   [server] host/port/log_dir/log_level/graceful_timeout_secs（默认 0.0.0.0:8091）
 *   [[databases]] 标准数据源段 ×2（fico-db=运行态+定义库 default=true；primary=IAM 候选人/组织库；
 *   缺段/缺库启动失败，无内置 URL 兜底）
 *   [auth] 段 → cmx-flow-app 认证中间件 ConfigManager 直读（env 覆盖 AUTH__*）
 *   适配器仍走 env：FLOW_IDENTITY_MODE / FLOW_SUBFLOW_MODE / FLOW_DELEGATE_MODE + *_URL（S1）
 *
 * 用法：
 *   cargo run -p cmx-flow-server   # 读 cwd 的 flow-server.toml（或 CONFIG_FILE 指定）
 *   curl -X POST http://127.0.0.1:8091/api/flow/definitions/list
 */

use cmx_flow_app::openapi::openapi_seed;
use cmx_flow_app::{
    FlowCoreModule, FlowV1Module, FlowError, IAM_DB_ID, ModuleSet, spawn_async_job_poller,
    spawn_timer_poller,
};
use cmx_form::serve::{FormPagesModule, PageServeConfig};
use cmx_web_chassis::{BannerSpec, ChassisConfig, ServiceSpec, run};
use utoipa_swagger_ui::SwaggerUi;

/// flow 专属字符画（MEGA FLOW，区别于平台/默认 banner）。
const FLOW_ART: &str = r#"
███╗   ███╗███████╗ ██████╗  █████╗     ███████╗██╗      ██████╗ ██╗    ██╗
████╗ ████║██╔════╝██╔════╝ ██╔══██╗    ██╔════╝██║     ██╔═══██╗██║    ██║
██╔████╔██║█████╗  ██║  ███╗███████║    █████╗  ██║     ██║   ██║██║ █╗ ██║
██║╚██╔╝██║██╔══╝  ██║   ██║██╔══██║    ██╔══╝  ██║     ██║   ██║██║███╗██║
██║ ╚═╝ ██║███████╗╚██████╔╝██║  ██║    ██║     ███████╗╚██████╔╝╚███╔███╔╝
╚═╝     ╚═╝╚══════╝ ╚═════╝ ╚═╝  ╚═╝    ╚═╝     ╚══════╝ ╚═════╝  ╚══╝╚══╝
"#;

#[tokio::main]
async fn main() -> cmx_web_chassis::Result<()> {
    // 统一启动契约（与门户 cmx-platform-app 一致）：自动读 cwd 的 .env（CONFIG_FILE 等）。
    // 必须在 ChassisConfig::load / init_infra（都读 env）之前，故置于 main 首行。
    dotenvy::dotenv().ok();

    // 基础设施装配（与门户 run_platform 同一制度）：本地 toml ← Nacos 远程配置中心 ← env
    // 三源 ConfigManager + 注册中心客户端（自注册 + 实例缓存 + 30s 服务列表同步）。开关默认
    // 全关（未开 NACOS_ENABLED 时走 Mock，纯本地 toml+env，行为与接入前一致）；开启后
    // create 阶段强依赖 Nacos 可达，失败即中止启动（register 阶段失败仅 warn）。
    cmx_service_base::init_infra()
        .await
        .map_err(|e| cmx_web_chassis::ChassisError::Config(format!("基础设施初始化失败: {e}")))?;

    // 框架级配置：[server] 段 + SERVER__* env 覆盖（与 ConfigManager `__` 约定同名）+ 可选 flow-server.toml，默认端口 8091。
    let mut cfg = ChassisConfig::load("flow", "flow-server.toml");
    if std::env::var("SERVER__PORT").is_err() && cfg.port == 8080 {
        cfg.port = 8091; // 未显式配端口时用 flow 默认（避开平台 8080 / demo 8090）。
    }

    // flow 专属 banner：青绿 → 蓝 渐变。
    let banner = BannerSpec::defaults("flow")
        .art(FLOW_ART)
        .tagline("  MEGA Flow · 流程引擎微服务 · cmx-web-chassis ")
        .stops(vec![(0, 230, 170), (0, 140, 255), (90, 90, 255)]);

    // 路由（S3 headless + 监控大盘）——bin 组合根：
    //   - 根路径 /  → 引擎监控大盘 HTML（自包含单页，轮询 /api/flow/v1/stats）。
    //   - v1 正式契约 /api/flow/v1/*（含 SSE /events、/stats）+ 旧 /api/flow/*（兼容并存），二者经认证中间件。
    //   - OpenAPI 文档 /api/flow/v1/openapi.json + swagger UI /api/flow/v1/docs（**免认证**，公开文档）。
    // 模块化装配（authed / open 双切片）见 [`build_app_router`]，与路由契约测试共用。
    let app_router = build_app_router();

    // 通用技术监控（chassis 默认在 /_mon 挂技术页 + 起系统采样器）：这里注入 flow 的身份读取器，
    // 好让请求遥测面板显示租户/用户/角色（读 tenant.rs 的 task_local scope；不在 scope 时匿名）。
    // 业务监控（/）与技术监控（/_mon）由此分立：前者流程域指标，后者系统/DB/请求域指标。
    cmx_web_monitor::set_service_name("cmx-flow 流程引擎");
    cmx_web_monitor::set_identity_provider(cmx_flow_app::identity_snapshot);
    // 拓扑来源：独立 flow-server 自身即引擎，流程能力为「进程内内嵌」（无下游反代）。
    cmx_web_monitor::set_topology_provider(|| {
        vec![cmx_web_monitor::ServiceDep {
            key: "flow".into(),
            label: "流程引擎".into(),
            mode: "embedded".into(),
            target: None,
            proxiable: true,
        }]
    });

    let spec = ServiceSpec::<()>::new("flow", cfg)
        .banner(banner)
        .nest_api(false) // 已自行 nest /api，避免 chassis 再包一层。
        .router(app_router)
        .state(())
        // 钩子① 注册数据源——平台封装：BaseConfig（标准 [[databases]] 段，ConfigManager 三源
        // 合并）+ 共享注册原语 register_pg_datasources。要求有 default 库 + fico-db/primary
        // 两个 db_id 齐备（引擎单例按常量寻址）；缺段/缺库启动失败（无内置 URL 兜底）。
        // 注册建池即首连验证——库不可达同样终止启动（fail-fast）。
        .init("datasources", |_meta| {
            Box::pin(async {
                // 004 小项 fail-fast：auth.mode 缺失/非法在启动期即失败（无鉴权必须是显式 off）。
                cmx_flow_app::auth_config_warmup();
                let base = cmx_service_base::BaseConfig::from_config_manager()
                    .map_err(|e| anyhow::anyhow!("读取 [[databases]] 配置失败: {e}"))?;
                // 005 短期：运行态库 db_id 配置化（flow.db_id，缺省 fico-db）——校验随配置值走。
                // DatasourceRules 要求 &'static——启动期一次性值 Box::leak（进程生命周期等价）。
                let flow_db_id: &'static str = Box::leak(
                    cmx_flow_app::default_flow_db_id().to_string().into_boxed_str(),
                );
                let required_db_ids: &'static [&'static str] =
                    Box::leak(vec![flow_db_id, IAM_DB_ID].into_boxed_slice());
                cmx_service_base::validate_databases(
                    &base.databases,
                    &cmx_service_base::DatasourceRules {
                        required_db_ids,
                        require_default: true,
                        require_biz: false,
                    },
                )
                .map_err(|e| anyhow::anyhow!("数据源校验失败（需 db_id=\"{flow_db_id}\"(default) + \"{IAM_DB_ID}\" 两库）: {e}"))?;
                let ids: Vec<&str> = base.databases.iter().map(|d| d.db_id.as_str()).collect();
                cmx_service_base::register_pg_datasources(&base.databases)
                    .await
                    .map_err(|e| anyhow::anyhow!("注册数据源失败: {e}"))?;
                tracing::info!(
                    databases = ?ids,
                    flow_db_id = cmx_flow_app::default_flow_db_id(),
                    "✅ 流程引擎 tokio-pg 数据源已注册（[[databases]] 配置驱动）"
                );
                Ok(())
            })
        })
        // 钩子①b R4.2 多副本缓存：[redis] 已配置 → init_cache（有界重试，穷尽终止启动）+
        // 失效频道订阅 + 定义/决策指纹轮询兜底；未配置 → 单副本模式（零行为变化，轮询
        // 按 flow.def_cache_ttl_secs 显式配置决定是否启用）。在数据源之后、引擎之前——
        // 订阅回调 flow_for_tenant 懒建运行时（OnceCell 单飞），与 engine 钩子并发安全。
        .init("cache", |_meta| {
            Box::pin(async {
                cmx_flow_app::def_invalidate::init_flow_cache()
                    .await
                    .map_err(|e| anyhow::anyhow!("Redis 缓存初始化失败: {e}"))?;
                Ok(())
            })
        })
        // 钩子② 起定时器 poller（内部 flow() 构建引擎单例：建表 + 注入 resolver/router +
        // 装载定义）与异步 Job 执行器（SKIP LOCKED 集群安全）。DB 不可达已在钩子① 探活
        // fail-fast；此处失败（建表/装载等）同样终止启动——带病启动端点只会全返错。
        .init("engine", |_meta| {
            Box::pin(async {
                spawn_timer_poller()
                    .await
                    .map_err(|e| anyhow::anyhow!("流程引擎初始化失败: {e}"))?;
                spawn_async_job_poller()
                    .await
                    .map_err(|e| anyhow::anyhow!("异步 Job 执行器启动失败: {e}"))?;
                cmx_flow_app::spawn_event_delivery_poller()
                    .await
                    .map_err(|e| anyhow::anyhow!("事件投递 poller 启动失败: {e}"))?;
                cmx_flow_app::spawn_delivery_retention()
                    .await
                    .map_err(|e| anyhow::anyhow!("运行态 retention 清理启动失败: {e}"))?;
                cmx_flow_app::spawn_incident_retry()
                    .await
                    .map_err(|e| anyhow::anyhow!("incident 自动重试启动失败: {e}"))?;
                Ok(())
            })
        });

    let result = run(spec).await;
    // serve 结束（收到关闭信号或自然退出）：注销注册中心实例后再返回——不用 `?` 提前返回，
    // 否则 Err 路径会跳过注销（实例要等 Nacos 心跳超时才摘除）。
    cmx_service_base::shutdown_infra().await;
    result
}

// ============================================================================
// bin 组合根装配（模块化）
// ============================================================================

/// authed 切片：flow 业务路由（v1 正式契约 + 旧兼容契约，同 inner 表双前缀）。
///
/// 模块清单（**唯一装配真源**）：路由 `fold()` 与文档 `merged_openapi()` 同源驱动——
/// 新增路由模块只改此处一处，去重守卫 + 文档聚合自动跟随。
fn build_modules() -> ModuleSet<()> {
    ModuleSet::<()>::new(vec![])
        // v1 在前、旧前缀在后：与改造前 `flow_routes_v1().merge(flow_routes())` 顺序一致。
        .with(Box::new(FlowV1Module))
        .with(Box::new(FlowCoreModule))
}

/// 返回**未加层**的路由器——main 按现状序「observe（内）→ auth（外）」加层；路由契约
/// 测试直接探测本函数（auth 中间件包裹整个路由器、对无凭证请求统一 401，会掩盖
/// 405/404 区分，故探测须在加层前）。
fn build_authed_router() -> axum::Router {
    build_modules().fold()
}

/// open 切片：前端页只读投递（native + html），免认证。
///
/// 流程微服务自持自己的 3 native + 1 html 页，字节对齐门户信封，供门户 F3 反代取页请求；
/// 独立运行时也自投递自己的界面。免认证（静态内容，且门户反代注入服务身份），挂在
/// authed 之外、与 swagger 同层；**现状无任何中间件层，保持不新增**。资产目录遵循规范
/// v2；错误体经 `FlowError` 保持历史 code=4 语义。
fn build_open_router() -> axum::Router {
    ModuleSet::<()>::new(vec![])
        .with(Box::new(FormPagesModule::<FlowError>::new(
            PageServeConfig::from_assets(),
        )))
        .fold()
}

/// 全量装配：根级（大盘 + Swagger）+ `/api`（authed 切片 + open 切片）。
///
/// 中间件层序保持现状：可观测（内层，夹在认证之后——next.run 时 auth 已建 scope，
/// 故能采集身份）→ 认证（外层，先跑，建租户/用户 scope）。Swagger UI 用**完整外部
/// 路径** `/api/flow/v1/docs` 挂在 /api nest 之外——若挂进 api_router（nest 到 /api），
/// SwaggerUi 内部的尾斜杠重定向按自身 base(`/flow/v1/docs`) 生成 → 丢失外层 `/api`
/// 前缀 → `/api/flow/v1/docs` 跳到 `/flow/v1/docs/`(404)。用完整路径即修复。
fn build_app_router() -> axum::Router {
    let authed = build_authed_router()
        .layer(axum::middleware::from_fn(cmx_flow_app::observe_middleware))
        .layer(axum::middleware::from_fn(cmx_flow_app::auth_middleware));
    let api_router = axum::Router::new().merge(authed).merge(build_open_router());
    axum::Router::new()
        // 根路径 → 业务监控大盘（流程域：实例/待办/定义/协作…；免认证，轮询 /api/flow/v1/stats）。
        .route("/", axum::routing::get(cmx_flow_app::dashboard::dashboard))
        .merge(
            SwaggerUi::new("/api/flow/v1/docs")
                .url("/api/flow/v1/openapi.json", build_modules().merged_openapi(openapi_seed())),
        )
        .nest("/api", api_router)
}

// ============================================================================
// 路由契约守护（bin 装配级）
// ============================================================================

#[cfg(test)]
mod route_contract {
    //! 静态清单以改造前 main.rs 逐条抄录（改造后不变即零回归）。
    //!
    //! 探测法：flow 路由全部为 GET/POST（RouteMethod 结构性排除 DELETE/PUT/PATCH），以
    //! **OPTIONS** 探测——命中已有路径返回 405（方法不符），未命中 404；不触发任何
    //! handler。authed 切片在加层前探测（原因见 [`super::build_authed_router`]）。

    use super::{build_app_router, build_authed_router, build_open_router};
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    /// authed 切片（改造前 main.rs 挂载清单抽样：旧前缀 + v1 正式契约各代表端点）。
    const AUTHED: &[&str] = &[
        "/flow/definitions/list",
        "/flow/v1/stats",
        "/flow/v1/events",
    ];

    /// open / 根级（改造前 main.rs 挂载清单：大盘、Swagger、页面端点——参数化段以具体 id 探测）。
    const OPEN_OR_ROOT: &[&str] = &[
        "/",
        "/api/flow/v1/docs",
        "/api/flow/v1/openapi.json",
        "/api/native-pages",
        "/api/native-pages/batch",
        "/api/native-pages/probe-id",
        "/api/html-pages",
        "/api/html-pages/batch",
        "/api/html-pages/probe-id",
    ];

    async fn probe(router: axum::Router, method: &str, path: &str) -> StatusCode {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap();
        router.oneshot(req).await.unwrap().status()
    }

    #[tokio::test]
    async fn authed_paths_mounted() {
        let router = build_authed_router();
        for path in AUTHED {
            let status = probe(router.clone(), "OPTIONS", path).await;
            assert_ne!(status, StatusCode::NOT_FOUND, "authed 路径丢失: {path}");
        }
    }

    #[tokio::test]
    async fn open_and_root_paths_mounted() {
        let router = build_app_router();
        for path in OPEN_OR_ROOT {
            let status = probe(router.clone(), "OPTIONS", path).await;
            assert_ne!(status, StatusCode::NOT_FOUND, "open/根级路径丢失: {path}");
        }
    }

    #[tokio::test]
    async fn open_slice_mounts_without_auth_layers() {
        // 防误把 form.pages 挂进 authed（免认证面被收窄属行为回归）：open 切片自身
        // （不加层）可直接探测到页面端点。
        let router = build_open_router();
        for path in ["/native-pages", "/html-pages"] {
            let status = probe(router.clone(), "OPTIONS", path).await;
            assert_ne!(status, StatusCode::NOT_FOUND, "open 切片路径丢失: {path}");
        }
    }

    #[tokio::test]
    async fn unknown_path_is_404() {
        let router = build_app_router();
        for path in ["/api/__definitely_absent__", "/__definitely_absent__"] {
            let status = probe(router.clone(), "OPTIONS", path).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "未注册路径竟命中: {path}");
        }
    }
}
