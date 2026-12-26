//! HTTP代理服务器
//!
//! 基于Axum的HTTP服务器，处理代理请求
//!
//! Uses a manual hyper HTTP/1.1 accept loop with `preserve_header_case(true)` so
//! that the original header-name casing from the CLI client is captured in a
//! `HeaderCaseMap` extension.  This map is later forwarded to the upstream via
//! the hyper-based HTTP client, producing wire-level header casing identical to
//! a direct (non-proxied) CLI request.

use super::{
    failover_switch::FailoverSwitchManager,
    handlers,
    log_codes::srv as log_srv,
    provider_router::ProviderRouter,
    providers::{codex_chat_history::CodexChatHistoryStore, gemini_shadow::GeminiShadowStore},
    types::*,
    ProxyError,
};
use crate::database::Database;
use axum::{
    extract::DefaultBodyLimit,
    routing::{any, get, post},
    Router,
};
use hyper_util::rt::TokioIo;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::{oneshot, Mutex, RwLock};
use tokio::task::JoinHandle;

/// 代理服务器状态（共享）
#[derive(Clone)]
pub struct ProxyState {
    pub db: Arc<Database>,
    pub config: Arc<RwLock<ProxyConfig>>,
    pub status: Arc<RwLock<ProxyStatus>>,
    pub start_time: Arc<RwLock<Option<std::time::Instant>>>,
    /// 每个应用类型当前使用的 provider (app_type -> (provider_id, provider_name))
    pub current_providers: Arc<RwLock<std::collections::HashMap<String, (String, String)>>>,
    /// 共享的 ProviderRouter（持有熔断器状态，跨请求保持）
    pub provider_router: Arc<ProviderRouter>,
    /// Gemini Native shadow state，用于 thoughtSignature / tool call 回放
    pub gemini_shadow: Arc<GeminiShadowStore>,
    /// Codex Chat bridge history，用于恢复 previous_response_id 指向的 tool call
    pub codex_chat_history: Arc<CodexChatHistoryStore>,
    /// AppHandle，用于发射事件和更新托盘菜单
    pub app_handle: Option<tauri::AppHandle>,
    /// 故障转移切换管理器
    pub failover_manager: Arc<FailoverSwitchManager>,
}

/// 代理HTTP服务器
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyServerMode {
    FullProxy,
    ExternalOpenAiApiOnly,
}

impl ProxyServerMode {
    fn listener_role(self) -> ProxyListenerRole {
        match self {
            Self::FullProxy => ProxyListenerRole::Takeover,
            Self::ExternalOpenAiApiOnly => ProxyListenerRole::ExternalOpenAiApi,
        }
    }
}

pub struct ProxyServer {
    config: ProxyConfig,
    mode: ProxyServerMode,
    state: ProxyState,
    shutdown_tx: Arc<RwLock<Option<oneshot::Sender<()>>>>,
    /// 服务器任务句柄，用于等待服务器实际关闭
    server_handle: Arc<RwLock<Option<JoinHandle<()>>>>,
    /// 已接受的连接任务。stop() 必须把它们一起结束，否则这些 socket 仍占着本地端口，
    /// Windows 下会让紧接着的重绑定直接失败（10048）。
    connection_tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl ProxyServer {
    pub fn new(
        config: ProxyConfig,
        db: Arc<Database>,
        app_handle: Option<tauri::AppHandle>,
    ) -> Self {
        Self::new_with_mode(config, db, app_handle, ProxyServerMode::FullProxy)
    }

    pub fn new_external_openai_api(
        config: ProxyConfig,
        db: Arc<Database>,
        app_handle: Option<tauri::AppHandle>,
    ) -> Self {
        Self::new_with_mode(
            config,
            db,
            app_handle,
            ProxyServerMode::ExternalOpenAiApiOnly,
        )
    }

    fn new_with_mode(
        config: ProxyConfig,
        db: Arc<Database>,
        app_handle: Option<tauri::AppHandle>,
        mode: ProxyServerMode,
    ) -> Self {
        // 创建共享的 ProviderRouter（熔断器状态将跨所有请求保持）
        let provider_router = Arc::new(ProviderRouter::new(db.clone()));
        // 创建故障转移切换管理器
        let failover_manager = Arc::new(FailoverSwitchManager::new(db.clone()));

        let state = ProxyState {
            db,
            config: Arc::new(RwLock::new(config.clone())),
            status: Arc::new(RwLock::new(ProxyStatus::default())),
            start_time: Arc::new(RwLock::new(None)),
            current_providers: Arc::new(RwLock::new(std::collections::HashMap::new())),
            provider_router,
            gemini_shadow: Arc::new(GeminiShadowStore::default()),
            codex_chat_history: Arc::new(CodexChatHistoryStore::default()),
            app_handle,
            failover_manager,
        };

        Self {
            config,
            mode,
            state,
            shutdown_tx: Arc::new(RwLock::new(None)),
            server_handle: Arc::new(RwLock::new(None)),
            connection_tasks: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub async fn start(&self) -> Result<ProxyServerInfo, ProxyError> {
        // 检查是否已在运行
        if self.shutdown_tx.read().await.is_some() {
            return Err(ProxyError::AlreadyRunning);
        }

        let addr: SocketAddr =
            format!("{}:{}", self.config.listen_address, self.config.listen_port)
                .parse()
                .map_err(|e| ProxyError::BindFailed(format!("无效的地址: {e}")))?;

        // 创建关闭通道
        let (shutdown_tx, shutdown_rx) = oneshot::channel();

        // 构建路由
        let app = self.build_router();

        // 绑定监听器
        let listener = tokio::net::TcpListener::bind(&addr)
            .await
            .map_err(|e| ProxyError::BindFailed(format_bind_error(&addr, e)))?;
        // 显式清掉监听句柄的继承位：否则子进程（WebView2 等）可能继承该 socket，
        // 主进程被强杀后端口仍以“已死 PID 的 LISTEN 行”被占住。
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::io::AsRawSocket;
            crate::process_identity::harden_socket_handle_not_inheritable(
                listener.as_raw_socket() as usize
            );
        }
        let local_addr = listener
            .local_addr()
            .map_err(|e| ProxyError::BindFailed(format_bind_error(&addr, e)))?;
        let actual_port = local_addr.port();

        log::info!("[{}] 代理服务器启动于 {local_addr}", log_srv::STARTED);

        // 更新全局代理端口，用于系统代理检测
        crate::proxy::http_client::set_proxy_port(actual_port);

        // 保存关闭句柄
        *self.shutdown_tx.write().await = Some(shutdown_tx);

        // 更新状态
        let mut status = self.state.status.write().await;
        status.running = true;
        status.address = self.config.listen_address.clone();
        status.port = actual_port;
        status.app = Some("ccswitchmulti".to_string());
        status.version = Some(env!("CARGO_PKG_VERSION").to_string());
        if let Some(identity) = crate::process_identity::current_process_identity() {
            status.pid = Some(identity.pid);
            status.executable_identity = Some(crate::process_identity::executable_fingerprint(
                &identity.executable_path,
            ));
            status.process_started_at_ticks = Some(identity.started_at_ticks);
        }
        status.instance_id = Some(uuid::Uuid::new_v4().to_string());
        status.config_scope = Some(crate::process_identity::config_scope_fingerprint());
        status.runtime_api_version = Some(PROXY_RUNTIME_API_VERSION);
        status.listener_role = Some(self.mode.listener_role());
        drop(status);

        // 记录启动时间
        *self.state.start_time.write().await = Some(std::time::Instant::now());

        // 启动服务器 — 使用手动 hyper HTTP/1.1 accept loop
        // 开启 preserve_header_case 以捕获客户端请求头的原始大小写
        let state = self.state.clone();
        let connection_tasks = self.connection_tasks.clone();
        let handle = tokio::spawn(async move {
            let mut shutdown_rx = shutdown_rx;
            loop {
                tokio::select! {
                    result = listener.accept() => {
                        let (stream, _remote_addr) = match result {
                            Ok(v) => v,
                            Err(e) => {
                                log::error!("[{SRV}] accept 失败: {e}", SRV = log_srv::ACCEPT_ERR);
                                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                                continue;
                            }
                        };

                        let app = app.clone();
                        let connection_tasks = connection_tasks.clone();
                        let connection = tokio::spawn(async move {
                            // Peek raw TCP bytes to capture original header casing
                            // before hyper parses (and lowercases) the header names.
                            let original_cases = {
                                let mut peek_buf = vec![0u8; 8192];
                                match stream.peek(&mut peek_buf).await {
                                    Ok(n) => {
                                        let cases = super::hyper_client::OriginalHeaderCases::from_raw_bytes(&peek_buf[..n]);
                                        log::debug!(
                                            "[ProxyServer] Peeked {} bytes, captured {} header casings",
                                            n, cases.cases.len()
                                        );
                                        cases
                                    }
                                    Err(e) => {
                                        log::debug!("[ProxyServer] peek failed (non-fatal): {e}");
                                        super::hyper_client::OriginalHeaderCases::default()
                                    }
                                }
                            };

                            // service_fn 将 axum Router（tower::Service）桥接到 hyper
                            let service = hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                                let mut router = app.clone();
                                let cases = original_cases.clone();
                                async move {
                                    // 将 hyper::body::Incoming 转为 axum::body::Body，保留 extensions
                                    let (mut parts, body) = req.into_parts();

                                    // Insert our own header case map alongside hyper's internal one
                                    parts.extensions.insert(cases);

                                    let body = axum::body::Body::new(body);
                                    let axum_req = http::Request::from_parts(parts, body);
                                    <Router as tower::Service<http::Request<axum::body::Body>>>::call(&mut router, axum_req).await
                                }
                            });

                            if let Err(e) = hyper::server::conn::http1::Builder::new()
                                .preserve_header_case(true)
                                .serve_connection(TokioIo::new(stream), service)
                                .await
                            {
                                // Connection reset / broken pipe 等在代理场景下很常见，debug 级别
                                log::debug!("[{SRV}] connection error: {e}", SRV = log_srv::CONN_ERR);
                            }
                        });
                        let mut tasks = connection_tasks.lock().await;
                        tasks.retain(|task| !task.is_finished());
                        tasks.push(connection);
                    }
                    _ = &mut shutdown_rx => {
                        break;
                    }
                }
            }

            // 服务器停止后更新状态
            state.status.write().await.running = false;
            *state.start_time.write().await = None;
        });

        // 保存服务器任务句柄
        *self.server_handle.write().await = Some(handle);

        Ok(ProxyServerInfo {
            address: self.config.listen_address.clone(),
            port: actual_port,
            started_at: chrono::Utc::now().to_rfc3339(),
        })
    }

