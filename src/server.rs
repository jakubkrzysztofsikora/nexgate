use crate::app::{AppState, EventLevel};
use crate::cache::CachedResponse;
use crate::config::{Config, Model, Protocol};
use crate::router::{is_retryable_status, PlannedTarget};
use anyhow::{bail, Context, Result};
use axum::body::{to_bytes, Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::header::{ACCEPT, AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, RETRY_AFTER};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{Stream, StreamExt};
use serde_json::{json, Value};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

const FORWARDED_UPSTREAM_HEADERS: [&str; 2] = ["anthropic-beta", "openai-beta"];

pub fn routes(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/healthz", get(health))
        .route("/health/liveliness", get(liveliness))
        .route("/health/readiness", get(readiness))
        .route("/metrics", get(metrics))
        .route("/metrics/", get(metrics))
        .route("/model/info", get(model_info))
        .route("/v1/models", get(list_models))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/embeddings", post(embeddings))
        .route("/v1/messages", post(messages))
        .route("/v1/messages/count_tokens", post(count_tokens))
        .route("/v1/responses", post(responses))
        .layer(DefaultBodyLimit::disable())
        .with_state(state)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Endpoint {
    ChatCompletions,
    Embeddings,
    Messages,
    CountTokens,
    Responses,
}

impl Endpoint {
    fn protocol(self) -> Protocol {
        match self {
            Self::ChatCompletions | Self::Embeddings => Protocol::OpenAi,
            Self::Messages | Self::CountTokens => Protocol::Anthropic,
            Self::Responses => Protocol::ChatGpt,
        }
    }

    fn upstream_path(self) -> &'static str {
        match self {
            Self::ChatCompletions => "/chat/completions",
            Self::Embeddings => "/embeddings",
            Self::Messages => "/messages",
            Self::CountTokens => "/messages/count_tokens",
            Self::Responses => "/responses",
        }
    }

    fn cacheable(self) -> bool {
        matches!(self, Self::ChatCompletions)
    }

    fn streams(self) -> bool {
        matches!(
            self,
            Self::ChatCompletions | Self::Messages | Self::Responses
        )
    }

    fn spend_call_type(self) -> &'static str {
        match self {
            Self::ChatCompletions => "acompletion",
            Self::Embeddings => "aembedding",
            Self::Messages | Self::CountTokens => "anthropic_messages",
            Self::Responses => "aresponses",
        }
    }
}

pub async fn serve(
    state: Arc<AppState>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let addresses = state.config_snapshot().listen_addrs()?;
    let mut listeners = Vec::with_capacity(addresses.len());
    for address in &addresses {
        let listener = tokio::net::TcpListener::bind(address)
            .await
            .with_context(|| format!("cannot bind {address}"))?;
        listeners.push(listener);
    }
    for address in &addresses {
        state.event(EventLevel::Success, format!("listening on {address}"));
    }
    let (stop, wait) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown.await;
        let _ = stop.send(true);
    });
    let mut tasks = Vec::with_capacity(listeners.len());
    for listener in listeners {
        let state = Arc::clone(&state);
        let mut wait = wait.clone();
        tasks.push(tokio::spawn(async move {
            axum::serve(listener, routes(state))
                .with_graceful_shutdown(async move {
                    while !*wait.borrow() {
                        if wait.changed().await.is_err() {
                            break;
                        }
                    }
                })
                .await
        }));
    }
    for task in tasks {
        task.await
            .context("listener task panicked")?
            .context("HTTP server failed")?;
    }
    Ok(())
}

async fn health(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    Json(json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_secs": state.started.elapsed().as_secs()
    }))
}

async fn liveliness() -> impl IntoResponse {
    Json(json!("I'm alive!"))
}

async fn readiness(State(state): State<Arc<AppState>>) -> Response {
    if !state.keys.enabled() {
        return Json(json!({"status": "healthy", "db": "not_applicable"})).into_response();
    }
    // Unauthenticated and unthrottled: never let a poller queue behind the
    // key-store client mutex. One probe at a time; contention reports healthy
    // with the probe skipped rather than blocking.
    let Ok(_permit) = state.admission.clone().try_acquire_owned() else {
        return Json(json!({"status": "healthy", "db": "not_checked"})).into_response();
    };
    let probe = tokio::time::timeout(Duration::from_secs(3), async {
        let mut probe = state.keys.ping().await;
        for delay in [200_u64, 500] {
            if probe.is_ok() {
                break;
            }
            // A cold start can lose the first connect race; two retries keep
            // readiness from flapping without widening the budget much.
            tokio::time::sleep(Duration::from_millis(delay)).await;
            probe = state.keys.ping().await;
        }
        probe
    })
    .await
    .unwrap_or_else(|_| Err("key store probe budget exhausted".to_string()));
    match probe {
        Ok(()) => Json(json!({"status": "healthy", "db": "connected"})).into_response(),
        Err(reason) => {
            eprintln!("readiness: {reason}");
            state.event(EventLevel::Error, format!("readiness: {reason}"));
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"status": "unhealthy", "db": "unreachable"})),
            )
                .into_response()
        }
    }
}

