use axum::{
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};

pub(crate) const RESPONSE_PENDING_GRACE_SECS: u64 = 30;
pub(crate) const CCSM_UPSTREAM_TRANSPORT_ERROR_CODE: &str = "ccsm_upstream_transport_error";
use serde_json::json;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProxyError {
    #[error("上游响应体超过大小上限: {0} 字节")]
    ResponseBodyTooLarge(usize),

    #[error("服务器已在运行")]
    AlreadyRunning,

    #[error("服务器未运行")]
    NotRunning,

    #[error("地址绑定失败: {0}")]
    BindFailed(String),

    #[error("停止超时")]
    StopTimeout,

    #[error("停止失败: {0}")]
    StopFailed(String),

    #[error("请求转发失败: {0}")]
    ForwardFailed(String),

    #[error("无可用的Provider")]
    NoAvailableProvider,

    #[error("所有供应商已熔断，无可用渠道")]
    AllProvidersCircuitOpen,

    #[error("未配置供应商")]
    NoProvidersConfigured,

    #[allow(dead_code)]
    #[error("Provider不健康: {0}")]
    ProviderUnhealthy(String),

    #[error("上游错误 (状态码 {status}): {body:?}")]
    UpstreamError { status: u16, body: Option<String> },

    #[error("超过最大重试次数")]
    MaxRetriesExceeded,

    #[error("数据库错误: {0}")]
    DatabaseError(String),

    #[error("配置错误: {0}")]
    ConfigError(String),

    #[allow(dead_code)]
    #[error("格式转换错误: {0}")]
    TransformError(String),

    #[allow(dead_code)]
    #[error("无效的请求: {0}")]
    InvalidRequest(String),

    #[error("超时: {0}")]
    Timeout(String),

    /// 请求可能已经到达上游并仍在处理中，不能当作普通超时继续重发。
    #[error("上游请求可能仍在处理中，未返回最终结果: {0}")]
    ResponsePending(String),

    /// 流式响应空闲超时
    #[allow(dead_code)]
    #[error("流式响应空闲超时: {0}秒无数据")]
    StreamIdleTimeout(u64),

    /// 认证错误
    #[error("认证失败: {0}")]
    AuthError(String),

    #[error("认证失败: {0}")]
    ManagedOAuthAccountNotFound(String),

    #[allow(dead_code)]
    #[error("内部错误: {0}")]
    Internal(String),
}

impl IntoResponse for ProxyError {
    fn into_response(self) -> Response {
        super::error_journal::Context::new("client_error_response", &http::HeaderMap::new())
            .failed(&self);
        let (status, body) = match &self {
            ProxyError::UpstreamError {
                status: upstream_status,
                body: upstream_body,
            } => {
                let http_status =
                    StatusCode::from_u16(*upstream_status).unwrap_or(StatusCode::BAD_GATEWAY);

                // 尝试解析上游响应体为 JSON，如果失败则包装为字符串
                let error_body = if let Some(body_str) = upstream_body {
                    if let Ok(json_body) = serde_json::from_str::<serde_json::Value>(body_str) {
                        // 上游返回的是 JSON，直接透传
                        json_body
                    } else {
                        // 上游返回的不是 JSON，包装为错误消息
                        json!({
                            "error": {
                                "message": body_str,
                                "type": "upstream_error",
                            }
                        })
                    }
                } else {
                    json!({
                        "error": {
                            "message": format!("Upstream error (status {})", upstream_status),
                            "type": "upstream_error",
                        }
                    })
                };

                (http_status, error_body)
            }
            _ => {
                let (http_status, message) = match &self {
                    ProxyError::AlreadyRunning => (StatusCode::CONFLICT, self.to_string()),
                    ProxyError::NotRunning => (StatusCode::SERVICE_UNAVAILABLE, self.to_string()),
                    ProxyError::BindFailed(_) => {
                        (StatusCode::INTERNAL_SERVER_ERROR, self.to_string())
                    }
                    ProxyError::StopTimeout => {
                        (StatusCode::INTERNAL_SERVER_ERROR, self.to_string())
                    }
                    ProxyError::StopFailed(_) => {
                        (StatusCode::INTERNAL_SERVER_ERROR, self.to_string())
                    }
                    ProxyError::ForwardFailed(_) => (StatusCode::BAD_GATEWAY, self.to_string()),
                    ProxyError::NoAvailableProvider => {
                        (StatusCode::SERVICE_UNAVAILABLE, self.to_string())
                    }
                    ProxyError::AllProvidersCircuitOpen => {
                        (StatusCode::SERVICE_UNAVAILABLE, self.to_string())
                    }
                    ProxyError::NoProvidersConfigured => {
                        (StatusCode::SERVICE_UNAVAILABLE, self.to_string())
                    }
                    ProxyError::ProviderUnhealthy(_) => {
                        (StatusCode::SERVICE_UNAVAILABLE, self.to_string())
                    }
                    ProxyError::MaxRetriesExceeded => {
                        (StatusCode::SERVICE_UNAVAILABLE, self.to_string())
                    }
                    ProxyError::DatabaseError(_) => {
                        (StatusCode::INTERNAL_SERVER_ERROR, self.to_string())
                    }
                    ProxyError::ConfigError(_) => (StatusCode::BAD_REQUEST, self.to_string()),
                    ProxyError::TransformError(_) => {
                        (StatusCode::UNPROCESSABLE_ENTITY, self.to_string())
                    }
                    ProxyError::InvalidRequest(_) => (StatusCode::BAD_REQUEST, self.to_string()),
                    ProxyError::Timeout(_) => (StatusCode::GATEWAY_TIMEOUT, self.to_string()),
                    ProxyError::ResponsePending(_) => {
                        (StatusCode::FAILED_DEPENDENCY, self.to_string())
                    }
                    ProxyError::StreamIdleTimeout(_) => {
                        (StatusCode::GATEWAY_TIMEOUT, self.to_string())
                    }
                    ProxyError::AuthError(_) | ProxyError::ManagedOAuthAccountNotFound(_) => {
                        (StatusCode::UNAUTHORIZED, self.to_string())
                    }
                    ProxyError::Internal(_) => {
                        (StatusCode::INTERNAL_SERVER_ERROR, self.to_string())
                    }
                    ProxyError::ResponseBodyTooLarge(_) => {
                        (StatusCode::BAD_GATEWAY, self.to_string())
                    }
                    ProxyError::UpstreamError { .. } => unreachable!(),
                };

                let mut error_body = json!({
                    "error": {
                        "message": message,
                        "type": "proxy_error",
                    }
                });
                if let Some(error_object) = error_body
                    .get_mut("error")
                    .and_then(serde_json::Value::as_object_mut)
                {
                    self.apply_local_transport_error_metadata(error_object);
                }

                (http_status, error_body)
            }
        };

        let mut response = (status, Json(body)).into_response();
        if let Some(retry_after_secs) = self.retry_after_secs() {
            if let Ok(value) = HeaderValue::from_str(&retry_after_secs.to_string()) {
                response.headers_mut().insert(header::RETRY_AFTER, value);
            }
        }
        response
    }
}