    pub async fn stop(&self) -> Result<(), ProxyError> {
        // 1. 发送关闭信号
        if let Some(tx) = self.shutdown_tx.write().await.take() {
            let _ = tx.send(());
        } else {
            return Err(ProxyError::NotRunning);
        }

        // 1.5 立即中止所有已接受的连接任务：只关监听器是不够的——keep-alive/流式连接
        // 会继续持有本地端口的 socket，Windows 上紧接着的重绑定会直接 10048，导致
        // “端口被占用”的假象和反复失败。这里显式 abort，保证端口真正释放。
        {
            let mut tasks = self.connection_tasks.lock().await;
            let aborted = tasks.len();
            for task in tasks.drain(..) {
                task.abort();
            }
            if aborted > 0 {
                log::info!(
                    "[{}] 已中止 {aborted} 个在途连接，释放本地端口",
                    log_srv::STOPPED
                );
            }
        }

        // 2. 等待服务器任务结束（带 5 秒超时保护）
        if let Some(handle) = self.server_handle.write().await.take() {
            match tokio::time::timeout(std::time::Duration::from_secs(5), handle).await {
                Ok(Ok(())) => {
                    log::info!("[{}] 代理服务器已完全停止", log_srv::STOPPED);
                    Ok(())
                }
                Ok(Err(e)) => {
                    log::warn!("[{}] 代理服务器任务异常终止: {e}", log_srv::TASK_ERROR);
                    Err(ProxyError::StopFailed(e.to_string()))
                }
                Err(_) => {
                    log::warn!(
                        "[{}] 代理服务器停止超时（5秒），强制继续",
                        log_srv::STOP_TIMEOUT
                    );
                    Err(ProxyError::StopTimeout)
                }
            }
        } else {
            Ok(())
        }
    }

    pub async fn get_status(&self) -> ProxyStatus {
        let mut status = self.state.status.read().await.clone();

        // 计算运行时间
        if let Some(start) = *self.state.start_time.read().await {
            status.uptime_seconds = start.elapsed().as_secs();
        }

        // 从 current_providers HashMap 获取每个应用类型当前正在使用的 provider
        let current_providers = self.state.current_providers.read().await;
        status.active_targets = current_providers
            .iter()
            .map(|(app_type, (provider_id, provider_name))| ActiveTarget {
                app_type: app_type.clone(),
                provider_id: provider_id.clone(),
                provider_name: provider_name.clone(),
            })
            .collect();

        status
    }

    /// 更新某个应用类型当前“目标供应商”（用于 UI 展示 active_targets）
    ///
    /// 注意：这不代表该供应商一定已经处理过请求，而是用于“热切换/启用故障转移立即切 P1”
    /// 等场景下，让 UI 能立刻反映最新目标。
    pub async fn set_active_target(&self, app_type: &str, provider_id: &str, provider_name: &str) {
        let mut current_providers = self.state.current_providers.write().await;
        current_providers.insert(
            app_type.to_string(),
            (provider_id.to_string(), provider_name.to_string()),
        );
    }