async fn list_models(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Response, Response> {
    let _permit = admit(&state).await?;
    authorize(&state, &headers).await?;
    let config = state.config_snapshot();
    let mut data: Vec<Value> = config
        .models
        .iter()
        .filter(|(_, model)| model.enabled)
        .map(|(alias, model)| model_entry(alias, model))
        .collect();
    for (alias, target) in &config.aliases {
        if let Some(model) = config.models.get(target) {
            if model.enabled {
                data.push(model_entry(alias, model));
            }
        }
    }
    Ok(Json(json!({"object": "list", "data": data})).into_response())
}

fn model_entry(alias: &str, model: &Model) -> Value {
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
}

async fn chat_completions(
    state: State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Response> {
    proxy(state.0, headers, body, Endpoint::ChatCompletions).await
}

async fn embeddings(
    state: State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Response> {
    proxy(state.0, headers, body, Endpoint::Embeddings).await
}

async fn messages(
    state: State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Response> {
    proxy(state.0, headers, body, Endpoint::Messages).await
}

async fn count_tokens(
    state: State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Response> {
    proxy(state.0, headers, body, Endpoint::CountTokens).await
}

async fn model_info(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Response, Response> {
    let _permit = admit(&state).await?;
    authorize(&state, &headers).await?;
    let config = state.config_snapshot();
    let mut data: Vec<Value> = config
        .models
        .iter()
        .filter(|(_, model)| model.enabled)
        .map(|(alias, model)| info_entry(alias, model))
        .collect();
    for (alias, target) in &config.aliases {
        if let Some(model) = config.models.get(target) {
            if model.enabled {
                data.push(info_entry(alias, model));
            }
        }
    }
    Ok(Json(json!({"data": data})).into_response())
}

fn info_entry(alias: &str, model: &Model) -> Value {
    let backend = model
        .targets
        .first()
        .and_then(|target| target.split_once('/'))
        .map(|(_, upstream)| upstream)
        .unwrap_or_default();
    json!({
        "model_name": alias,
        "litellm_params": {
            "model": format!("{}/{}", model.protocol.as_str(), backend),
        },
        "model_info": {
            "mode": model.info.mode.clone().unwrap_or_else(|| "chat".to_string()),
            "max_input_tokens": model.info.max_input_tokens,
            "max_output_tokens": model.info.max_output_tokens,
            "supports_reasoning": model.info.supports_reasoning.unwrap_or(false),
            "supports_vision": model.info.supports_vision.unwrap_or(false),
            "supports_function_calling": model.info.supports_function_calling.unwrap_or(true),
        },
    })
}

async fn metrics(State(state): State<Arc<AppState>>) -> Response {
    let counters = state.metrics.snapshot();
    let cache = state.cache.stats();
    let body = format!(
        "# HELP nexgate_requests_total Proxied requests.\n\
         # TYPE nexgate_requests_total counter\n\
         nexgate_requests_total {}\n\
         # HELP nexgate_successes_total Requests answered by a target or the cache.\n\
         # TYPE nexgate_successes_total counter\n\
         nexgate_successes_total {}\n\
         # HELP nexgate_upstream_errors_total Upstream failures.\n\
         # TYPE nexgate_upstream_errors_total counter\n\
         nexgate_upstream_errors_total {}\n\
         # HELP nexgate_fallbacks_total Fallback advances.\n\
         # TYPE nexgate_fallbacks_total counter\n\
         nexgate_fallbacks_total {}\n\
         # HELP nexgate_cache_entries Cached responses.\n\
         # TYPE nexgate_cache_entries gauge\n\
         nexgate_cache_entries {}\n\
         # HELP nexgate_cache_bytes Cached response bytes.\n\
         # TYPE nexgate_cache_bytes gauge\n\
         nexgate_cache_bytes {}\n\
         # HELP nexgate_cache_hits_total Cache hits.\n\
         # TYPE nexgate_cache_hits_total counter\n\
         nexgate_cache_hits_total {}\n\
         # HELP nexgate_cache_misses_total Cache misses.\n\
         # TYPE nexgate_cache_misses_total counter\n\
         nexgate_cache_misses_total {}\n\
         # HELP nexgate_uptime_seconds Process uptime.\n\
         # TYPE nexgate_uptime_seconds gauge\n\
         nexgate_uptime_seconds {}\n",
        counters.requests,
        counters.successes,
        counters.upstream_errors,
        counters.fallbacks,
        cache.entries,
        cache.bytes,
        cache.hits,
        cache.misses,
        state.started.elapsed().as_secs()
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")
        .body(Body::from(body))
        .unwrap_or_else(|_| {
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "cannot construct response",
            )
        })
}

async fn responses(
    state: State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Response> {
    let state = state.0;
    let permit = admit(&state).await?;
    let caller = authorize(&state, &headers).await?;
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
    let original: Value = serde_json::from_slice(&body)
        .map_err(|_| error_response(StatusCode::BAD_REQUEST, "expected a JSON object"))?;
    let alias = original
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
        .ok_or_else(|| error_response(StatusCode::BAD_REQUEST, "model must be a non-empty string"))?
        .to_owned();
    let (resolved, model) = config
        .resolve_alias(&alias)
        .filter(|(_, model)| model.enabled)
        .ok_or_else(|| error_response(StatusCode::NOT_FOUND, "unknown or disabled model alias"))?;
    ensure_model_allowed(&caller, &alias, resolved)?;
    let model = model.clone();
    let started = SystemTime::now();
    if !matches!(model.protocol, Protocol::OpenAi | Protocol::ChatGpt) {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "model protocol does not match this endpoint",
        ));
    }
    if model.protocol == Protocol::ChatGpt {
        let stream = original
            .get("stream")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        return match dispatch_plan(
            &state,
            PlanCall {
                config: &config,
                headers: &headers,
                payload: &original,
                endpoint: Endpoint::Responses,
                stream,
                alias: &alias,
                model: &model,
                token_hash: &caller.token_hash,
                started,
            },
        )
        .await
        {
            PlanOutcome::Success {
                status,
                body,
                provider,
                index,
                ..
            } => build_response(
                status,
                Body::from(body),
                "application/json",
                "not-cacheable",
                &provider,
                index,
            ),
            PlanOutcome::Stream {
                status,
                body,
                content_type,
                provider,
                index,
            } => {
                let held = permit;
                let stream = body.map(move |chunk| {
                    let _keep_permit = &held;
                    chunk
                });
                build_response(
                    status,
                    Body::from_stream(stream),
                    &content_type,
                    "not-cacheable",
                    &provider,
                    index,
                )
            }
            PlanOutcome::Terminal {
                status,
                body,
                content_type,
                provider,
                index,
            } => build_response(
                status,
                body.into(),
                &content_type,
                "not-cacheable",
                &provider,
                index,
            ),
            PlanOutcome::Unavailable => Err(error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "model has no valid, enabled targets",
            )),
            PlanOutcome::Failed { last_status } => {
                state.event(
                    EventLevel::Error,
                    format!("all targets failed for {alias}; last status {last_status}"),
                );
                Err(error_response(
                    StatusCode::BAD_GATEWAY,
                    "all configured upstream targets failed",
                ))
            }
        };
    }
    let chat = crate::responses::to_chat_request(&original)
        .map_err(|_| error_response(StatusCode::BAD_REQUEST, "unsupported responses request"))?;
    let stream = chat.get("stream").and_then(Value::as_bool).unwrap_or(false);

    let attempts = route_attempts(
        &state,
        &config,
        &caller,
        &alias,
        &model,
        Protocol::OpenAi,
        &chat,
    );
    let mut last_status = StatusCode::BAD_GATEWAY;
    let mut unavailable = false;
    let mut last_terminal: Option<PlanOutcome> = None;
    for attempt in &attempts {
        let attempt_payload = attempt.payload.as_ref().unwrap_or(&chat);
        match dispatch_plan(
            &state,
            PlanCall {
                config: &config,
                headers: &headers,
                payload: attempt_payload,
                endpoint: Endpoint::ChatCompletions,
                stream,
                alias: &alias,
                model: attempt.model,
                token_hash: &caller.token_hash,
                started,
            },
        )
        .await
        {
            PlanOutcome::Failed {
                last_status: status,
            } => last_status = status,
            PlanOutcome::Unavailable => unavailable = true,
            outcome @ PlanOutcome::Terminal { .. } if attempts.len() > 1 => {
                last_terminal = Some(outcome);
            }
            outcome => return finish_translated(outcome, &original, &alias, permit),
        }
    }
    if let Some(outcome) = last_terminal {
        return finish_translated(outcome, &original, &alias, permit);
    }
    if unavailable && last_status == StatusCode::BAD_GATEWAY {
        return Err(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "model has no valid, enabled targets",
        ));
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

fn finish_translated(
    outcome: PlanOutcome,
    original: &Value,
    alias: &str,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<Response, Response> {
    match outcome {
        PlanOutcome::Success {
            status,
            body,
            provider,
            index,
            ..
        } => {
            let chat_json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let translated = crate::responses::from_chat_response(&chat_json, original, alias);
            let bytes = serde_json::to_vec(&translated).unwrap_or_default();
            build_response(
                status,
                Body::from(bytes),
                "application/json",
                "not-cacheable",
                &provider,
                index,
            )
        }
        PlanOutcome::Stream {
            status,
            body,
            provider,
            index,
            ..
        } => {
            let held = permit;
            let translated =
                crate::responses::translate_stream(body, original.clone(), alias.to_string());
            let stream = translated.map(move |chunk| {
                let _keep_permit = &held;
                chunk
            });
            build_response(
                status,
                Body::from_stream(stream),
                "text/event-stream",
                "not-cacheable",
                &provider,
                index,
            )
        }
        PlanOutcome::Terminal {
            status,
            body,
            content_type,
            provider,
            index,
        } => build_response(
            status,
            body.into(),
            &content_type,
            "not-cacheable",
            &provider,
            index,
        ),
        PlanOutcome::Unavailable => Err(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "model has no valid, enabled targets",
        )),
        PlanOutcome::Failed { .. } => Err(error_response(
            StatusCode::BAD_GATEWAY,
            "all configured upstream targets failed",
        )),
    }
}

async fn proxy(
    state: Arc<AppState>,
    headers: HeaderMap,
    body: Body,
    endpoint: Endpoint,
) -> Result<Response, Response> {
    let protocol = endpoint.protocol();
    let permit = admit(&state).await?;
    let caller = authorize(&state, &headers).await?;
    let started = SystemTime::now();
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
    let (resolved, model) = config
        .resolve_alias(alias)
        .filter(|(_, model)| model.enabled)
        .ok_or_else(|| error_response(StatusCode::NOT_FOUND, "unknown or disabled model alias"))?;
    ensure_model_allowed(&caller, alias, resolved)?;
    let model = model.clone();
    if model.protocol != protocol {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "model protocol does not match this endpoint",
        ));
    }
    let stream = endpoint.streams()
        && payload
            .get("stream")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    let cache_mode = headers
        .get("x-nexgate-cache")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("default");
    let use_cache = config.cache.enabled
        && model.cache
        && !stream
        && endpoint.cacheable()
        && cache_mode != "bypass";
    let cache_label = if use_cache { "miss" } else { "not-cacheable" };
    let cache_key = ResponseCacheKey::new(protocol, alias, &caller.token_hash, &body);
    if use_cache && cache_mode != "refresh" {
        if let Some(cached) = state.cache.get(cache_key.0) {
            state.metrics.successes.fetch_add(1, Ordering::Relaxed);
            let mut record = spend_cached(&caller, endpoint, protocol, alias, started);
            let (prompt, completion, total) = usage_from_bytes(&cached.body);
            record.prompt_tokens = prompt;
            record.completion_tokens = completion;
            record.total_tokens = total;
            enqueue_spend(&state, record);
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

    let attempts = route_attempts(&state, &config, &caller, alias, &model, protocol, &payload);
    let mut last_status = StatusCode::BAD_GATEWAY;
    let mut unavailable = false;
    let mut last_terminal: Option<PlanOutcome> = None;
    for attempt in &attempts {
        let attempt_payload = attempt.payload.as_ref().unwrap_or(&payload);
        match dispatch_plan(
            &state,
            PlanCall {
                config: &config,
                headers: &headers,
                payload: attempt_payload,
                endpoint,
                stream,
                alias,
                model: attempt.model,
                token_hash: &caller.token_hash,
                started,
            },
        )
        .await
        {
            PlanOutcome::Failed {
                last_status: status,
            } => last_status = status,
            PlanOutcome::Unavailable => unavailable = true,
            outcome @ PlanOutcome::Terminal { .. } if attempts.len() > 1 => {
                last_terminal = Some(outcome);
            }
            outcome => {
                return finish_plan(&state, outcome, use_cache, cache_key, cache_label, permit);
            }
        }
    }
    if let Some(outcome) = last_terminal {
        return finish_plan(&state, outcome, use_cache, cache_key, cache_label, permit);
    }
    if unavailable && last_status == StatusCode::BAD_GATEWAY {
        return Err(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "model has no valid, enabled targets",
        ));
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

struct Attempt<'a> {
    model: &'a Model,
    payload: Option<Value>,
}

fn route_attempts<'a>(
    state: &Arc<AppState>,
    config: &'a Config,
    caller: &Caller,
    alias: &str,
    model: &'a Model,
    protocol: Protocol,
    payload: &Value,
) -> Vec<Attempt<'a>> {
    let Some(router) = &model.complexity_router else {
        return vec![Attempt {
            model,
            payload: None,
        }];
    };
    let tier = routed_tier(state, router, alias, payload, caller);
    let mut attempts = Vec::new();
    for candidate in crate::complexity::candidates(router, &tier) {
        let Some((resolved, candidate_model)) = config
            .models
            .get_key_value(candidate.as_str())
            .or_else(|| {
                config
                    .aliases
                    .get(candidate.as_str())
                    .and_then(|target| config.models.get_key_value(target.as_str()))
            })
            .filter(|(_, candidate)| candidate.enabled)
        else {
            continue;
        };
        if candidate_model.complexity_router.is_some() || candidate_model.protocol != protocol {
            continue;
        }
        if ensure_model_allowed(caller, alias, resolved).is_err() {
            continue;
        }
        let mut attempt_payload = payload.clone();
        if let (Some(effort), Some(object)) = (
            router.reasoning_effort.get(resolved),
            attempt_payload.as_object_mut(),
        ) {
            object.insert("reasoning_effort".into(), Value::String(effort.clone()));
        }
        attempts.push(Attempt {
            model: candidate_model,
            payload: Some(attempt_payload),
        });
    }
    attempts
}

fn routed_tier(
    state: &Arc<AppState>,
    router: &crate::config::ComplexityRouter,
    alias: &str,
    payload: &Value,
    caller: &Caller,
) -> String {
    let ttl = router.session_affinity_ttl_secs.map(Duration::from_secs);
    let key = crate::complexity::session_id(payload)
        .map(|session| format!("{alias}\u{1f}{}\u{1f}{session}", caller.token_hash));
    if let (Some(key), Some(ttl)) = (&key, ttl) {
        if let Some(tier) = state.pinned_tier(key, ttl) {
            return tier;
        }
    }
    let tier = crate::complexity::human_ask(payload)
        .map(|ask| crate::complexity::classify(router, &ask).tier)
        .unwrap_or_default();
    if let (Some(key), Some(_)) = (&key, ttl) {
        state.pin_tier(key, &tier);
    }
    state.event(
        EventLevel::Info,
        format!(
            "{alias} classified as {}",
            if tier.is_empty() { "default" } else { &tier }
        ),
    );
    tier
}

fn finish_plan(
    state: &Arc<AppState>,
    outcome: PlanOutcome,
    use_cache: bool,
    cache_key: ResponseCacheKey,
    cache_label: &str,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<Response, Response> {
    match outcome {
        PlanOutcome::Success {
            status,
            body,
            content_type,
            provider,
            index,
        } => {
            if use_cache && status == StatusCode::OK {
                state.cache.put(
                    cache_key.0,
                    CachedResponse {
                        body: body.clone(),
                        content_type: content_type.clone(),
                    },
                );
            }
            build_response(
                status,
                body.into(),
                &content_type,
                cache_label,
                &provider,
                index,
            )
        }
        PlanOutcome::Stream {
            status,
            body,
            content_type,
            provider,
            index,
        } => {
            let held = permit;
            let stream = body.map(move |chunk| {
                let _keep_permit = &held;
                chunk
            });
            build_response(
                status,
                Body::from_stream(stream),
                &content_type,
                cache_label,
                &provider,
                index,
            )
        }
        PlanOutcome::Terminal {
            status,
            body,
            content_type,
            provider,
            index,
        } => build_response(
            status,
            body.into(),
            &content_type,
            cache_label,
            &provider,
            index,
        ),
        PlanOutcome::Unavailable | PlanOutcome::Failed { .. } => Err(error_response(
            StatusCode::BAD_GATEWAY,
            "all configured upstream targets failed",
        )),
    }
}

enum PlanOutcome {
    Success {
        status: StatusCode,
        body: Bytes,
        content_type: String,
        provider: String,
        index: usize,
    },
    Stream {
        status: StatusCode,
        body: Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>,
        content_type: String,
        provider: String,
        index: usize,
    },
    Terminal {
        status: StatusCode,
        body: Bytes,
        content_type: String,
        provider: String,
        index: usize,
    },
    Unavailable,
    Failed {
        last_status: StatusCode,
    },
}

struct PlanCall<'a> {
    config: &'a Config,
    headers: &'a HeaderMap,
    payload: &'a Value,
    endpoint: Endpoint,
    stream: bool,
    alias: &'a str,
    model: &'a Model,
    token_hash: &'a str,
    started: SystemTime,
}

fn rewrite_model_field(body: &[u8], alias: &str) -> Bytes {
    let Ok(mut value) = serde_json::from_slice::<Value>(body) else {
        return Bytes::copy_from_slice(body);
    };
    let Some(object) = value.as_object_mut() else {
        return Bytes::copy_from_slice(body);
    };
    if !object.get("model").is_some_and(Value::is_string) {
        return Bytes::copy_from_slice(body);
    }
    object.insert("model".into(), Value::String(alias.to_owned()));
    serde_json::to_vec(&value)
        .map(Bytes::from)
        .unwrap_or_else(|_| Bytes::copy_from_slice(body))
}

fn rewrite_model_line(line: &[u8], alias: &str) -> Bytes {
    const PREFIX: &[u8] = b"data:";
    if !line.starts_with(PREFIX) {
        return Bytes::copy_from_slice(line);
    }
    let Ok(mut value) = serde_json::from_slice::<Value>(&line[PREFIX.len()..]) else {
        return Bytes::copy_from_slice(line);
    };
    let Some(object) = value.as_object_mut() else {
        return Bytes::copy_from_slice(line);
    };
    if !object.get("model").is_some_and(Value::is_string) {
        return Bytes::copy_from_slice(line);
    }
    object.insert("model".into(), Value::String(alias.to_owned()));
    let Ok(mut encoded) = serde_json::to_vec(&value) else {
        return Bytes::copy_from_slice(line);
    };
    let mut out = Vec::with_capacity(PREFIX.len() + encoded.len() + 2);
    out.extend_from_slice(PREFIX);
    out.push(b' ');
    out.append(&mut encoded);
    out.push(b'\n');
    Bytes::from(out)
}

fn rewrite_model_stream<S>(
    upstream: S,
    alias: String,
) -> impl Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static
where
    S: Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
{
    futures_util::stream::unfold(
        (Box::pin(upstream), Vec::<u8>::new(), alias, false),
        |(mut upstream, mut buffer, alias, mut done)| async move {
            loop {
                if done {
                    if buffer.is_empty() {
                        return None;
                    }
                    let rest = std::mem::take(&mut buffer);
                    return Some((Ok(Bytes::from(rest)), (upstream, buffer, alias, true)));
                }
                if buffer.len() > 1_048_576 {
                    let rest = std::mem::take(&mut buffer);
                    return Some((Ok(Bytes::from(rest)), (upstream, buffer, alias, false)));
                }
                match upstream.next().await {
                    Some(Ok(chunk)) => {
                        buffer.extend_from_slice(&chunk);
                        let Some(position) = buffer.iter().rposition(|byte| *byte == b'\n') else {
                            continue;
                        };
                        let complete: Vec<u8> = buffer.drain(..=position).collect();
                        let mut out = Vec::with_capacity(complete.len());
                        for line in complete.split_inclusive(|byte| *byte == b'\n') {
                            out.extend_from_slice(&rewrite_model_line(line, &alias));
                        }
                        return Some((Ok(Bytes::from(out)), (upstream, buffer, alias, false)));
                    }
                    Some(Err(error)) => {
                        return Some((Err(error), (upstream, buffer, alias, true)));
                    }
                    None => done = true,
                }
            }
        },
    )
}

async fn dispatch_plan(state: &Arc<AppState>, call: PlanCall<'_>) -> PlanOutcome {
    let Ok(plan) = state.router.plan(call.config, call.alias, call.model) else {
        return PlanOutcome::Unavailable;
    };
    let mut last_status = StatusCode::BAD_GATEWAY;
    let mut last_index = None;
    for (index, target) in plan.iter().enumerate() {
        if index > 0 {
            state.metrics.fallbacks.fetch_add(1, Ordering::Relaxed);
        }
        match dispatch(
            state,
            target,
            DispatchCall {
                config: call.config,
                inbound_headers: call.headers,
                original: call.payload,
                endpoint: call.endpoint,
                stream: call.stream,
                extra_retryable: &call.model.fallback_statuses,
            },
        )
        .await
        {
            Dispatch::Success {
                status,
                body,
                content_type,
            } => {
                state.metrics.successes.fetch_add(1, Ordering::Relaxed);
                enqueue_spend(state, observed(&call, target, "success", &body));
                let body = if matches!(call.endpoint, Endpoint::ChatCompletions) {
                    rewrite_model_field(&body, call.alias)
                } else {
                    body
                };
                return PlanOutcome::Success {
                    status,
                    body,
                    content_type,
                    provider: target.provider_name.clone(),
                    index,
                };
            }
            Dispatch::Stream {
                status,
                body,
                content_type,
            } => {
                state.metrics.successes.fetch_add(1, Ordering::Relaxed);
                let record = spend_for(&call, target, "success");
                let mut tap = SpendTap::new(Arc::clone(state), record);
                let body = body.bytes_stream().map(move |chunk| {
                    if let Ok(bytes) = chunk.as_ref() {
                        tap.push(bytes);
                    }
                    chunk
                });
                let body: Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>> =
                    if matches!(call.endpoint, Endpoint::ChatCompletions) {
                        Box::pin(rewrite_model_stream(body, call.alias.to_owned()))
                    } else {
                        Box::pin(body)
                    };
                return PlanOutcome::Stream {
                    status,
                    body: Box::pin(body),
                    content_type,
                    provider: target.provider_name.clone(),
                    index,
                };
            }
            Dispatch::Terminal {
                status,
                body,
                content_type,
            } => {
                enqueue_spend(state, observed(&call, target, "failure", &body));
                return PlanOutcome::Terminal {
                    status,
                    body,
                    content_type,
                    provider: target.provider_name.clone(),
                    index,
                };
            }
            Dispatch::Retry { status } => {
                last_status = status;
                last_index = Some(index);
            }
        }
    }
    if let Some(index) = last_index {
        enqueue_spend(state, spend_for(&call, &plan[index], "failure"));
    }
    PlanOutcome::Failed { last_status }
}

fn spend_for(
    call: &PlanCall<'_>,
    target: &PlannedTarget,
    status: &str,
) -> crate::auth::SpendRecord {
    let ended = SystemTime::now();
    crate::auth::SpendRecord {
        call_type: call.endpoint.spend_call_type().to_string(),
        api_key: call.token_hash.to_string(),
        prompt_tokens: 0,
        completion_tokens: 0,
        total_tokens: 0,
        started: call.started,
        ended,
        model: format!("{}/{}", target.provider.protocol.as_str(), target.model),
        model_group: call.alias.to_string(),
        provider: target.provider.protocol.as_str().to_string(),
        api_base: target.provider.base_url.clone(),
        status: status.to_string(),
        duration_ms: elapsed_ms(call.started, ended),
        cache_hit: String::new(),
        cost: 0.0,
    }
}

fn observed(
    call: &PlanCall<'_>,
    target: &PlannedTarget,
    status: &str,
    body: &[u8],
) -> crate::auth::SpendRecord {
    let mut record = spend_for(call, target, status);
    let (prompt, completion, total) = usage_from_bytes(body);
    record.prompt_tokens = prompt;
    record.completion_tokens = completion;
    record.total_tokens = total;
    record
}

fn spend_cached(
    caller: &Caller,
    endpoint: Endpoint,
    protocol: Protocol,
    alias: &str,
    started: SystemTime,
) -> crate::auth::SpendRecord {
    let ended = SystemTime::now();
    crate::auth::SpendRecord {
        call_type: endpoint.spend_call_type().to_string(),
        api_key: caller.token_hash.clone(),
        prompt_tokens: 0,
        completion_tokens: 0,
        total_tokens: 0,
        started,
        ended,
        model: format!("{}/{}", protocol.as_str(), alias),
        model_group: alias.to_string(),
        provider: protocol.as_str().to_string(),
        api_base: String::new(),
        status: "success".to_string(),
        duration_ms: elapsed_ms(started, ended),
        cache_hit: "True".to_string(),
        cost: 0.0,
    }
}

fn spend_cost(
    pricing: &std::collections::BTreeMap<String, crate::config::Pricing>,
    model: &str,
    prompt: i32,
    completion: i32,
) -> f64 {
    let price = pricing.get(model).or_else(|| {
        model
            .split_once('/')
            .and_then(|(_, bare)| pricing.get(bare))
    });
    let Some(price) = price else {
        return 0.0;
    };
    price.input_cost_per_token * f64::from(prompt)
        + price.output_cost_per_token * f64::from(completion)
}

fn enqueue_spend(state: &Arc<AppState>, mut record: crate::auth::SpendRecord) {
    if !state.keys.enabled() {
        return;
    }
    record.duration_ms = elapsed_ms(record.started, record.ended);
    if record.status == "success" {
        record.cost = state
            .config
            .read()
            .map(|config| {
                spend_cost(
                    &config.pricing,
                    &record.model,
                    record.prompt_tokens,
                    record.completion_tokens,
                )
            })
            .unwrap_or(0.0);
    }
    let state = Arc::clone(state);
    tokio::spawn(async move {
        if let Err(error) = state.keys.record_spend(record).await {
            let text = format!("spend log write failed: {error}");
            eprintln!("{text}");
            state.event(EventLevel::Warn, text);
        }
    });
}

fn elapsed_ms(started: SystemTime, ended: SystemTime) -> i32 {
    ended
        .duration_since(started)
        .map(|elapsed| elapsed.as_millis().min(i32::MAX as u128) as i32)
        .unwrap_or(0)
}

struct SpendTap {
    state: Arc<AppState>,
    record: crate::auth::SpendRecord,
    pending: Vec<u8>,
    prompt: i32,
    completion: i32,
    total: i32,
    done: bool,
}

impl SpendTap {
    fn new(state: Arc<AppState>, record: crate::auth::SpendRecord) -> Self {
        Self {
            state,
            record,
            pending: Vec::new(),
            prompt: 0,
            completion: 0,
            total: 0,
            done: false,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        self.pending.extend_from_slice(chunk);
        while let Some(pos) = self.pending.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=pos).collect();
            self.consume_line(&line);
        }
        // A usage object is a short SSE line. Drop a runaway fragment so a
        // stream cannot pin an unbounded buffer in the request task.
        if self.pending.len() > 8192 {
            self.pending.clear();
        }
    }

    fn consume_line(&mut self, line: &[u8]) {
        let text = String::from_utf8_lossy(line);
        let Some(data) = text.trim().strip_prefix("data:") else {
            return;
        };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            return;
        };
        if let Some((prompt, completion, total)) = usage_in_value(&value) {
            self.prompt = self.prompt.max(prompt);
            self.completion = self.completion.max(completion);
            self.total = self.total.max(total);
        }
    }

    fn finish(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        let pending = std::mem::take(&mut self.pending);
        self.consume_line(&pending);
        if self.prompt == 0 && self.completion == 0 && self.total == 0 {
            let (prompt, completion, total) = usage_from_bytes(&pending);
            self.prompt = prompt;
            self.completion = completion;
            self.total = total;
        }
        self.record.prompt_tokens = self.prompt;
        self.record.completion_tokens = self.completion;
        self.record.total_tokens = if self.total > 0 {
            self.total
        } else {
            self.prompt.saturating_add(self.completion)
        };
        self.record.ended = SystemTime::now();
        enqueue_spend(&self.state, self.record.clone());
    }
}

impl Drop for SpendTap {
    fn drop(&mut self) {
        self.finish();
    }
}

fn usage_from_bytes(bytes: &[u8]) -> (i32, i32, i32) {
    if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
        if let Some(counts) = usage_in_value(&value) {
            return counts;
        }
    }
    let mut prompt = 0i32;
    let mut completion = 0i32;
    let mut total = 0i32;
    let mut seen = false;
    for line in String::from_utf8_lossy(bytes).lines() {
        let Some(data) = line.trim().strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        if let Some((next_prompt, next_completion, next_total)) = usage_in_value(&value) {
            seen = true;
            prompt = prompt.max(next_prompt);
            completion = completion.max(next_completion);
            total = total.max(next_total);
        }
    }
    if !seen {
        return (0, 0, 0);
    }
    if total == 0 {
        total = prompt.saturating_add(completion);
    }
    (prompt, completion, total)
}

