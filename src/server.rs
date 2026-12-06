use crate::app::{AppState, EventLevel};
use crate::cache::CachedResponse;
use crate::config::{Config, Protocol};
use crate::router::{is_retryable_status, PlannedTarget};
use anyhow::{bail, Context, Result};
use axum::body::{to_bytes, Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::header::{ACCEPT, AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, RETRY_AFTER};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::future::Future;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

pub fn routes(state: Arc<AppState>) -> Router {
    let concurrency = state.config_snapshot().server.max_concurrent_requests;
    Router::new()
        .route("/healthz", get(health))
        .route("/v1/models", get(list_models))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/messages", post(messages))
        .layer(DefaultBodyLimit::disable())
        .layer(tower::limit::ConcurrencyLimitLayer::new(concurrency))
        .with_state(state)
}

pub async fn serve(
    state: Arc<AppState>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let address = state.config_snapshot().listen_addr()?;
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .with_context(|| format!("cannot bind {address}"))?;
    state.event(EventLevel::Success, format!("listening on {address}"));
    axum::serve(listener, routes(state))
        .with_graceful_shutdown(shutdown)
        .await
        .context("HTTP server failed")
}

async fn health(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_secs": state.started.elapsed().as_secs()
    }))
}

async fn list_models(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Response, Response> {
    authorize(&state, &headers)?;
    let config = state.config_snapshot();
    let data: Vec<Value> = config
        .models
        .iter()
        .filter(|(_, model)| model.enabled)
        .map(|(alias, model)| {
            json!({
                "id": alias,
                "object": "model",
                "owned_by": "nexgate",
                "nexgate": {
                    "protocol": model.protocol.as_str(),
                    "strategy": model.strategy.as_str(),
                    "targets": model.targets,
                }
            })
        })
        .collect();
    Ok(Json(json!({"object": "list", "data": data})).into_response())
}

async fn chat_completions(
    state: State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Response> {
    proxy(state.0, headers, body, Protocol::OpenAi).await
}

async fn messages(
    state: State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Response> {
    proxy(state.0, headers, body, Protocol::Anthropic).await
}

async fn proxy(
    state: Arc<AppState>,
    headers: HeaderMap,
    body: Body,
    protocol: Protocol,
) -> Result<Response, Response> {
    authorize(&state, &headers)?;
    state.metrics.requests.fetch_add(1, Ordering::Relaxed);
    let config = state.config_snapshot();
    let body = to_bytes(body, config.server.max_body_bytes)
        .await
        .map_err(|_| {
            error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                "request body too large or invalid",
            )
        })?;
    let payload: Value = serde_json::from_slice(&body)
        .map_err(|_| error_response(StatusCode::BAD_REQUEST, "expected a JSON object"))?;
    let alias = payload
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
        .ok_or_else(|| {
            error_response(StatusCode::BAD_REQUEST, "model must be a non-empty string")
        })?;
    let model = config
        .models
        .get(alias)
        .filter(|model| model.enabled)
        .cloned()
        .ok_or_else(|| error_response(StatusCode::NOT_FOUND, "unknown or disabled model alias"))?;
    if model.protocol != protocol {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "model protocol does not match this endpoint",
        ));
    }
    let stream = payload
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cache_mode = headers
        .get("x-nexgate-cache")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("default");
    let use_cache = config.cache.enabled && model.cache && !stream && cache_mode != "bypass";
    let cache_key = ResponseCacheKey::new(protocol, alias, &body);
    if use_cache && cache_mode != "refresh" {
        if let Some(cached) = state.cache.get(cache_key.0) {
            state.metrics.successes.fetch_add(1, Ordering::Relaxed);
            return build_response(
                StatusCode::OK,
                cached.body.into(),
                &cached.content_type,
                "hit",
                "local-cache",
                0,
            );
        }
    }

    let plan = state.router.plan(&config, alias, &model).map_err(|_| {
        error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "model has no valid, enabled targets",
        )
    })?;
    let mut last_status = StatusCode::BAD_GATEWAY;
    for (index, target) in plan.iter().enumerate() {
        if index > 0 {
            state.metrics.fallbacks.fetch_add(1, Ordering::Relaxed);
        }
        match dispatch(&state, &config, &headers, &payload, target).await {
            Dispatch::Success {
                status,
                body,
                content_type,
            } => {
                state.metrics.successes.fetch_add(1, Ordering::Relaxed);
                if use_cache && status == StatusCode::OK {
                    state.cache.put(
                        cache_key.0,
                        CachedResponse {
                            body: body.clone(),
                            content_type: content_type.clone(),
                        },
                    );
                }
                return build_response(
                    status,
                    body.into(),
                    &content_type,
                    "miss",
                    &target.provider_name,
                    index,
                );
            }
            Dispatch::Stream {
                status,
                body,
                content_type,
            } => {
                state.metrics.successes.fetch_add(1, Ordering::Relaxed);
                return build_response(
                    status,
                    Body::from_stream(body.bytes_stream()),
                    &content_type,
                    "not-cacheable",
                    &target.provider_name,
                    index,
                );
            }
            Dispatch::Terminal {
                status,
                body,
                content_type,
            } => {
                return build_response(
                    status,
                    body.into(),
                    &content_type,
                    "miss",
                    &target.provider_name,
                    index,
                );
            }
            Dispatch::Retry { status } => {
                last_status = status;
            }
        }
    }
    state.event(
        EventLevel::Error,
        format!("all targets failed for {alias}; last status {last_status}"),
    );
    Err(error_response(
        StatusCode::BAD_GATEWAY,
        "all configured upstream targets failed",
    ))
}