    fn build_router(&self) -> Router {
        if self.mode == ProxyServerMode::ExternalOpenAiApiOnly {
            return self.build_external_openai_api_router();
        }

        Router::new()
            // 健康检查
            .route("/health", get(handlers::health_check))
            .route("/status", get(handlers::get_status))
            // Claude API (支持带前缀和不带前缀两种格式)
            .route("/v1/messages", post(handlers::handle_messages))
            .route("/claude/v1/messages", post(handlers::handle_messages))
            // Claude Desktop 3P 本地 gateway（独立 provider namespace）
            .route(
                "/claude-desktop/v1/models",
                get(handlers::handle_claude_desktop_models),
            )
            .route(
                "/claude-desktop/v1/messages",
                post(handlers::handle_claude_desktop_messages),
            )
            // OpenAI Chat Completions API (Codex CLI，支持带前缀和不带前缀)
            .route("/chat/completions", post(handlers::handle_chat_completions))
            .route(
                "/v1/chat/completions",
                post(handlers::handle_chat_completions),
            )
            .route(
                "/v1/v1/chat/completions",
                post(handlers::handle_chat_completions),
            )
            .route(
                "/codex/v1/chat/completions",
                post(handlers::handle_chat_completions),
            )
            // OpenAI Models API (Codex CLI reachability check)
            .route("/models", get(handlers::handle_models))
            .route("/v1/models", get(handlers::handle_models))
            // OpenAI Images API (Codex Desktop 内置 Image Gen)
            .route(
                "/images/generations",
                post(handlers::handle_image_generations),
            )
            .route(
                "/v1/images/generations",
                post(handlers::handle_image_generations),
            )
            .route(
                "/v1/v1/images/generations",
                post(handlers::handle_image_generations),
            )
            .route(
                "/codex/v1/images/generations",
                post(handlers::handle_image_generations),
            )
            // OpenAI Responses API (Codex CLI，支持带前缀和不带前缀)
            .route(
                "/responses",
                get(handlers::handle_responses_websocket).post(handlers::handle_responses),
            )
            .route(
                "/v1/responses",
                get(handlers::handle_responses_websocket).post(handlers::handle_responses),
            )
            .route(
                "/v1/v1/responses",
                get(handlers::handle_responses_websocket).post(handlers::handle_responses),
            )
            .route(
                "/codex/v1/responses",
                get(handlers::handle_responses_websocket).post(handlers::handle_responses),
            )
            // Codex GPT-Live / Realtime Voice：call-create 是 HTTP POST，会话是
            // WebSocket Upgrade。必须显式接管，不能落到普通 raw passthrough。
            .route(
                "/live",
                get(handlers::handle_codex_realtime_websocket)
                    .post(handlers::handle_codex_realtime_http),
            )
            .route(
                "/v1/live",
                get(handlers::handle_codex_realtime_websocket)
                    .post(handlers::handle_codex_realtime_http),
            )
            .route(
                "/v1/v1/live",
                get(handlers::handle_codex_realtime_websocket)
                    .post(handlers::handle_codex_realtime_http),
            )
            .route(
                "/codex/v1/live",
                get(handlers::handle_codex_realtime_websocket)
                    .post(handlers::handle_codex_realtime_http),
            )
            .route(
                "/live/{*call_id}",
                get(handlers::handle_codex_realtime_websocket)
                    .post(handlers::handle_codex_realtime_http),
            )
            .route(
                "/v1/live/{*call_id}",
                get(handlers::handle_codex_realtime_websocket)
                    .post(handlers::handle_codex_realtime_http),
            )
            .route(
                "/v1/v1/live/{*call_id}",
                get(handlers::handle_codex_realtime_websocket)
                    .post(handlers::handle_codex_realtime_http),
            )
            .route(
                "/codex/v1/live/{*call_id}",
                get(handlers::handle_codex_realtime_websocket)
                    .post(handlers::handle_codex_realtime_http),
            )
            // Grok Build uses the Responses protocol but has an independent
            // provider namespace and failover queue.
            .route(
                "/grokbuild/v1/responses",
                post(handlers::handle_grokbuild_responses),
            )
            // OpenAI Responses Compact API (Codex CLI 远程压缩，透传)
            .route(
                "/responses/compact",
                post(handlers::handle_responses_compact),
            )
            .route(
                "/v1/responses/compact",
                post(handlers::handle_responses_compact),
            )
            .route(
                "/v1/v1/responses/compact",
                post(handlers::handle_responses_compact),
            )
            .route(
                "/codex/v1/responses/compact",
                post(handlers::handle_responses_compact),
            )
            .route(
                "/grokbuild/v1/responses/compact",
                post(handlers::handle_grokbuild_responses_compact),
            )
            // Codex standalone Alpha Search aliases all normalize to the
            // selected provider's canonical sibling `/alpha/search` route.
            .route("/alpha/search", post(handlers::handle_alpha_search))
            .route("/v1/alpha/search", post(handlers::handle_alpha_search))
            .route("/v1/v1/alpha/search", post(handlers::handle_alpha_search))
            // Codex Desktop app-server 经 CODEX_APP_SERVER_CHATGPT_BASE_URL 指回
            // 本地代理后，会向该基址请求一整族 ChatGPT 站点路径（usage、accounts/check、
            // statsig、plugins、analytics-events、.well-known 等）。全部接入同一个
            // 网关处理器转发到 chatgpt.com；usage 额外受“额度 gate 旁路”改写。
            // /codex 只接实测到的 analytics-events 族，避免抢走 /codex/v1/* 的
            // provider raw-passthrough 语义。
            .route(
                "/backend-api/{*path}",
                any(handlers::handle_codex_backend_api),
            )
            .route("/api/{*path}", any(handlers::handle_codex_backend_api))
            .route("/ps/{*path}", any(handlers::handle_codex_backend_api))
            .route("/plugins/{*path}", any(handlers::handle_codex_backend_api))
            .route(
                "/codex/analytics-events/{*path}",
                any(handlers::handle_codex_backend_api),
            )
            .route(
                "/.well-known/{*path}",
                any(handlers::handle_codex_backend_api),
            )
            .route(
                "/codex/v1/alpha/search",
                post(handlers::handle_alpha_search),
            )
            // Gemini API (支持带前缀和不带前缀)
            //
            // 用 `any(..)` 覆盖所有 HTTP 方法：除了 POST `:generateContent` /
            // `:streamGenerateContent` / `:countTokens` 之外，Gemini SDK / CLI 还会发
            // GET `/models`、GET `/models/<id>` 等只读端点。如果只挂 POST，这些 GET
            // 请求会在路由层 404，绕过本地代理的统计、整流和故障转移。
            .route("/v1beta/{*path}", any(handlers::handle_gemini))
            .route("/gemini/v1beta/{*path}", any(handlers::handle_gemini))
            // Gemini 的 GA 版本也叫 /v1，给原 SDK 留一条出口
            .route("/gemini/v1/{*path}", any(handlers::handle_gemini))
            // 提高默认请求体大小限制（避免 413 Payload Too Large）
            .layer(DefaultBodyLimit::max(200 * 1024 * 1024))
            .fallback(handlers::handle_unregistered_proxy_endpoint)
            .with_state(self.state.clone())
    }

    fn build_external_openai_api_router(&self) -> Router {
        Router::new()
            .route("/health", get(handlers::health_check))
            .route("/v1/models", get(handlers::handle_external_models))
            .route(
                "/v1/chat/completions",
                post(handlers::handle_external_chat_completions),
            )
            .route(
                "/v1/responses",
                get(handlers::handle_responses_websocket).post(handlers::handle_external_responses),
            )
            .route(
                "/v1/images/generations",
                post(handlers::handle_external_image_generations),
            )
            .layer(DefaultBodyLimit::max(200 * 1024 * 1024))
            .fallback(handlers::handle_unregistered_proxy_endpoint)
            .with_state(self.state.clone())
    }

    /// 在不重启服务的情况下更新运行时配置
    pub async fn apply_runtime_config(&self, config: &ProxyConfig) {
        *self.state.config.write().await = config.clone();
    }