fn usage_in_value(value: &Value) -> Option<(i32, i32, i32)> {
    let usage = value
        .get("usage")
        .or_else(|| value.pointer("/message/usage"))
        .or_else(|| value.pointer("/response/usage"))?;
    if !usage.is_object() {
        return None;
    }
    let count = |key: &str| {
        usage
            .get(key)
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .clamp(0, i32::MAX as i64) as i32
    };
    let prompt = if usage.get("prompt_tokens").is_some() {
        count("prompt_tokens")
    } else {
        count("input_tokens")
    };
    let completion = if usage.get("completion_tokens").is_some() {
        count("completion_tokens")
    } else {
        count("output_tokens")
    };
    let mut total = count("total_tokens");
    if prompt == 0 && completion == 0 && total == 0 {
        return None;
    }
    if total == 0 {
        total = prompt.saturating_add(completion);
    }
    Some((prompt, completion, total))
}

struct ResponseCacheKey(blake3::Hash);

impl ResponseCacheKey {
    fn new(protocol: Protocol, alias: &str, caller: &str, body: &[u8]) -> Self {
        Self(crate::cache::ResponseCache::key(
            protocol, alias, caller, body,
        ))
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

async fn dispatch_chatgpt(
    state: &Arc<AppState>,
    target: &PlannedTarget,
    call: DispatchCall<'_>,
) -> Dispatch {
    let Some(auth_file) = target.provider.auth_file.as_deref() else {
        state.event(
            EventLevel::Warn,
            format!("{} skipped: auth_file is not set", target.provider_name),
        );
        return Dispatch::Retry {
            status: StatusCode::SERVICE_UNAVAILABLE,
        };
    };
    let auth = {
        let mut cache = state.chatgpt_auth.lock().await;
        let current = match cache.get(auth_file) {
            Some(auth) => auth.clone(),
            None => match crate::chatgpt::load_auth(std::path::Path::new(auth_file)) {
                Ok(auth) => {
                    cache.insert(auth_file.to_string(), auth.clone());
                    auth
                }
                Err(error) => {
                    state.event(
                        EventLevel::Warn,
                        format!("{} skipped: {error}", target.provider_name),
                    );
                    return Dispatch::Retry {
                        status: StatusCode::SERVICE_UNAVAILABLE,
                    };
                }
            },
        };
        if crate::chatgpt::is_expired(&current) {
            match crate::chatgpt::refresh(&state.client, &current).await {
                Ok(fresh) => {
                    cache.insert(auth_file.to_string(), fresh.clone());
                    fresh
                }
                Err(error) => {
                    state.event(
                        EventLevel::Warn,
                        format!("{} skipped: {error}", target.provider_name),
                    );
                    return Dispatch::Retry {
                        status: StatusCode::SERVICE_UNAVAILABLE,
                    };
                }
            }
        } else {
            current
        }
    };
    let mut payload = crate::chatgpt::transform_request(call.original);
    if let Some(object) = payload.as_object_mut() {
        object.insert("model".into(), Value::String(target.model.clone()));
    }
    let session = call
        .inbound_headers
        .get("x-opencode-session")
        .or_else(|| call.inbound_headers.get("x-session-affinity"))
        .or_else(|| call.inbound_headers.get("x-session-id"))
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(crate::chatgpt::new_session_id);
    let headers = crate::chatgpt::default_headers(
        auth.access_token.as_str(),
        auth.account_id.as_deref(),
        &session,
    );
    let url = format!(
        "{}/responses",
        target.provider.base_url.trim_end_matches('/')
    );
    let started = Instant::now();
    let mut request = state.client.post(url).json(&payload);
    for (name, value) in &headers {
        request = request.header(name.as_str(), value.as_str());
    }
    if !call.stream {
        request = request.timeout(std::time::Duration::from_secs(
            call.config.server.request_timeout_secs,
        ));
    }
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
        .unwrap_or("text/event-stream")
        .to_owned();
    if !status.is_success() {
        state
            .metrics
            .upstream_errors
            .fetch_add(1, Ordering::Relaxed);
        state
            .router
            .record_failure(target, Some(status.as_u16()), None);
        let mut secrets: Vec<&str> = vec![auth.access_token.as_str()];
        for (name, value) in &headers {
            if is_credential_header(name) {
                secrets.push(value.as_str());
            }
        }
        return match read_limited(response, MAX_ERROR_BODY_BYTES).await {
            Ok(body) => Dispatch::Terminal {
                status,
                body: redact_secrets(body, &secrets),
                content_type,
            },
            Err(_) => Dispatch::Terminal {
                status: StatusCode::BAD_GATEWAY,
                body: Bytes::from_static(
                    br#"{"error":{"message":"upstream error response too large"}}"#,
                ),
                content_type: "application/json".into(),
            },
        };
    }
    state.router.record_success(target, started.elapsed());
    state.event(
        EventLevel::Success,
        format!(
            "{} answered in {} ms",
            target.provider_name,
            started.elapsed().as_millis()
        ),
    );
    if call.stream {
        return Dispatch::Stream {
            status,
            body: response,
            content_type,
        };
    }
    match read_limited(response, call.config.server.max_response_bytes).await {
        Ok(body) => match crate::chatgpt::merge_sse(&body) {
            Some(merged) => {
                let failed = merged.get("status").and_then(Value::as_str) == Some("failed");
                let bytes = Bytes::from(serde_json::to_vec(&merged).unwrap_or_default());
                if failed {
                    let mut secrets: Vec<&str> = vec![auth.access_token.as_str()];
                    for (name, value) in &headers {
                        if is_credential_header(name) {
                            secrets.push(value.as_str());
                        }
                    }
                    Dispatch::Terminal {
                        status: StatusCode::BAD_GATEWAY,
                        body: redact_secrets(bytes, &secrets),
                        content_type: "application/json".into(),
                    }
                } else {
                    Dispatch::Success {
                        status,
                        body: bytes,
                        content_type: "application/json".into(),
                    }
                }
            }
            None => {
                state
                    .metrics
                    .upstream_errors
                    .fetch_add(1, Ordering::Relaxed);
                Dispatch::Retry {
                    status: StatusCode::BAD_GATEWAY,
                }
            }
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
    }
}

struct DispatchCall<'a> {
    config: &'a Config,
    inbound_headers: &'a HeaderMap,
    original: &'a Value,
    endpoint: Endpoint,
    stream: bool,
    extra_retryable: &'a [u16],
}

async fn dispatch(
    state: &Arc<AppState>,
    target: &PlannedTarget,
    call: DispatchCall<'_>,
) -> Dispatch {
    let mut payload = call.original.clone();
    if target.provider.protocol == Protocol::ChatGpt {
        return dispatch_chatgpt(state, target, call).await;
    }
    if let Some(object) = payload.as_object_mut() {
        object.insert("model".into(), Value::String(target.model.clone()));
    }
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
    let base = target.provider.base_url.trim_end_matches('/');
    let path = call.endpoint.upstream_path();
    let url = match target.provider.protocol {
        Protocol::Anthropic if !base.ends_with("/v1") => format!("{base}/v1{path}"),
        _ => format!("{base}{path}"),
    };
    let mut provider_headers: Vec<(String, String)> =
        Vec::with_capacity(target.provider.header_env.len());
    for (header, env_name) in &target.provider.header_env {
        match std::env::var(env_name) {
            Ok(value) if !value.is_empty() => provider_headers.push((header.clone(), value)),
            _ => {
                state.event(
                    EventLevel::Warn,
                    format!(
                        "{} skipped: header variable is not set",
                        target.provider_name
                    ),
                );
                return Dispatch::Retry {
                    status: StatusCode::SERVICE_UNAVAILABLE,
                };
            }
        }
    }
    let started = Instant::now();
    let mut request = state
        .client
        .post(url)
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, inbound_accept(call.inbound_headers))
        .header("accept-encoding", "identity")
        .json(&payload);
    for name in FORWARDED_UPSTREAM_HEADERS.iter().copied() {
        if let Some(value) = call.inbound_headers.get(name) {
            request = request.header(name, value.clone());
        }
    }
    for (header, value) in &provider_headers {
        request = request.header(header.as_str(), value.as_str());
    }
    if !call.stream {
        request = request.timeout(std::time::Duration::from_secs(
            call.config.server.request_timeout_secs,
        ));
    }
    request = match target.provider.protocol {
        Protocol::OpenAi => request.bearer_auth(&*api_key),
        Protocol::ChatGpt => request,
        Protocol::Anthropic => {
            let version = call
                .inbound_headers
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
        if call.stream {
            return Dispatch::Stream {
                status,
                body: response,
                content_type,
            };
        }
        return match read_limited(response, call.config.server.max_response_bytes).await {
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
    if is_retryable_status(status.as_u16()) || call.extra_retryable.contains(&status.as_u16()) {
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
        let mut secrets: Vec<&str> = vec![api_key.as_str()];
        for (header, value) in &provider_headers {
            if is_credential_header(header) {
                secrets.push(value.as_str());
            }
        }
        match read_limited(response, MAX_ERROR_BODY_BYTES).await {
            Ok(body) => Dispatch::Terminal {
                status,
                body: redact_secrets(body, &secrets),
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

const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const MIN_MASK_BYTES: usize = 8;
const MIN_PREFIX_MASK_BYTES: usize = 16;

fn is_credential_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "authorization" | "x-api-key" | "api-key" | "x-goog-api-key"
    )
}

fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

// Upstreams echo credentials in several shapes: whole, truncated to a prefix,
// JSON-escaped or percent-encoded. Mask every shape we can derive.
fn secret_needles(secret: &str) -> Vec<Vec<u8>> {
    let mut needles = vec![secret.as_bytes().to_vec()];
    if secret.len() > MIN_PREFIX_MASK_BYTES {
        for length in MIN_PREFIX_MASK_BYTES..secret.len() {
            let mut prefix = secret.as_bytes()[..length].to_vec();
            while !prefix.is_empty() && !secret.is_char_boundary(prefix.len()) {
                prefix.pop();
            }
            if prefix.len() >= MIN_PREFIX_MASK_BYTES {
                needles.push(prefix);
            }
        }
    }
    if let Ok(json) = serde_json::to_string(secret) {
        let trimmed = json.trim_matches('"').to_string();
        if trimmed != secret {
            needles.push(trimmed.into_bytes());
        }
    }
    let encoded = percent_encode(secret);
    if encoded != secret {
        needles.push(encoded.into_bytes());
    }
    needles
}

fn redact_secrets(body: Bytes, secrets: &[&str]) -> Bytes {
    const MASK: &[u8] = b"[redacted]";
    let mut out = body.to_vec();
    for secret in secrets {
        if secret.len() < MIN_MASK_BYTES {
            continue;
        }
        for needle in secret_needles(secret) {
            if needle.len() < MIN_MASK_BYTES {
                continue;
            }
            let mut index = 0;
            while let Some(found) = out[index..]
                .windows(needle.len())
                .position(|window| window == needle)
            {
                let start = index + found;
                out.splice(start..start + needle.len(), MASK.iter().copied());
                index = start + MASK.len();
            }
        }
    }
    Bytes::from(out)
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

async fn admit(state: &AppState) -> Result<tokio::sync::OwnedSemaphorePermit, Response> {
    state
        .admission
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| error_response(StatusCode::SERVICE_UNAVAILABLE, "gateway is shutting down"))
}

struct Caller {
    key: Option<crate::auth::KeyRecord>,
    token_hash: String,
}

static AUTH_LOG_SECOND: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// Rejections go to stderr so an operator can see which credential failed and
// why, at most one line per second. The event ring only records signals an
// attacker cannot flood: a credential flood must not evict real events.
fn auth_log(state: &AppState, level: EventLevel, text: String, record_event: bool) {
    if record_event {
        state.event(level, text.clone());
    }
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default();
    if AUTH_LOG_SECOND.swap(now, Ordering::Relaxed) != now {
        eprintln!("{text}");
    }
}

async fn authorize(state: &AppState, headers: &HeaderMap) -> Result<Caller, Response> {
    let expected = state.inbound_token.as_str();
    let supplied = supplied_token(headers);
    let master_match: bool = supplied.as_bytes().ct_eq(expected.as_bytes()).into();
    if master_match {
        return Ok(Caller {
            key: None,
            token_hash: crate::auth::hash_token(supplied),
        });
    }
    // Identifies which key failed without exposing it: a prefix of its hash.
    let fingerprint = crate::auth::hash_token(supplied)
        .chars()
        .take(8)
        .collect::<String>();
    if !state.keys.enabled() {
        auth_log(
            state,
            EventLevel::Warn,
            format!("auth rejected: key store disabled token={fingerprint}"),
            true,
        );
        return Err(error_response(
            StatusCode::UNAUTHORIZED,
            "invalid gateway credential",
        ));
    }
    let key = state.keys.lookup(supplied).await.map_err(|reason| {
        auth_log(
            state,
            EventLevel::Error,
            format!("auth unavailable: {reason} token={fingerprint}"),
            true,
        );
        error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "gateway key store unavailable",
        )
    })?;
    match key {
        Some(key) if !key.blocked && !key.is_expired() => Ok(Caller {
            token_hash: key.token_hash.clone(),
            key: Some(key),
        }),
        Some(key) => {
            let reason = if key.blocked { "blocked" } else { "expired" };
            auth_log(
                state,
                EventLevel::Warn,
                format!("auth rejected: {reason} token={fingerprint}"),
                true,
            );
            Err(error_response(
                StatusCode::UNAUTHORIZED,
                "invalid gateway credential",
            ))
        }
        None => {
            auth_log(
                state,
                EventLevel::Warn,
                format!("auth rejected: unknown credential token={fingerprint}"),
                false,
            );
            Err(error_response(
                StatusCode::UNAUTHORIZED,
                "invalid gateway credential",
            ))
        }
    }
}

fn ensure_model_allowed(caller: &Caller, alias: &str, resolved: &str) -> Result<(), Response> {
    let Some(key) = &caller.key else {
        return Ok(());
    };
    if key.budget_exhausted() {
        return Err(error_response(StatusCode::FORBIDDEN, "budget exceeded"));
    }
    if key.allows_model(alias, resolved) {
        Ok(())
    } else {
        Err(error_response(
            StatusCode::FORBIDDEN,
            "model not allowed for this key",
        ))
    }
}

fn supplied_token(headers: &HeaderMap) -> &str {
    for name in [AUTHORIZATION.as_str(), "x-api-key", "x-litellm-api-key"] {
        let Some(value) = headers.get(name).and_then(|value| value.to_str().ok()) else {
            continue;
        };
        let token = value.strip_prefix("Bearer ").unwrap_or(value);
        if !token.is_empty() {
            return token;
        }
    }
    ""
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
        | "gateway is shutting down"
        | "model not allowed for this key"
        | "budget exceeded"
        | "gateway key store unavailable"
        | "unsupported responses request"
        | "cannot construct response" => message,
        _ => "gateway error",
    };
    let mut response = Json(json!({
        "error": {
            "message": safe_message,
            "type": error_type(status),
            "param": Value::Null,
            "code": status.as_u16(),
        }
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

fn error_type(status: StatusCode) -> Option<&'static str> {
    match status.as_u16() {
        401 | 403 => Some("auth_error"),
        404 => Some("not_found_error"),
        400 | 413 | 415 | 422 => Some("invalid_request_error"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn spend_cost_prefers_qualified_price_then_bare_model() {
        let mut pricing = std::collections::BTreeMap::new();
        pricing.insert(
            "anthropic/claude-opus-5-5".to_string(),
            crate::config::Pricing {
                input_cost_per_token: 4e-6,
                output_cost_per_token: 2e-5,
            },
        );
        pricing.insert(
            "claude-sonnet-5".to_string(),
            crate::config::Pricing {
                input_cost_per_token: 2e-6,
                output_cost_per_token: 1e-5,
            },
        );
        let qualified = spend_cost(&pricing, "anthropic/claude-opus-5-5", 1000, 100);
        assert!((qualified - 0.006).abs() < 1e-12);
        let bare = spend_cost(&pricing, "anthropic/claude-sonnet-5", 1000, 100);
        assert!((bare - 0.003).abs() < 1e-12);
        assert_eq!(spend_cost(&pricing, "openai/glm-5.3", 1000, 100), 0.0);
    }

    #[test]
    fn accepts_every_baseline_credential_header_shape() {
        for (name, value) in [
            (AUTHORIZATION, "Bearer local-test-token"),
            (HeaderName::from_static("x-api-key"), "local-test-token"),
            (
                HeaderName::from_static("x-litellm-api-key"),
                "Bearer local-test-token",
            ),
            (
                HeaderName::from_static("x-litellm-api-key"),
                "local-test-token",
            ),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(name.clone(), HeaderValue::from_static(value));
            assert_eq!(supplied_token(&headers), "local-test-token", "{name}");
        }
    }

    #[test]
    fn missing_or_empty_credentials_supply_no_token() {
        let mut headers = HeaderMap::new();
        assert_eq!(supplied_token(&headers), "");
        headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer "));
        assert_eq!(supplied_token(&headers), "");
    }

    #[tokio::test]
    async fn errors_use_baseline_shape_without_echoing_input() {
        let response = error_response(StatusCode::BAD_REQUEST, "secret-bearing-parser-error");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = to_bytes(response.into_body(), 4096)
            .await
            .unwrap_or_default();
        let json: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let error = json.get("error").cloned().unwrap_or(Value::Null);
        assert_eq!(
            error.get("message").and_then(Value::as_str),
            Some("gateway error")
        );
        assert_eq!(
            error.get("type").and_then(Value::as_str),
            Some("invalid_request_error")
        );
        assert_eq!(error.get("code").and_then(Value::as_u64), Some(400));
        assert!(error.get("param").is_some_and(Value::is_null));
    }

    #[test]
    fn usage_counts_cover_chat_anthropic_and_sse() {
        assert_eq!(
            usage_from_bytes(
                br#"{"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}}"#
            ),
            (3, 1, 4)
        );
        assert_eq!(
            usage_from_bytes(br#"{"usage":{"input_tokens":5,"output_tokens":2}}"#),
            (5, 2, 7)
        );
        let sse = b"data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5,\"output_tokens\":1}}}\n\
data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":9}}\n\
data: [DONE]\n";
        assert_eq!(usage_from_bytes(sse), (5, 9, 9));
        assert_eq!(usage_from_bytes(b"not usage"), (0, 0, 0));
        assert_eq!(Endpoint::ChatCompletions.spend_call_type(), "acompletion");
        assert_eq!(Endpoint::Responses.spend_call_type(), "aresponses");
    }

    #[test]
    fn unknown_credential_flood_leaves_event_ring_untouched() -> anyhow::Result<()> {
        std::env::set_var("NEXGATE_TEST_AUTHLOG_TOKEN", "unit-test-token-value");
        let mut config = Config::default();
        config.server.token_env = "NEXGATE_TEST_AUTHLOG_TOKEN".into();
        let state = AppState::new(config, PathBuf::from("unit-unused.toml"))?;
        state.event(EventLevel::Info, "baseline signal");
        let before = state.event_snapshot();
        for _ in 0..500 {
            auth_log(
                &state,
                EventLevel::Warn,
                "auth rejected: unknown credential token=deadbeef".to_string(),
                false,
            );
        }
        assert_eq!(state.event_snapshot().len(), before.len());
        auth_log(
            &state,
            EventLevel::Error,
            "auth unavailable: key store down token=deadbeef".to_string(),
            true,
        );
        auth_log(
            &state,
            EventLevel::Error,
            "auth unavailable: key store down again token=deadbeef".to_string(),
            true,
        );
        let after = state.event_snapshot();
        assert_eq!(after.len(), before.len() + 2);
        assert_eq!(
            after.last().map(|event| event.text.as_str()),
            Some("auth unavailable: key store down again token=deadbeef")
        );
        Ok(())
    }
}