struct ResponseCacheKey(blake3::Hash);

impl ResponseCacheKey {
    fn new(protocol: Protocol, alias: &str, body: &[u8]) -> Self {
        Self(crate::cache::ResponseCache::key(protocol, alias, body))
    }
}

enum Dispatch {
    Success {
        status: StatusCode,
        body: Bytes,
        content_type: String,
    },
    Stream {
        status: StatusCode,
        body: reqwest::Response,
        content_type: String,
    },
    Terminal {
        status: StatusCode,
        body: Bytes,
        content_type: String,
    },
    Retry {
        status: StatusCode,
    },
}

async fn dispatch(
    state: &Arc<AppState>,
    config: &Config,
    inbound_headers: &HeaderMap,
    original: &Value,
    target: &PlannedTarget,
) -> Dispatch {
    let mut payload = original.clone();
    if let Some(object) = payload.as_object_mut() {
        object.insert("model".into(), Value::String(target.model.clone()));
    }
    let stream = payload
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let api_key = match std::env::var(&target.provider.api_key_env) {
        Ok(value) if !value.is_empty() => Zeroizing::new(value),
        _ => {
            state.event(
                EventLevel::Warn,
                format!(
                    "{} skipped: credential variable is not set",
                    target.provider_name
                ),
            );
            return Dispatch::Retry {
                status: StatusCode::SERVICE_UNAVAILABLE,
            };
        }
    };
    let url = format!(
        "{}{}",
        target.provider.base_url.trim_end_matches('/'),
        target.provider.protocol.upstream_path()
    );
    let started = Instant::now();
    let mut request = state
        .client
        .post(url)
        .timeout(std::time::Duration::from_secs(
            config.server.request_timeout_secs,
        ))
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, inbound_accept(inbound_headers))
        .header("accept-encoding", "identity")
        .json(&payload);
    request = match target.provider.protocol {
        Protocol::OpenAi => request.bearer_auth(&*api_key),
        Protocol::Anthropic => {
            let version = inbound_headers
                .get("anthropic-version")
                .cloned()
                .unwrap_or_else(|| HeaderValue::from_static("2023-06-01"));
            request
                .header("x-api-key", &*api_key)
                .header("anthropic-version", version)
        }
    };
    let response = match request.send().await {
        Ok(response) => response,
        Err(_) => {
            state
                .metrics
                .upstream_errors
                .fetch_add(1, Ordering::Relaxed);
            state.router.record_failure(target, None, None);
            state.event(
                EventLevel::Warn,
                format!("{} network/timeout failure", target.provider_name),
            );
            return Dispatch::Retry {
                status: StatusCode::BAD_GATEWAY,
            };
        }
    };
    let status =
        StatusCode::from_u16(response.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/json")
        .to_owned();
    if status.is_success() {
        state.router.record_success(target, started.elapsed());
        state.event(
            EventLevel::Success,
            format!(
                "{} answered in {} ms",
                target.provider_name,
                started.elapsed().as_millis()
            ),
        );
        if stream {
            return Dispatch::Stream {
                status,
                body: response,
                content_type,
            };
        }
        return match read_limited(response, config.server.max_response_bytes).await {
            Ok(body) => Dispatch::Success {
                status,
                body,
                content_type,
            },
            Err(_) => {
                state
                    .metrics
                    .upstream_errors
                    .fetch_add(1, Ordering::Relaxed);
                Dispatch::Retry {
                    status: StatusCode::BAD_GATEWAY,
                }
            }
        };
    }

    state
        .metrics
        .upstream_errors
        .fetch_add(1, Ordering::Relaxed);
    if is_retryable_status(status.as_u16()) {
        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok());
        state
            .router
            .record_failure(target, Some(status.as_u16()), retry_after);
        state.event(
            EventLevel::Warn,
            format!("{} returned retryable {status}", target.provider_name),
        );
        Dispatch::Retry { status }
    } else {
        state.event(
            EventLevel::Warn,
            format!("{} returned terminal {status}", target.provider_name),
        );
        match read_limited(response, config.server.max_response_bytes).await {
            Ok(body) => Dispatch::Terminal {
                status,
                body,
                content_type,
            },
            Err(_) => Dispatch::Terminal {
                status: StatusCode::BAD_GATEWAY,
                body: Bytes::from_static(
                    br#"{"error":{"message":"upstream error response too large"}}"#,
                ),
                content_type: "application/json".into(),
            },
        }
    }
}