impl ProxyError {
    /// Add canonical origin metadata only for a local transport failure. Upstream
    /// HTTP errors keep their own status/body and are never labeled as CCSM errors.
    pub(crate) fn apply_local_transport_error_metadata(
        &self,
        error: &mut serde_json::Map<String, serde_json::Value>,
    ) {
        if matches!(self, ProxyError::ForwardFailed(_)) {
            error.insert(
                "code".to_string(),
                serde_json::Value::String(CCSM_UPSTREAM_TRANSPORT_ERROR_CODE.to_string()),
            );
            error.insert("source".to_string(), json!("ccsm"));
            error.insert("upstream_status".to_string(), serde_json::Value::Null);
        }
    }

    /// 建议客户端等待多久后重试。
    ///
    /// `ResponsePending` 的结果未知，不能用 `Retry-After` 暗示客户端自动重放。
    pub fn retry_after_secs(&self) -> Option<u64> {
        None
    }
}

/// 沿 `source()` 链拼接错误信息，用于日志与面向客户端的错误消息。
///
/// reqwest/hyper 的 `Display` 只输出最外层描述（如 `error decoding response
/// body`），真正的传输层原因（连接重置、TLS EOF 等）藏在 source 链里。只保留
/// 最外层字符串会让用户在排障时看不到实际断流原因。
pub fn error_chain_message(err: &(dyn std::error::Error + 'static)) -> String {
    let mut message = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !cause_text.is_empty() && !message.contains(&cause_text) {
            message.push_str(": ");
            message.push_str(&cause_text);
        }
        source = cause.source();
    }
    message
}

/// 错误分类
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCategory {
    /// 可重试错误（网络问题、5xx）
    Retryable, // 网络超时、5xx 错误
    /// 不可重试错误（4xx、认证失败）
    NonRetryable, // 认证失败、参数错误、4xx 错误
    #[allow(dead_code)]
    ClientAbort, // 客户端主动中断
}

/// 判断错误是否可重试
#[allow(dead_code)]
pub fn categorize_error(error: &reqwest::Error) -> ErrorCategory {
    if error.is_timeout() || error.is_connect() {
        return ErrorCategory::Retryable;
    }

    if let Some(status) = error.status() {
        if status.is_server_error() {
            ErrorCategory::Retryable
        } else if status.is_client_error() {
            ErrorCategory::NonRetryable
        } else {
            ErrorCategory::Retryable
        }
    } else {
        ErrorCategory::Retryable
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_transport_502_is_distinct_from_upstream_http_502() {
        let local = ProxyError::ForwardFailed("TLS handshake failed".into()).into_response();
        assert_eq!(local.status(), StatusCode::BAD_GATEWAY);
        let bytes = axum::body::to_bytes(local.into_body(), 8192).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "ccsm_upstream_transport_error");
        assert_eq!(body["error"]["source"], "ccsm");
        assert_eq!(
            body["error"].get("upstream_status"),
            Some(&serde_json::Value::Null)
        );

        let upstream_body =
            json!({"error": {"message": "upstream unavailable", "code": "upstream_failure"}});
        let upstream = ProxyError::UpstreamError {
            status: 502,
            body: Some(upstream_body.to_string()),
        }
        .into_response();
        assert_eq!(upstream.status(), StatusCode::BAD_GATEWAY);
        let bytes = axum::body::to_bytes(upstream.into_body(), 8192)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            upstream_body
        );
    }

    #[test]
    fn error_chain_message_includes_deepest_source() {
        let root = std::io::Error::other("tls eof");
        let outer = std::io::Error::new(std::io::ErrorKind::Other, root);
        let message = error_chain_message(&outer);

        assert!(message.contains("tls eof"));
    }

    #[test]
    fn error_chain_message_does_not_duplicate_same_text() {
        let root = std::io::Error::other("error decoding response body");
        let outer = std::io::Error::new(std::io::ErrorKind::Other, root);
        let message = error_chain_message(&outer);

        assert_eq!(message.matches("error decoding response body").count(), 1);
    }
}