    /// 热更新熔断器配置
    ///
    /// 将新配置应用到所有已创建的熔断器实例
    pub async fn update_circuit_breaker_configs(
        &self,
        config: super::circuit_breaker::CircuitBreakerConfig,
    ) {
        self.state.provider_router.update_all_configs(config).await;
    }

    pub async fn update_circuit_breaker_config_for_app(
        &self,
        app_type: &str,
        config: super::circuit_breaker::CircuitBreakerConfig,
    ) {
        self.state
            .provider_router
            .update_app_configs(app_type, config)
            .await;
    }

    /// 重置指定 Provider 的熔断器
    pub async fn reset_provider_circuit_breaker(&self, provider_id: &str, app_type: &str) {
        self.state
            .provider_router
            .reset_provider_breaker(provider_id, app_type)
            .await;
    }
}

/// 把底层 bind 错误转成用户可操作的诊断文案。
///
/// 端口被另一 CCSwitchMulti、旧进程或其它本地服务占用时，原始 OS 错误通常只说
/// `Address already in use`，用户很容易误判为 provider 配置损坏。
fn format_bind_error(addr: &SocketAddr, error: std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::AddrInUse {
        return format!(
            "{} 已被占用（可能是另一个 CCSwitchMulti/CCSwitch 实例、旧进程残留或其它本地服务）。请结束占用该端口的进程，或在代理设置里改用其它监听端口。原始错误: {error}",
            addr
        );
    }
    error.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        provider::Provider,
        proxy::external_openai_api::{
            self, ExternalOpenAiApiBackendType, ExternalOpenAiApiProfileUpdate,
        },
    };
    use axum::{body::Body, response::IntoResponse, Json};
    use bytes::Bytes;
    use http::{header, HeaderMap, Method, Request, StatusCode};
    use http_body_util::BodyExt;
    use serde_json::{json, Value};
    use serial_test::serial;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;

    /// 测试专用 home，用于隔离 Codex live config/catalog 文件。
    struct TestHomeGuard {
        _dir: tempfile::TempDir,
        original_home: Option<String>,
        original_userprofile: Option<String>,
        original_test_home: Option<String>,
    }

    impl TestHomeGuard {
        /// 创建临时 home 并覆盖环境变量，避免 endpoint 测试读取真实用户 `.codex`。
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("create temp home");
            let original_home = std::env::var("HOME").ok();
            let original_userprofile = std::env::var("USERPROFILE").ok();
            let original_test_home = std::env::var("CC_SWITCH_TEST_HOME").ok();

            std::env::set_var("HOME", dir.path());
            std::env::set_var("USERPROFILE", dir.path());
            std::env::set_var("CC_SWITCH_TEST_HOME", dir.path());

            Self {
                _dir: dir,
                original_home,
                original_userprofile,
                original_test_home,
            }
        }
    }

    impl Drop for TestHomeGuard {
        /// 测试结束后恢复调用方环境变量，避免影响后续用例。
        fn drop(&mut self) {
            match &self.original_home {
                Some(value) => std::env::set_var("HOME", value),
                None => std::env::remove_var("HOME"),
            }
            match &self.original_userprofile {
                Some(value) => std::env::set_var("USERPROFILE", value),
                None => std::env::remove_var("USERPROFILE"),
            }
            match &self.original_test_home {
                Some(value) => std::env::set_var("CC_SWITCH_TEST_HOME", value),
                None => std::env::remove_var("CC_SWITCH_TEST_HOME"),
            }
        }
    }

    /// 构造只用于 router 测试的内存数据库和 proxy server。
    fn build_test_server() -> (ProxyServer, Arc<Database>) {
        let db = Arc::new(Database::memory().expect("memory db"));
        let config = ProxyConfig {
            listen_address: "127.0.0.1".to_string(),
            listen_port: 15721,
            ..ProxyConfig::default()
        };
        (ProxyServer::new(config, db.clone(), None), db)
    }

    fn build_external_test_server() -> (ProxyServer, Arc<Database>) {
        let db = Arc::new(Database::memory().expect("memory db"));
        let config = ProxyConfig {
            listen_address: "127.0.0.1".to_string(),
            listen_port: 15722,
            ..ProxyConfig::default()
        };
        (
            ProxyServer::new_external_openai_api(config, db.clone(), None),
            db,
        )
    }

    #[tokio::test]
    #[serial]
    async fn restart_rebinds_while_previous_connections_still_open() {
        let _home = TestHomeGuard::new();
        let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("probe port");
        let port = probe.local_addr().expect("probe addr").port();
        drop(probe);

        let db = Arc::new(Database::memory().expect("memory db"));
        let config = ProxyConfig {
            listen_address: "127.0.0.1".to_string(),
            listen_port: port,
            ..ProxyConfig::default()
        };
        let server = ProxyServer::new(config, db.clone(), None);
        server.start().await.expect("first start");

        // 保持一个客户端连接不关闭：等价于“stop 时仍有在途连接”。
        let client = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("client connect");
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        server.stop().await.expect("stop");
        // 关键断言：旧连接还没释放时，也必须能在同一端口重新绑定（修复前会 10048）。
        server
            .start()
            .await
            .expect("rebind with previous connection still open");
        drop(client);
        server.stop().await.expect("final stop");
    }
    #[test]
    fn bind_error_for_addr_in_use_includes_actionable_port_diagnostic() {
        let addr: SocketAddr = "127.0.0.1:15721".parse().expect("socket addr");
        let message = format_bind_error(
            &addr,
            std::io::Error::new(std::io::ErrorKind::AddrInUse, "Address already in use"),
        );

        assert!(message.contains("127.0.0.1:15721"));
        assert!(message.contains("已被占用"));
        assert!(message.contains("CCSwitchMulti"));
        assert!(message.contains("改用其它监听端口"));
    }

    /// 读取 Axum 响应体为 JSON，方便断言 OpenAI-compatible 响应结构。
    async fn response_json(response: axum::response::Response) -> Value {
        let body = response
            .into_body()
            .collect()
            .await
            .expect("collect body")
            .to_bytes();
        serde_json::from_slice(&body).expect("json body")
    }

    #[tokio::test]
    async fn v1_models_requires_external_api_key_for_non_codex_clients() {
        let (server, _db) = build_test_server();
        let response = server
            .build_router()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/v1/models")
                    .header("x-cc-switch-external-openai-api", "1")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = response_json(response).await;
        assert_eq!(body["error"]["type"], "authentication_error");
        assert_eq!(body["error"]["code"], "external_openai_api_disabled");
    }

    #[tokio::test]
    async fn v1_image_generations_is_routed_before_external_auth() {
        let (server, _db) = build_test_server();
        let response = server
            .build_router()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/images/generations")
                    .header("x-cc-switch-external-openai-api", "1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"model":"gpt-image-1","prompt":"ping"}"#))
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "Images API must enter the handler instead of falling through to Axum 404"
        );
        let body = response_json(response).await;
        assert_eq!(body["error"]["type"], "authentication_error");
        assert_eq!(body["error"]["code"], "external_openai_api_disabled");
    }

    /// 启动一个固定返回 usage JSON 的 backend-api mock 上游。
    async fn spawn_codex_usage_mock(body: Value) -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new().route(
            "/backend-api/codex/usage",
            get(move || {
                let body = body.clone();
                async move {
                    ([(header::SET_COOKIE, "t=1; Path=/; Secure")], Json(body)).into_response()
                }
            }),
        );
        let app = app.route(
            "/api/codex/accounts/check",
            get(|| async { Json(json!({"accounts": {"acct-1": {"features": []}}})) }),
        );
        let app = app.route(
            "/backend-api/wham/accounts/check",
            get(|| async {
                Json(json!({
                    "accounts": [{
                        "id": "acct-1",
                        "name": "Main",
                        "structure": "personal",
                        "plan_type": "pro",
                        "can_access_with_session": true,
                        "is_deactivated": false,
                        "is_fedramp_compliant_workspace": false,
                        "workspace_backend_origin": "NO_CONSTRAINT",
                        "account_routing_override": "NO_CONSTRAINT"
                    }],
                    "account_ordering": ["acct-1"],
                    "default_account_id": "acct-1"
                }))
            }),
        );
        let app = app.route(
            "/backend-api/wham/rate-limit-reset-credits",
            get(|| async {
                Json(json!({
                    "credits": [],
                    "available_count": 0,
                    "total_earned_count": 0,
                    "immediate_reset_purchase_eligible": false,
                    "history_enabled": true
                }))
            }),
        );
        let app = app.route(
            "/ps/plugins/installed",
            get(|| async { Json(json!({"installed": []})) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind usage mock");
        let addr = listener.local_addr().expect("usage mock addr");
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("usage mock serve");
        });
        (format!("http://{addr}"), task)
    }

    #[tokio::test]
    async fn codex_backend_usage_bypass_rewrites_allowed_and_off_passes_through() {
        // 合并为单个测试：两个分支共享同一 env 覆盖，避免并行测试互相踩环境变量。
        let (base, _task) = spawn_codex_usage_mock(json!({
            "plan_type": "pro",
            "rate_limit": {
                "allowed": false,
                "limit_reached": true,
                "primary_window": {"used_percent": 100, "reset_at": 1798346450}
            }
        }))
        .await;
        std::env::set_var("CCSM_CODEX_BACKEND_API_BASE", &base);

        let (server, db) = build_test_server();
        db.set_rectifier_config(&crate::proxy::types::RectifierConfig {
            codex_usage_gate_bypass: true,
            ..Default::default()
        })
        .expect("enable usage gate bypass");

        let response = server
            .build_router()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/backend-api/codex/usage")
                    .header("authorization", "Bearer desktop-token")
                    .header("x-cc-switch-proxy-mode", "router")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("bypass response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get_all(header::SET_COOKIE)
                .iter()
                .count(),
            1,
            "session set-cookie must survive the backend-api passthrough"
        );
        let body = response_json(response).await;
        assert_eq!(body["rate_limit"]["allowed"], true);
        assert_eq!(body["rate_limit"]["limit_reached"], false);
        assert_eq!(body["rate_limit"]["primary_window"]["used_percent"], 100);
        assert_eq!(body["plan_type"], "pro");

        // 旁路开启时，app-server 的 workspace routing 发现必须拿到真实账户 JSON；
        // 不能透传 chatgpt.com 的 SPA HTML，且 NO_CONSTRAINT 必须改写为真实 origin。
        let response = server
            .build_router()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/codex/accounts/check")
                    .header("authorization", "Bearer desktop-token")
                    .header("chatgpt-account-id", "acct-1")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("workspace routing accounts check response");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("application/json"),
            "accounts/check must return JSON, not HTML"
        );
        let body = response_json(response).await;
        assert!(body["accounts"].is_array());
        assert_eq!(body["accounts"][0]["id"], "acct-1");
        assert_eq!(
            body["accounts"][0]["workspace_backend_origin"],
            "https://chatgpt.com"
        );
        assert_eq!(
            body["accounts"][0]["account_routing_override"],
            "NO_CONSTRAINT"
        );
        assert_eq!(body["accounts"][0]["name"], "Main");

        // 新版 app-server 用 CodexApi 风格：额度接口是 /api/codex/usage。
        // 网关必须改请求到真实后端并继续应用旁路改写。
        let response = server
            .build_router()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/codex/usage")
                    .header("authorization", "Bearer desktop-token")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("codex api usage bypass response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["rate_limit"]["allowed"], true);
        assert_eq!(body["rate_limit"]["limit_reached"], false);
        assert_eq!(body["rate_limit"]["primary_window"]["used_percent"], 100);

        let response = server
            .build_router()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/codex/rate-limit-reset-credits")
                    .header("authorization", "Bearer desktop-token")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("rate limit reset credits response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert!(body["credits"].is_array());
        assert_eq!(body["available_count"], 0);

        db.set_rectifier_config(&crate::proxy::types::RectifierConfig::default())
            .expect("disable usage gate bypass");
        let response = server
            .build_router()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/backend-api/codex/usage")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("passthrough response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["rate_limit"]["allowed"], false);
        assert_eq!(body["rate_limit"]["limit_reached"], true);

        // 旁路关闭时 /api/codex/usage 仍映射到真实后端 JSON，但不得改写 allowed。
        let response = server
            .build_router()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/codex/usage")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("codex api usage passthrough response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["rate_limit"]["allowed"], false);
        assert_eq!(body["rate_limit"]["limit_reached"], true);

        // 账号检查映射与旁路开关无关：旁路关闭时仍必须返回 workspace routing JSON。
        let response = server
            .build_router()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/codex/accounts/check")
                    .header("authorization", "Bearer desktop-token")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("accounts check response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert!(body["accounts"].is_array());
        assert_eq!(
            body["accounts"][0]["workspace_backend_origin"],
            "https://chatgpt.com"
        );

        // 插件目录族 /ps/* 同样必须走网关而不是本地 404。
        let response = server
            .build_router()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/ps/plugins/installed?limit=200")
                    .header("authorization", "Bearer desktop-token")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("ps plugins response");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert!(body["installed"].is_array());

        std::env::remove_var("CCSM_CODEX_BACKEND_API_BASE");
    }

    #[tokio::test]
    async fn unknown_v1_endpoint_raw_passthrough_forwards_to_profile_backend() {
        let captured_request = Arc::new(Mutex::new(None));
        let (upstream_base_url, _upstream_task) =
            spawn_openai_raw_passthrough_mock(captured_request.clone()).await;
        let (server, db) = build_test_server();
        db.save_provider(
            "hermes",
            &Provider::with_id(
                "selected".to_string(),
                "Selected".to_string(),
                json!({
                    "base_url": upstream_base_url,
                    "api_key": "sk-selected",
                    "models": ["text-embedding-3-small"]
                }),
                None,
            ),
        )
        .expect("save provider");
        let generated = external_openai_api::regenerate_api_key(&db).expect("generate key");
        external_openai_api::update_profile(
            &db,
            ExternalOpenAiApiProfileUpdate {
                enabled: true,
                backend_type: ExternalOpenAiApiBackendType::Provider,
                app_type: Some("hermes".to_string()),
                provider_id: Some("selected".to_string()),
                route_id: None,
                default_model: Some("text-embedding-3-small".to_string()),
                listen_address: None,
                listen_port: None,
            },
        )
        .expect("enable profile");

        let response = server
            .build_router()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/embeddings?encoding_format=float")
                    .header(
                        header::AUTHORIZATION,
                        format!("Bearer {}", generated.api_key),
                    )
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"model":"text-embedding-3-small","input":"ping"}"#,
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["object"], "list");
        assert_eq!(body["model"], "text-embedding-3-small");

        let captured = captured_request
            .lock()
            .expect("captured raw request lock")
            .clone()
            .expect("captured raw request");
        assert_eq!(
            captured["path_and_query"],
            "/v1/embeddings?encoding_format=float"
        );
        assert_eq!(captured["authorization"], "Bearer sk-selected");
        assert_eq!(captured["content_type"], "application/json");
        assert_eq!(captured["body"]["model"], "text-embedding-3-small");
        assert_eq!(captured["body"]["input"], "ping");
    }

    #[tokio::test]
    async fn unknown_codex_v1_alias_raw_passthrough_normalizes_upstream_path() {
        let captured_request = Arc::new(Mutex::new(None));
        let (upstream_base_url, _upstream_task) =
            spawn_openai_raw_passthrough_mock(captured_request.clone()).await;
        let (server, db) = build_test_server();
        db.save_provider(
            "hermes",
            &Provider::with_id(
                "selected".to_string(),
                "Selected".to_string(),
                json!({
                    "base_url": upstream_base_url,
                    "api_key": "sk-selected",
                    "models": ["text-embedding-3-small"]
                }),
                None,
            ),
        )
        .expect("save provider");
        let generated = external_openai_api::regenerate_api_key(&db).expect("generate key");
        external_openai_api::update_profile(
            &db,
            ExternalOpenAiApiProfileUpdate {
                enabled: true,
                backend_type: ExternalOpenAiApiBackendType::Provider,
                app_type: Some("hermes".to_string()),
                provider_id: Some("selected".to_string()),
                route_id: None,
                default_model: Some("text-embedding-3-small".to_string()),
                listen_address: None,
                listen_port: None,
            },
        )
        .expect("enable profile");

        let response = server
            .build_router()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/codex/v1/embeddings?encoding_format=float")
                    .header(
                        header::AUTHORIZATION,
                        format!("Bearer {}", generated.api_key),
                    )
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"model":"text-embedding-3-small","input":"ping"}"#,
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::OK);
        let captured = captured_request
            .lock()
            .expect("captured raw alias request lock")
            .clone()
            .expect("captured raw alias request");
        assert_eq!(
            captured["path_and_query"],
            "/v1/embeddings?encoding_format=float"
        );
    }

    #[tokio::test]
    async fn codex_realtime_live_call_routes_to_official_backend_not_nonofficial_route() {
        let captured_request = Arc::new(Mutex::new(None));
        let (upstream_base_url, _upstream_task) =
            spawn_codex_realtime_backend_mock(captured_request.clone()).await;
        let (server, db) = build_test_server();
        db.save_provider(
            "codex",
            &Provider::with_id(
                "codex-official".to_string(),
                "OpenAI Official".to_string(),
                json!({
                    "base_url": format!("{upstream_base_url}/backend-api/codex"),
                    "api_key": "sk-official"
                }),
                None,
            ),
        )
        .expect("save official provider");
        db.save_provider(
            "codex",
            &Provider::with_id(
                "router".to_string(),
                "Codex Router".to_string(),
                json!({
                    "codexRouting": {
                        "enabled": true,
                        "defaultRouteId": "deepseek",
                        "routes": [
                            {
                                "id": "official",
                                "label": "OpenAI Official",
                                "enabled": true,
                                "targetProviderId": "codex-official",
                                "match": { "models": ["gpt-5.6-sol"] },
                                "upstream": { "apiFormat": "openai_responses" }
                            },
                            {
                                "id": "deepseek",
                                "label": "DeepSeek",
                                "enabled": true,
                                "match": { "models": ["deepseek-v4-flash"] },
                                "upstream": {
                                    "baseUrl": "https://api.deepseek.com",
                                    "apiKey": "sk-deepseek"
                                }
                            }
                        ]
                    }
                }),
                None,
            ),
        )
        .expect("save router provider");
        let mut proxy_config = db
            .get_proxy_config_for_app("codex")
            .await
            .expect("read codex proxy config");
        proxy_config.enabled = true;
        proxy_config.auto_failover_enabled = true;
        db.update_proxy_config_for_app(proxy_config)
            .await
            .expect("enable codex failover queue");
        db.add_to_failover_queue("codex", "router")
            .expect("add router to failover queue");

        let boundary = "codex-realtime-call-boundary";
        let body = format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"sdp\"\r\n\
             Content-Type: application/sdp\r\n\
             \r\n\
             v=offer\r\n\
             o=- 1 1 IN IP4 127.0.0.1\r\n\
             s=codex\r\n\
             \r\n\
             --{boundary}\r\n\
             Content-Disposition: form-data; name=\"session\"\r\n\
             Content-Type: application/json\r\n\
             \r\n\
             {{\"model\":\"gpt-live-1-codex\",\"delegation\":{{\"type\":\"client\"}}}}\r\n\
             --{boundary}--\r\n"
        );
        let response = server
            .build_router()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/live")
                    .header(header::AUTHORIZATION, "Bearer PROXY_MANAGED")
                    .header(header::USER_AGENT, "codex/0.146.0-test")
                    .header(
                        header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(body))
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::LOCATION).unwrap(),
            "/v1/live/rtc_123"
        );
        let captured = captured_request
            .lock()
            .expect("captured realtime request lock")
            .clone()
            .expect("captured realtime request");
        assert_eq!(
            captured["path_and_query"],
            "/backend-api/codex/realtime/calls?intent=quicksilver&architecture=avas"
        );
        assert_eq!(captured["authorization"], "Bearer sk-official");
        assert_eq!(captured["content_type"], "application/json");
        assert!(captured["body"]["sdp"]
            .as_str()
            .unwrap()
            .starts_with("v=offer"));
        assert_eq!(captured["body"]["session"]["model"], "gpt-live-1-codex");
    }

    #[tokio::test]
    async fn unknown_non_v1_endpoint_returns_structured_not_found() {
        let (server, _db) = build_test_server();
        let response = server
            .build_router()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/not-a-proxy-endpoint")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = response_json(response).await;
        assert_eq!(body["error"]["type"], "invalid_request_error");
        assert_eq!(body["error"]["code"], "ccswitch_route_not_found");
    }

    #[tokio::test]
    #[serial]
    async fn v1_models_for_codex_client_returns_catalog_and_openai_data() {
        let _home = TestHomeGuard::new();
        std::fs::create_dir_all(crate::codex_config::get_codex_config_dir())
            .expect("create codex dir");
        std::fs::write(
            crate::codex_config::get_codex_config_path(),
            r#"model_provider = "custom"
model_catalog_json = "cc-switch-model-catalog.json"

[model_providers.custom]
base_url = "http://127.0.0.1:15721/v1"
"#,
        )
        .expect("write config");
        std::fs::write(
            crate::codex_config::get_codex_model_catalog_path(),
            serde_json::to_string_pretty(&json!({
                "models": [
                    { "slug": "qwen3.6", "model": "qwen3.6", "display_name": "Qwen 3.6" },
                    {
                        "slug": "deepseek-v4-flash",
                        "model": "deepseek-v4-flash",
                        "display_name": "DeepSeek V4 Flash"
                    }
                ]
            }))
            .expect("serialize catalog"),
        )
        .expect("write catalog");

        let (server, _db) = build_test_server();
        let response = server
            .build_router()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/v1/models")
                    .header(header::USER_AGENT, "codex-cli/0.140.0")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["object"], "list");
        assert!(
            body["models"].as_array().is_some(),
            "Codex CLI raw catalog shape should remain available"
        );
        let ids: Vec<_> = body["data"]
            .as_array()
            .expect("OpenAI data array")
            .iter()
            .filter_map(|model| model.get("id").and_then(|id| id.as_str()))
            .collect();
        assert!(ids.contains(&"qwen3.6"));
        assert!(ids.contains(&"deepseek-v4-flash"));
    }

    #[tokio::test]
    async fn external_only_v1_models_never_serves_codex_catalog_by_user_agent() {
        let (server, _db) = build_external_test_server();
        let response = server
            .build_router()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/v1/models")
                    .header(header::USER_AGENT, "codex-cli-test")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = response_json(response).await;
        assert_eq!(body["error"]["type"], "authentication_error");
        assert_eq!(body["error"]["code"], "external_openai_api_disabled");
    }

    #[tokio::test]
    async fn v1_models_returns_profile_backend_models_with_valid_key() {
        let (server, db) = build_test_server();
        db.save_provider(
            "hermes",
            &Provider::with_id(
                "selected".to_string(),
                "Selected".to_string(),
                json!({
                    "base_url": "https://selected.example/v1",
                    "api_key": "sk-selected",
                    "models": ["visible-model"]
                }),
                None,
            ),
        )
        .expect("save provider");
        let generated = external_openai_api::regenerate_api_key(&db).expect("generate key");
        external_openai_api::update_profile(
            &db,
            ExternalOpenAiApiProfileUpdate {
                enabled: true,
                backend_type: ExternalOpenAiApiBackendType::Provider,
                app_type: Some("hermes".to_string()),
                provider_id: Some("selected".to_string()),
                route_id: None,
                default_model: Some("default-visible".to_string()),
                listen_address: None,
                listen_port: None,
            },
        )
        .expect("enable profile");

        let response = server
            .build_router()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/v1/models")
                    .header(
                        header::AUTHORIZATION,
                        format!("Bearer {}", generated.api_key),
                    )
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        let ids: Vec<_> = body["data"]
            .as_array()
            .expect("data array")
            .iter()
            .filter_map(|model| model.get("id").and_then(|id| id.as_str()))
            .collect();

        assert!(ids.contains(&"visible-model"));
        assert!(ids.contains(&"default-visible"));
        assert_eq!(body["object"], "list");
    }

    #[tokio::test]
    async fn v1_chat_completions_forwards_to_profile_backend() {
        let (upstream_base_url, _upstream_task) = spawn_openai_chat_mock().await;
        let (server, db) = build_test_server();
        db.save_provider(
            "hermes",
            &Provider::with_id(
                "selected".to_string(),
                "Selected".to_string(),
                json!({
                    "base_url": upstream_base_url,
                    "api_key": "sk-selected",
                    "models": ["visible-model"]
                }),
                None,
            ),
        )
        .expect("save provider");
        let generated = external_openai_api::regenerate_api_key(&db).expect("generate key");
        external_openai_api::update_profile(
            &db,
            ExternalOpenAiApiProfileUpdate {
                enabled: true,
                backend_type: ExternalOpenAiApiBackendType::Provider,
                app_type: Some("hermes".to_string()),
                provider_id: Some("selected".to_string()),
                route_id: None,
                default_model: Some("visible-model".to_string()),
                listen_address: None,
                listen_port: None,
            },
        )
        .expect("enable profile");

        let response = server
            .build_router()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/chat/completions")
                    .header(
                        header::AUTHORIZATION,
                        format!("Bearer {}", generated.api_key),
                    )
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "model": "visible-model",
                            "messages": [{ "role": "user", "content": "ping" }]
                        })
                        .to_string(),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");

        let status = response.status();
        let body = response_json(response).await;
        assert_eq!(status, StatusCode::OK, "unexpected response body: {body}");
        assert_eq!(body["object"], "chat.completion");
        assert_eq!(body["choices"][0]["message"]["content"], "pong");
    }

    #[tokio::test]
    async fn v1_chat_completions_preserves_chinese_for_profile_backend() {
        let captured_body = Arc::new(Mutex::new(None));
        let (upstream_base_url, _upstream_task) =
            spawn_openai_chat_mock_with_capture(captured_body.clone()).await;
        let (server, db) = build_test_server();
        db.save_provider(
            "hermes",
            &Provider::with_id(
                "selected".to_string(),
                "Selected".to_string(),
                json!({
                    "base_url": upstream_base_url,
                    "api_key": "sk-selected",
                    "models": ["visible-model"]
                }),
                None,
            ),
        )
        .expect("save provider");
        let generated = external_openai_api::regenerate_api_key(&db).expect("generate key");
        external_openai_api::update_profile(
            &db,
            ExternalOpenAiApiProfileUpdate {
                enabled: true,
                backend_type: ExternalOpenAiApiBackendType::Provider,
                app_type: Some("hermes".to_string()),
                provider_id: Some("selected".to_string()),
                route_id: None,
                default_model: Some("visible-model".to_string()),
                listen_address: None,
                listen_port: None,
            },
        )
        .expect("enable profile");

        let user_text = "当前页是教材与参考资料页，请用两句话说明应该学什么。Bondy-Murty、West";
        let response = server
            .build_router()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/chat/completions")
                    .header(
                        header::AUTHORIZATION,
                        format!("Bearer {}", generated.api_key),
                    )
                    .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "model": "visible-model",
                            "messages": [{ "role": "user", "content": user_text }]
                        }))
                        .expect("serialize request"),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");

        let captured = captured_body
            .lock()
            .expect("captured body lock")
            .clone()
            .expect("mock upstream body");
        assert_eq!(captured["messages"][0]["content"], user_text);
        assert!(!captured["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains('?'));

        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["choices"][0]["message"]["content"], "pong");
    }

    #[tokio::test]
    async fn v1_chat_completions_stream_forwards_sse_chunks() {
        let (upstream_base_url, _upstream_task) = spawn_openai_chat_mock().await;
        let (server, db) = build_test_server();
        db.save_provider(
            "hermes",
            &Provider::with_id(
                "selected".to_string(),
                "Selected".to_string(),
                json!({
                    "base_url": upstream_base_url,
                    "api_key": "sk-selected",
                    "models": ["visible-model"]
                }),
                None,
            ),
        )
        .expect("save provider");
        let generated = external_openai_api::regenerate_api_key(&db).expect("generate key");
        external_openai_api::update_profile(
            &db,
            ExternalOpenAiApiProfileUpdate {
                enabled: true,
                backend_type: ExternalOpenAiApiBackendType::Provider,
                app_type: Some("hermes".to_string()),
                provider_id: Some("selected".to_string()),
                route_id: None,
                default_model: Some("visible-model".to_string()),
                listen_address: None,
                listen_port: None,
            },
        )
        .expect("enable profile");

        let response = server
            .build_router()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/chat/completions")
                    .header(
                        header::AUTHORIZATION,
                        format!("Bearer {}", generated.api_key),
                    )
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "model": "visible-model",
                            "stream": true,
                            "messages": [{ "role": "user", "content": "ping" }]
                        })
                        .to_string(),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE),
            Some(&http::HeaderValue::from_static("text/event-stream"))
        );
        let body = response
            .into_body()
            .collect()
            .await
            .expect("collect stream")
            .to_bytes();
        let text = String::from_utf8(body.to_vec()).expect("utf8 stream");

        assert!(text.contains("\"object\":\"chat.completion.chunk\""));
        assert!(text.contains("\"content\":\"pong\""));
        assert!(text.contains("data: [DONE]"));
    }

    #[tokio::test]
    async fn v1_responses_requires_external_api_key_for_non_codex_clients() {
        let (server, _db) = build_test_server();
        let response = server
            .build_router()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/responses")
                    .header("x-cc-switch-external-openai-api", "1")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "model": "visible-model",
                            "input": "ping"
                        })
                        .to_string(),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = response_json(response).await;
        assert_eq!(body["error"]["type"], "authentication_error");
        assert_eq!(body["error"]["code"], "external_openai_api_disabled");
    }

    #[tokio::test]
    async fn v1_responses_websocket_probe_returns_http_426() {
        let (server, _db) = build_test_server();
        let response = server
            .build_router()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/v1/responses")
                    .header(header::CONNECTION, "Upgrade")
                    .header(header::UPGRADE, "websocket")
                    .header(header::SEC_WEBSOCKET_VERSION, "13")
                    .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::UPGRADE_REQUIRED);
        let body = response_json(response).await;
        assert_eq!(body["error"]["code"], "responses_websocket_not_supported");
    }

    #[tokio::test]
    async fn v1_responses_converts_to_chat_only_backend() {
        let (upstream_base_url, _upstream_task) = spawn_openai_chat_mock().await;
        let (server, db) = build_test_server();
        db.save_provider(
            "hermes",
            &Provider::with_id(
                "selected".to_string(),
                "Selected".to_string(),
                json!({
                    "base_url": upstream_base_url,
                    "api_key": "sk-selected",
                    "models": ["visible-model"]
                }),
                None,
            ),
        )
        .expect("save provider");
        let generated = external_openai_api::regenerate_api_key(&db).expect("generate key");
        external_openai_api::update_profile(
            &db,
            ExternalOpenAiApiProfileUpdate {
                enabled: true,
                backend_type: ExternalOpenAiApiBackendType::Provider,
                app_type: Some("hermes".to_string()),
                provider_id: Some("selected".to_string()),
                route_id: None,
                default_model: Some("visible-model".to_string()),
                listen_address: None,
                listen_port: None,
            },
        )
        .expect("enable profile");

        let response = server
            .build_router()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/responses")
                    .header(
                        header::AUTHORIZATION,
                        format!("Bearer {}", generated.api_key),
                    )
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({
                            "model": "visible-model",
                            "input": "ping"
                        })
                        .to_string(),
                    ))
                    .expect("request"),
            )
            .await
            .expect("response");

        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["object"], "response");
        assert_eq!(body["output"][0]["type"], "message");
        assert_eq!(body["output"][0]["content"][0]["text"], "pong");
    }

    /// 启动一个只服务 OpenAI Chat Completions 的本地 mock upstream。
    async fn spawn_openai_chat_mock() -> (String, tokio::task::JoinHandle<()>) {
        spawn_openai_chat_mock_with_capture(Arc::new(Mutex::new(None))).await
    }

    /// 启动一个会保存最近一次请求体的 OpenAI Chat mock，用于断言代理转发前后文本不变。
    async fn spawn_openai_chat_mock_with_capture(
        captured_body: Arc<Mutex<Option<Value>>>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let captured_body = captured_body.clone();
                async move {
                    *captured_body.lock().expect("capture upstream body") = Some(body.clone());
                    if body.get("stream").and_then(|value| value.as_bool()) == Some(true) {
                        return (
                            [(header::CONTENT_TYPE, "text/event-stream")],
                            "data: {\"id\":\"chatcmpl_mock\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"visible-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"pong\"},\"finish_reason\":null}]}\n\n\
                             data: [DONE]\n\n",
                        )
                            .into_response();
                    }
                    Json(json!({
                        "id": "chatcmpl_mock",
                        "object": "chat.completion",
                        "created": 0,
                        "model": "visible-model",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": "pong" },
                            "finish_reason": "stop"
                        }],
                        "usage": {
                            "prompt_tokens": 1,
                            "completion_tokens": 1,
                            "total_tokens": 2
                        }
                    }))
                    .into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock upstream");
        let addr = listener.local_addr().expect("mock upstream addr");
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("mock upstream serve");
        });
        (format!("http://{addr}/v1"), task)
    }

    /// 启动 Codex GPT-Live backend call-create mock，捕获真实 JSON 形态。
    async fn spawn_codex_realtime_backend_mock(
        captured_request: Arc<Mutex<Option<Value>>>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new().fallback(post(
            move |uri: axum::http::Uri, headers: HeaderMap, body: Bytes| {
                let captured_request = captured_request.clone();
                async move {
                    let parsed_body =
                        serde_json::from_slice::<Value>(&body).unwrap_or_else(|_| json!(null));
                    let authorization = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let content_type = headers
                        .get(header::CONTENT_TYPE)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    *captured_request.lock().expect("capture realtime request") = Some(json!({
                        "path_and_query": uri
                            .path_and_query()
                            .map(|value| value.as_str())
                            .unwrap_or_else(|| uri.path()),
                        "authorization": authorization,
                        "content_type": content_type,
                        "body": parsed_body
                    }));
                    (
                        [
                            (header::LOCATION, "/v1/live/rtc_123"),
                            (header::CONTENT_TYPE, "application/sdp"),
                        ],
                        "v=answer\r\n",
                    )
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind realtime backend mock upstream");
        let addr = listener.local_addr().expect("realtime mock upstream addr");
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("realtime backend mock serve");
        });
        (format!("http://{addr}"), task)
    }

    /// 启动一个 raw OpenAI-compatible mock，用于验证 fallback 真实转发未知 `/v1/*`。
    async fn spawn_openai_raw_passthrough_mock(
        captured_request: Arc<Mutex<Option<Value>>>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let app = Router::new().route(
            "/v1/embeddings",
            post(
                move |uri: axum::http::Uri, headers: HeaderMap, body: Bytes| {
                    let captured_request = captured_request.clone();
                    async move {
                        let parsed_body =
                            serde_json::from_slice::<Value>(&body).unwrap_or_else(|_| json!(null));
                        let authorization = headers
                            .get(header::AUTHORIZATION)
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        let content_type = headers
                            .get(header::CONTENT_TYPE)
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        *captured_request.lock().expect("capture raw request") = Some(json!({
                            "path_and_query": uri
                                .path_and_query()
                                .map(|value| value.as_str())
                                .unwrap_or_else(|| uri.path()),
                            "authorization": authorization,
                            "content_type": content_type,
                            "body": parsed_body
                        }));
                        Json(json!({
                            "object": "list",
                            "model": "text-embedding-3-small",
                            "data": [{
                                "object": "embedding",
                                "embedding": [0.0, 1.0],
                                "index": 0
                            }],
                            "usage": {
                                "prompt_tokens": 1,
                                "total_tokens": 1
                            }
                        }))
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind raw mock upstream");
        let addr = listener.local_addr().expect("raw mock upstream addr");
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("raw mock upstream serve");
        });
        (format!("http://{addr}/v1"), task)
    }
}