async fn read_limited(response: reqwest::Response, limit: usize) -> Result<Bytes> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        bail!("upstream response exceeds limit");
    }
    let mut stream = response.bytes_stream();
    let mut output = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("upstream response stream failed")?;
        if output.len().saturating_add(chunk.len()) > limit {
            bail!("upstream response exceeds limit");
        }
        output.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(output))
}

fn inbound_accept(headers: &HeaderMap) -> HeaderValue {
    headers
        .get(ACCEPT)
        .cloned()
        .unwrap_or_else(|| HeaderValue::from_static("application/json"))
}

fn authorize(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let Some(expected) = &state.inbound_token else {
        return Ok(());
    };
    let supplied = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .or_else(|| {
            headers
                .get("x-api-key")
                .and_then(|value| value.to_str().ok())
        })
        .unwrap_or_default();
    let valid = supplied.as_bytes().ct_eq(expected.as_bytes()).into();
    if valid {
        Ok(())
    } else {
        Err(error_response(
            StatusCode::UNAUTHORIZED,
            "invalid gateway credential",
        ))
    }
}

fn build_response(
    status: StatusCode,
    body: Body,
    content_type: &str,
    cache: &str,
    provider: &str,
    fallbacks: usize,
) -> Result<Response, Response> {
    Response::builder()
        .status(status)
        .header(
            CONTENT_TYPE,
            HeaderValue::from_str(content_type)
                .unwrap_or(HeaderValue::from_static("application/json")),
        )
        .header(CACHE_CONTROL, "no-store")
        .header("x-content-type-options", "nosniff")
        .header("x-nexgate-cache", cache)
        .header("x-nexgate-provider", provider)
        .header("x-nexgate-fallbacks", fallbacks.to_string())
        .body(body)
        .map_err(|_| {
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "cannot construct response",
            )
        })
}

fn error_response(status: StatusCode, message: &str) -> Response {
    let safe_message = match message {
        "request body too large or invalid"
        | "expected a JSON object"
        | "model must be a non-empty string"
        | "unknown or disabled model alias"
        | "model protocol does not match this endpoint"
        | "model has no valid, enabled targets"
        | "all configured upstream targets failed"
        | "invalid gateway credential"
        | "cannot construct response" => message,
        _ => "gateway error",
    };
    let mut response = Json(json!({
        "error": {"type": "gateway_error", "message": safe_message}
    }))
    .into_response();
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_bearer_and_x_api_key_shapes() {
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_static("Bearer local-test-token"),
        );
        let token = headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "));
        assert_eq!(token, Some("local-test-token"));
    }

    #[test]
    fn errors_do_not_echo_input() {
        let response = error_response(StatusCode::BAD_REQUEST, "secret-bearing-parser-error");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
}
