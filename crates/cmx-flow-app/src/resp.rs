//! 平台中立的响应信封 + 错误类型——已收编至 cmx-api-types（经 `cmx_engine_kit::resp`
//! re-export，唯一真源）。
//!
//! 受控变更（已拍板 2-B）：错误 code 值域从本 crate 自持的 1/2/4/5 迁至 api-types 的
//! 1/400/404/500——Business 不变；BadRequest 2→400、NotFound 4→404、Internal 5→500
//! （HTTP 状态码均不变，仅 body 的 code 值对齐平台）。PageServeError 本地桥已删
//! （cmx-form 内置 api-types 转换：BadRequest→400、Io→500）。
//!
//! handlers 构造器替换基线：`business`→`business_error` 40 处（not_found 3 / bad_request 4
//! 同名零改）。

pub use cmx_engine_kit::resp::{ApiResp, Result};

/// 过渡期别名：handlers 既有 `FlowError::xxx` 引用零改动（构造器名已对齐 api-types）。
pub use cmx_engine_kit::resp::Error as FlowError;

/// 013 全站口径：业务失败统一计数 + 构造（HTTP 200 + code=1 信封，/metrics 暴露
/// `cmx_flow_business_errors_total`）。**纪律：业务错误一律走本函数构造**——直接
/// `FlowError::business_error` 不经过计数，会造成指标漏采（原 ops 3 端点局部口径即此因）。
pub fn biz_err(msg: impl Into<String>) -> FlowError {
    crate::ops::BUSINESS_ERRORS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    FlowError::business_error(msg)
}
