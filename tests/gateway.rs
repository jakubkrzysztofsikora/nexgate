use anyhow::{Context, Result};
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use futures_util::StreamExt;
use nexgate::app::AppState;
use nexgate::config::{Config, Model, Protocol, Provider};
use nexgate::server;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;

struct TestServer {
    address: SocketAddr,
    task: JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn spawn(router: Router) -> Result<TestServer> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    Ok(TestServer { address, task })
}

fn config(targets: Vec<(String, SocketAddr, String)>, token_env: &str) -> Config {
    let mut config = Config::default();
    config.server.token_env = token_env.into();
    let mut target_names = Vec::new();
    for (name, address, key_env) in targets {
        config.providers.insert(
            name.clone(),
            Provider {
                protocol: Protocol::OpenAi,
                base_url: format!("http://{address}/v1"),
                api_key_env: key_env,
                ..Provider::default()
            },
        );
        target_names.push(format!("{name}/upstream-model"));
    }
    config.models.insert(
        "auto".into(),
        Model {
            targets: target_names,
            ..Model::default()
        },
    );
    config
}

async fn gateway(config: Config) -> Result<TestServer> {
    let state = Arc::new(AppState::new(
        config,
        PathBuf::from("integration-unused.toml"),
    )?);
    spawn(server::routes(state)).await
}

fn request_body() -> serde_json::Value {
    serde_json::json!({
        "model": "auto",
        "messages": [{"role": "user", "content": "fixture-only"}],
        "max_tokens": 8
    })
}

#[tokio::test]
async fn fallback_rewrites_model_and_replaces_credentials() -> Result<()> {
    let first = spawn(Router::new().route(
        "/v1/chat/completions",
        post(|| async { StatusCode::TOO_MANY_REQUESTS }),
    ))
    .await?;
    let calls = Arc::new(AtomicUsize::new(0));
    let seen_auth = Arc::new(Mutex::new(String::new()));
    let seen_model = Arc::new(Mutex::new(String::new()));
    let second = {
        let calls = Arc::clone(&calls);
        let seen_auth = Arc::clone(&seen_auth);
        let seen_model = Arc::clone(&seen_model);
        spawn(Router::new().route(
            "/v1/chat/completions",
            post(move |headers: HeaderMap, body: Bytes| {
                let calls = Arc::clone(&calls);
                let seen_auth = Arc::clone(&seen_auth);
                let seen_model = Arc::clone(&seen_model);
                async move {
                    calls.fetch_add(1, Ordering::Relaxed);
                    if let Ok(mut slot) = seen_auth.lock() {
                        *slot = headers
                            .get("authorization")
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default()
                            .to_owned();
                    }
                    let payload: serde_json::Value =
                        serde_json::from_slice(&body).unwrap_or_default();
                    if let Ok(mut slot) = seen_model.lock() {
                        *slot = payload
                            .get("model")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                    }
                    axum::Json(serde_json::json!({"id": "fallback-ok"}))
                }
            }),
        ))
        .await?
    };
    std::env::set_var("NEXGATE_TEST_FIRST_KEY", "first-secret");
    std::env::set_var("NEXGATE_TEST_SECOND_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_FALLBACK_TOKEN", "gateway-secret-token");
    let gateway = gateway(config(
        vec![
            (
                "first".into(),
                first.address,
                "NEXGATE_TEST_FIRST_KEY".into(),
            ),
            (
                "second".into(),
                second.address,
                "NEXGATE_TEST_SECOND_KEY".into(),
            ),
        ],
        "NEXGATE_TEST_FALLBACK_TOKEN",
    ))
    .await?;
    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", gateway.address))
        .bearer_auth("gateway-secret-token")
        .json(&request_body())
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("x-nexgate-fallbacks")
            .and_then(|v| v.to_str().ok()),
        Some("1")
    );
    assert_eq!(
        response
            .json::<serde_json::Value>()
            .await?
            .get("id")
            .and_then(|v| v.as_str()),
        Some("fallback-ok")
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        seen_auth.lock().map(|v| v.clone()).unwrap_or_default(),
        "Bearer provider-secret"
    );
    assert_eq!(
        seen_model.lock().map(|v| v.clone()).unwrap_or_default(),
        "upstream-model"
    );
    Ok(())
}

#[tokio::test]
async fn exact_cache_hits_without_repeating_upstream_call() -> Result<()> {
    let calls = Arc::new(AtomicUsize::new(0));
    let upstream = {
        let calls = Arc::clone(&calls);
        spawn(Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let calls = Arc::clone(&calls);
                async move {
                    let count = calls.fetch_add(1, Ordering::Relaxed) + 1;
                    axum::Json(serde_json::json!({"call": count}))
                }
            }),
        ))
        .await?
    };
    std::env::set_var("NEXGATE_TEST_CACHE_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_CACHE_ABSENT_TOKEN", "gateway-secret-token");
    let gateway = gateway(config(
        vec![(
            "cached".into(),
            upstream.address,
            "NEXGATE_TEST_CACHE_KEY".into(),
        )],
        "NEXGATE_TEST_CACHE_ABSENT_TOKEN",
    ))
    .await?;
    let client = reqwest::Client::new();
    let url = format!("http://{}/v1/chat/completions", gateway.address);
    let first = client
        .post(&url)
        .bearer_auth("gateway-secret-token")
        .json(&request_body())
        .send()
        .await?;
    assert_eq!(
        first
            .headers()
            .get("x-nexgate-cache")
            .and_then(|v| v.to_str().ok()),
        Some("miss")
    );
    assert_eq!(
        first
            .json::<serde_json::Value>()
            .await?
            .get("call")
            .and_then(|v| v.as_u64()),
        Some(1)
    );
    let second = client
        .post(&url)
        .bearer_auth("gateway-secret-token")
        .json(&request_body())
        .send()
        .await?;
    assert_eq!(
        second
            .headers()
            .get("x-nexgate-cache")
            .and_then(|v| v.to_str().ok()),
        Some("hit")
    );
    assert_eq!(
        second
            .json::<serde_json::Value>()
            .await?
            .get("call")
            .and_then(|v| v.as_u64()),
        Some(1)
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    Ok(())
}

#[tokio::test]
async fn unauthorized_request_never_reaches_provider() -> Result<()> {
    let calls = Arc::new(AtomicUsize::new(0));
    let upstream = {
        let calls = Arc::clone(&calls);
        spawn(Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let calls = Arc::clone(&calls);
                async move {
                    calls.fetch_add(1, Ordering::Relaxed);
                    StatusCode::OK
                }
            }),
        ))
        .await?
    };
    std::env::set_var("NEXGATE_TEST_AUTH_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_AUTH_TOKEN", "correct-gateway-token");
    let gateway = gateway(config(
        vec![(
            "auth".into(),
            upstream.address,
            "NEXGATE_TEST_AUTH_KEY".into(),
        )],
        "NEXGATE_TEST_AUTH_TOKEN",
    ))
    .await?;
    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", gateway.address))
        .bearer_auth("wrong-gateway-token")
        .json(&request_body())
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    Ok(())
}

#[tokio::test]
async fn streaming_forwards_chunks_without_cache() -> Result<()> {
    let upstream = spawn(Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let stream = async_stream::stream! {
                yield Ok::<Bytes, std::io::Error>(Bytes::from_static(b"data: first\n\n"));
                tokio::time::sleep(Duration::from_millis(100)).await;
                yield Ok::<Bytes, std::io::Error>(Bytes::from_static(b"data: [DONE]\n\n"));
            };
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(stream))
                .unwrap_or_else(|_| Response::new(Body::empty()))
        }),
    ))
    .await?;
    std::env::set_var("NEXGATE_TEST_STREAM_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_STREAM_ABSENT_TOKEN", "gateway-secret-token");
    let gateway = gateway(config(
        vec![(
            "stream".into(),
            upstream.address,
            "NEXGATE_TEST_STREAM_KEY".into(),
        )],
        "NEXGATE_TEST_STREAM_ABSENT_TOKEN",
    ))
    .await?;
    let mut payload = request_body();
    payload["stream"] = serde_json::Value::Bool(true);
    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", gateway.address))
        .bearer_auth("gateway-secret-token")
        .json(&payload)
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("x-nexgate-cache")
            .and_then(|v| v.to_str().ok()),
        Some("not-cacheable")
    );
    let mut stream = response.bytes_stream();
    let first = stream
        .next()
        .await
        .context("missing first stream chunk")??;
    assert_eq!(first, Bytes::from_static(b"data: first\n\n"));
    let second = stream
        .next()
        .await
        .context("missing second stream chunk")??;
    assert_eq!(second, Bytes::from_static(b"data: [DONE]\n\n"));
    Ok(())
}

#[tokio::test]
async fn chat_response_reports_the_requested_model() -> Result<()> {
    let upstream = spawn(Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            axum::Json(serde_json::json!({
                "id": "chatcmpl-1",
                "model": "upstream-model",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}}],
                "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
            }))
        }),
    ))
    .await?;
    std::env::set_var("NEXGATE_TEST_MODELREWRITE_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_MODELREWRITE_TOKEN", "gateway-secret-token");
    let gateway = gateway(config(
        vec![(
            "rewrite".into(),
            upstream.address,
            "NEXGATE_TEST_MODELREWRITE_KEY".into(),
        )],
        "NEXGATE_TEST_MODELREWRITE_TOKEN",
    ))
    .await?;
    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", gateway.address))
        .bearer_auth("gateway-secret-token")
        .json(&request_body())
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await?;
    assert_eq!(body["model"], "auto");
    assert_eq!(body["usage"]["total_tokens"], 5);
    Ok(())
}

#[tokio::test]
async fn streamed_chunks_report_the_requested_model() -> Result<()> {
    let upstream = spawn(Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let stream = async_stream::stream! {
                yield Ok::<Bytes, std::io::Error>(Bytes::from_static(
                    b"data: {\"id\":\"1\",\"model\":\"upstream-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"}}]}\n\n",
                ));
                yield Ok::<Bytes, std::io::Error>(Bytes::from_static(
                    b"data: {\"id\":\"1\",\"model\":\"upstr",
                ));
                yield Ok::<Bytes, std::io::Error>(Bytes::from_static(
                    b"eam-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"b\"}}]}\n\ndata: [DONE]\n\n",
                ));
            };
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(stream))
                .unwrap_or_else(|_| Response::new(Body::empty()))
        }),
    ))
    .await?;
    std::env::set_var("NEXGATE_TEST_STREAMREWRITE_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_STREAMREWRITE_TOKEN", "gateway-secret-token");
    let gateway = gateway(config(
        vec![(
            "streamrewrite".into(),
            upstream.address,
            "NEXGATE_TEST_STREAMREWRITE_KEY".into(),
        )],
        "NEXGATE_TEST_STREAMREWRITE_TOKEN",
    ))
    .await?;
    let mut payload = request_body();
    payload["stream"] = serde_json::Value::Bool(true);
    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", gateway.address))
        .bearer_auth("gateway-secret-token")
        .json(&payload)
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await?;
    let mut models = Vec::new();
    for line in text.lines() {
        let Some(payload) = line.strip_prefix("data:") else {
            continue;
        };
        let payload = payload.trim();
        if payload == "[DONE]" {
            models.push("[DONE]".to_owned());
            continue;
        }
        let chunk: serde_json::Value = serde_json::from_str(payload)?;
        models.push(chunk["model"].as_str().unwrap_or_default().to_owned());
    }
    assert_eq!(models, vec!["auto", "auto", "[DONE]"]);
    Ok(())
}

#[tokio::test]
async fn accepts_every_baseline_credential_header_shape() -> Result<()> {
    let upstream = spawn(Router::new().route(
        "/v1/chat/completions",
        post(|| async { axum::Json(serde_json::json!({"id": "ok"})) }),
    ))
    .await?;
    std::env::set_var("NEXGATE_TEST_SHAPE_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_SHAPE_TOKEN", "gateway-secret-token");
    let gateway = gateway(config(
        vec![(
            "shape".into(),
            upstream.address,
            "NEXGATE_TEST_SHAPE_KEY".into(),
        )],
        "NEXGATE_TEST_SHAPE_TOKEN",
    ))
    .await?;
    let client = reqwest::Client::new();
    let url = format!("http://{}/v1/chat/completions", gateway.address);
    for (name, value) in [
        ("authorization", "Bearer gateway-secret-token"),
        ("x-api-key", "gateway-secret-token"),
        ("x-litellm-api-key", "Bearer gateway-secret-token"),
        ("x-litellm-api-key", "gateway-secret-token"),
    ] {
        let response = client
            .post(&url)
            .header(name, value)
            .json(&request_body())
            .send()
            .await?;
        assert_eq!(response.status(), StatusCode::OK, "{name}");
    }
    let rejected = client
        .post(&url)
        .header("x-litellm-api-key", "wrong-gateway-token-value")
        .json(&request_body())
        .send()
        .await?;
    assert_eq!(rejected.status(), StatusCode::UNAUTHORIZED);
    Ok(())
}

#[tokio::test]
async fn forwards_only_allowlisted_headers_upstream() -> Result<()> {
    let seen = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let upstream = {
        let seen = Arc::clone(&seen);
        spawn(Router::new().route(
            "/v1/chat/completions",
            post(move |headers: HeaderMap| {
                let seen = Arc::clone(&seen);
                async move {
                    if let Ok(mut slot) = seen.lock() {
                        slot.extend(headers.iter().map(|(name, value)| {
                            (
                                name.as_str().to_owned(),
                                value.to_str().unwrap_or_default().to_owned(),
                            )
                        }));
                    }
                    axum::Json(serde_json::json!({"id": "ok"}))
                }
            }),
        ))
        .await?
    };
    std::env::set_var("NEXGATE_TEST_HDR_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_HDR_TOKEN", "gateway-secret-token");
    let gateway = gateway(config(
        vec![(
            "hdr".into(),
            upstream.address,
            "NEXGATE_TEST_HDR_KEY".into(),
        )],
        "NEXGATE_TEST_HDR_TOKEN",
    ))
    .await?;
    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", gateway.address))
        .header("x-litellm-api-key", "Bearer gateway-secret-token")
        .header("anthropic-beta", "prompt-caching-2024-07-31")
        .header("openai-beta", "assistants=v2")
        .header("cookie", "session=must-not-leak")
        .json(&request_body())
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let captured = seen.lock().map(|value| value.clone()).unwrap_or_default();
    let value_of = |name: &str| {
        captured
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.clone())
    };
    assert_eq!(
        value_of("anthropic-beta").as_deref(),
        Some("prompt-caching-2024-07-31")
    );
    assert_eq!(value_of("openai-beta").as_deref(), Some("assistants=v2"));
    assert_eq!(
        value_of("authorization").as_deref(),
        Some("Bearer provider-secret")
    );
    assert!(value_of("cookie").is_none());
    assert!(value_of("x-litellm-api-key").is_none());
    assert!(value_of("x-api-key").is_none());
    assert!(captured
        .iter()
        .all(|(_, value)| !value.contains("gateway-secret-token")));
    Ok(())
}

#[tokio::test]
async fn health_endpoints_match_baseline_shapes_without_credentials() -> Result<()> {
    let upstream =
        spawn(Router::new().route("/v1/chat/completions", post(|| async { StatusCode::OK })))
            .await?;
    std::env::set_var("NEXGATE_TEST_HEALTH_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_HEALTH_TOKEN", "gateway-secret-token");
    let gateway = gateway(config(
        vec![(
            "health".into(),
            upstream.address,
            "NEXGATE_TEST_HEALTH_KEY".into(),
        )],
        "NEXGATE_TEST_HEALTH_TOKEN",
    ))
    .await?;
    let client = reqwest::Client::new();
    let base = format!("http://{}", gateway.address);
    let liveliness = client
        .get(format!("{base}/health/liveliness"))
        .send()
        .await?;
    assert_eq!(liveliness.status(), StatusCode::OK);
    assert_eq!(
        liveliness.json::<serde_json::Value>().await?,
        serde_json::json!("I'm alive!")
    );
    let readiness = client
        .get(format!("{base}/health/readiness"))
        .send()
        .await?;
    assert_eq!(readiness.status(), StatusCode::OK);
    let body = readiness.json::<serde_json::Value>().await?;
    assert_eq!(body.get("status").and_then(|v| v.as_str()), Some("healthy"));
    Ok(())
}

#[tokio::test]
async fn unreachable_key_store_fails_readiness_only() -> Result<()> {
    let upstream = spawn(Router::new().route(
        "/v1/chat/completions",
        post(|| async { axum::Json(serde_json::json!({"id": "ok"})) }),
    ))
    .await?;
    std::env::set_var("NEXGATE_TEST_DEAD_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_DEAD_TOKEN", "gateway-secret-token");
    std::env::set_var(
        "NEXGATE_TEST_DEAD_DB",
        "postgres://nexgate:secret@127.0.0.1:1/nexgate",
    );
    let mut cfg = config(
        vec![(
            "dead".into(),
            upstream.address,
            "NEXGATE_TEST_DEAD_KEY".into(),
        )],
        "NEXGATE_TEST_DEAD_TOKEN",
    );
    cfg.auth.database_url_env = Some("NEXGATE_TEST_DEAD_DB".into());
    let gateway = gateway(cfg).await?;
    let client = reqwest::Client::new();
    let base = format!("http://{}", gateway.address);

    let readiness = client
        .get(format!("{base}/health/readiness"))
        .send()
        .await?;
    assert_eq!(readiness.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = readiness.json::<serde_json::Value>().await?;
    assert_eq!(
        body.get("status").and_then(|v| v.as_str()),
        Some("unhealthy")
    );
    assert_eq!(body.get("db").and_then(|v| v.as_str()), Some("unreachable"));

    let liveliness = client
        .get(format!("{base}/health/liveliness"))
        .send()
        .await?;
    assert_eq!(liveliness.status(), StatusCode::OK);

    // The master key never touches the key store, so traffic keeps flowing.
    let master = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth("gateway-secret-token")
        .json(&request_body())
        .send()
        .await?;
    assert_eq!(master.status(), StatusCode::OK);

    let virtual_key = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth("sk-virtual-key")
        .json(&request_body())
        .send()
        .await?;
    assert_eq!(virtual_key.status(), StatusCode::SERVICE_UNAVAILABLE);
    Ok(())
}

#[tokio::test]
async fn terminal_upstream_error_does_not_echo_provider_credentials() -> Result<()> {
    let upstream = spawn(Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            (
                StatusCode::BAD_REQUEST,
                axum::Json(serde_json::json!({
                    "error": {
                        "message": "rejected; received Authorization: Bearer provider-secret",
                        "type": "invalid_request_error"
                    }
                })),
            )
        }),
    ))
    .await?;
    std::env::set_var("NEXGATE_TEST_REDACT_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_REDACT_TOKEN", "gateway-secret-token");
    let gateway = gateway(config(
        vec![(
            "redact".into(),
            upstream.address,
            "NEXGATE_TEST_REDACT_KEY".into(),
        )],
        "NEXGATE_TEST_REDACT_TOKEN",
    ))
    .await?;
    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", gateway.address))
        .bearer_auth("gateway-secret-token")
        .json(&request_body())
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let text = response.text().await?;
    assert!(
        !text.contains("provider-secret"),
        "credential leaked: {text}"
    );
    assert!(text.contains("[redacted]"));
    Ok(())
}

#[tokio::test]
async fn redaction_masks_a_truncated_echo_and_keeps_plain_text() -> Result<()> {
    let upstream = spawn(Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            (
                StatusCode::BAD_REQUEST,
                axum::Json(serde_json::json!({
                    "error": {
                        "message": "Incorrect API key provided: provider-secret-",
                        "type": "invalid_request_error"
                    }
                })),
            )
        }),
    ))
    .await?;
    std::env::set_var("NEXGATE_TEST_PREFIX_KEY", "provider-secret-value");
    std::env::set_var("NEXGATE_TEST_PREFIX_TOKEN", "gateway-secret-token");
    let gateway = gateway(config(
        vec![(
            "prefix".into(),
            upstream.address,
            "NEXGATE_TEST_PREFIX_KEY".into(),
        )],
        "NEXGATE_TEST_PREFIX_TOKEN",
    ))
    .await?;
    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", gateway.address))
        .bearer_auth("gateway-secret-token")
        .json(&request_body())
        .send()
        .await?;
    let text = response.text().await?;
    assert!(!text.contains("provider-secret-"), "prefix leaked: {text}");
    assert!(
        text.contains("invalid_request_error"),
        "plain text was destroyed: {text}"
    );
    Ok(())
}

#[tokio::test]
async fn missing_inbound_token_refuses_to_start() -> Result<()> {
    std::env::remove_var("NEXGATE_TEST_NO_TOKEN");
    let state = AppState::new(
        config(Vec::new(), "NEXGATE_TEST_NO_TOKEN"),
        PathBuf::from("integration-unused.toml"),
    );
    assert!(
        state.is_err(),
        "gateway must not start without an inbound token"
    );
    Ok(())
}

#[tokio::test]
async fn error_bodies_match_baseline_shape() -> Result<()> {
    let upstream = spawn(Router::new().route(
        "/v1/chat/completions",
        post(|| async { axum::Json(serde_json::json!({"id": "ok"})) }),
    ))
    .await?;
    std::env::set_var("NEXGATE_TEST_ERR_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_ERR_TOKEN", "gateway-secret-token");
    let gateway = gateway(config(
        vec![(
            "err".into(),
            upstream.address,
            "NEXGATE_TEST_ERR_KEY".into(),
        )],
        "NEXGATE_TEST_ERR_TOKEN",
    ))
    .await?;
    let client = reqwest::Client::new();
    let url = format!("http://{}/v1/chat/completions", gateway.address);

    let mut unknown = request_body();
    unknown["model"] = serde_json::Value::String("missing-alias".into());
    let response = client
        .post(&url)
        .bearer_auth("gateway-secret-token")
        .json(&unknown)
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let error = response
        .json::<serde_json::Value>()
        .await?
        .get("error")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    assert_eq!(
        error.get("type").and_then(|v| v.as_str()),
        Some("not_found_error")
    );
    assert_eq!(error.get("code").and_then(|v| v.as_u64()), Some(404));
    assert!(error.get("param").is_some_and(|v| v.is_null()));

    let unauthenticated = client.post(&url).json(&request_body()).send().await?;
    assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
    let error = unauthenticated
        .json::<serde_json::Value>()
        .await?
        .get("error")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    assert_eq!(
        error.get("type").and_then(|v| v.as_str()),
        Some("auth_error")
    );
    assert_eq!(error.get("code").and_then(|v| v.as_u64()), Some(401));
    Ok(())
}

#[tokio::test]
async fn streaming_response_holds_its_admission_slot() -> Result<()> {
    let upstream = spawn(Router::new().route(
        "/v1/chat/completions",
        post(|body: Bytes| async move {
            let payload: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            if payload
                .get("stream")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
            {
                let stream = async_stream::stream! {
                    yield Ok::<Bytes, std::io::Error>(Bytes::from_static(b"data: first\n\n"));
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    yield Ok::<Bytes, std::io::Error>(Bytes::from_static(b"data: [DONE]\n\n"));
                };
                return Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from_stream(stream))
                    .unwrap_or_else(|_| Response::new(Body::empty()));
            }
            axum::Json(serde_json::json!({"id": "ok"})).into_response()
        }),
    ))
    .await?;
    std::env::set_var("NEXGATE_TEST_SLOT_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_SLOT_TOKEN", "gateway-secret-token");
    let mut single_slot = config(
        vec![(
            "slot".into(),
            upstream.address,
            "NEXGATE_TEST_SLOT_KEY".into(),
        )],
        "NEXGATE_TEST_SLOT_TOKEN",
    );
    single_slot.server.max_concurrent_requests = 1;
    let gateway = gateway(single_slot).await?;
    let client = reqwest::Client::new();
    let url = format!("http://{}/v1/chat/completions", gateway.address);

    let mut streaming = request_body();
    streaming["stream"] = serde_json::Value::Bool(true);
    let held = client
        .post(&url)
        .bearer_auth("gateway-secret-token")
        .json(&streaming)
        .send()
        .await?;
    assert_eq!(held.status(), StatusCode::OK);

    let blocked = tokio::time::timeout(
        Duration::from_millis(300),
        client
            .post(&url)
            .bearer_auth("gateway-secret-token")
            .json(&request_body())
            .send(),
    )
    .await;
    assert!(
        blocked.is_err(),
        "second request must wait while the stream holds the only slot"
    );

    drop(held);

    let released = tokio::time::timeout(
        Duration::from_secs(10),
        client
            .post(&url)
            .bearer_auth("gateway-secret-token")
            .json(&request_body())
            .send(),
    )
    .await
    .context("slot was not released after the stream was dropped")??;
    assert_eq!(released.status(), StatusCode::OK);
    Ok(())
}

struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
    }
}

#[tokio::test]
async fn sigterm_drains_in_flight_stream() -> Result<()> {
    let upstream = spawn(Router::new().route(
        "/v1/chat/completions",
        post(|body: Bytes| async move {
            let payload: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            if payload
                .get("stream")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
            {
                let stream = async_stream::stream! {
                    for index in 0..6 {
                        yield Ok::<Bytes, std::io::Error>(Bytes::from(format!(
                            "data: {{\"index\":{index}}}\n\n"
                        )));
                        tokio::time::sleep(Duration::from_millis(150)).await;
                    }
                    yield Ok::<Bytes, std::io::Error>(Bytes::from_static(b"data: [DONE]\n\n"));
                };
                return Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from_stream(stream))
                    .unwrap_or_else(|_| Response::new(Body::empty()));
            }
            axum::Json(serde_json::json!({"id": "ok"})).into_response()
        }),
    ))
    .await?;

    let port = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0")?;
        probe.local_addr()?.port()
    };
    let dir = tempfile::tempdir()?;
    let config_path = dir.path().join("config.toml");
    std::fs::write(
        &config_path,
        format!(
            "[server]\nhost = \"127.0.0.1\"\nport = {port}\ntoken_env = \"NEXGATE_TEST_DRAIN_TOKEN\"\n\n\
             [cache]\nenabled = false\n\n\
             [providers.drain]\nenabled = true\nprotocol = \"openai\"\nbase_url = \"http://{}/v1\"\napi_key_env = \"NEXGATE_TEST_DRAIN_KEY\"\n\n\
             [models.drain]\nenabled = true\nprotocol = \"openai\"\nstrategy = \"priority\"\ncache = false\ntargets = [\"drain/upstream-model\"]\n",
            upstream.address
        ),
    )?;

    let mut child = ChildGuard(
        std::process::Command::new(env!("CARGO_BIN_EXE_nexgate"))
            .arg("--config")
            .arg(&config_path)
            .arg("serve")
            .env("NEXGATE_TEST_DRAIN_TOKEN", "gateway-secret-token")
            .env("NEXGATE_TEST_DRAIN_KEY", "provider-secret")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?,
    );

    let client = reqwest::Client::new();
    let base = format!("http://127.0.0.1:{port}");
    let mut ready = false;
    for _ in 0..100 {
        if let Ok(response) = client.get(format!("{base}/healthz")).send().await {
            if response.status() == StatusCode::OK {
                ready = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(ready, "gateway did not become ready");

    let mut streaming = request_body();
    streaming["model"] = serde_json::Value::String("drain".into());
    streaming["stream"] = serde_json::Value::Bool(true);
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth("gateway-secret-token")
        .json(&streaming)
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);

    let mut stream = response.bytes_stream();
    let first = stream.next().await.context("missing first chunk")??;
    assert!(first.starts_with(b"data:"));

    let signalled = std::process::Command::new("kill")
        .args(["-TERM", &child.0.id().to_string()])
        .status()?;
    assert!(signalled.success(), "failed to signal the gateway");

    let mut terminal = None;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if chunk
            .windows(6)
            .any(|window| window == b"[DONE]".as_slice())
        {
            terminal = Some("[DONE]");
            break;
        }
    }
    assert_eq!(terminal, Some("[DONE]"), "stream must drain after SIGTERM");

    let mut exited = None;
    for _ in 0..100 {
        if let Some(code) = child.0.try_wait()? {
            exited = Some(code);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let code = exited.context("gateway did not exit after draining")?;
    assert!(code.success(), "gateway exit code {code}");
    Ok(())
}

#[tokio::test]
async fn alias_resolves_to_its_target_model() -> Result<()> {
    let upstream = spawn(Router::new().route(
        "/v1/chat/completions",
        post(|| async { axum::Json(serde_json::json!({"id": "ok"})) }),
    ))
    .await?;
    std::env::set_var("NEXGATE_TEST_ALIAS_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_ALIAS_TOKEN", "gateway-secret-token");
    let mut cfg = config(
        vec![(
            "alias".into(),
            upstream.address,
            "NEXGATE_TEST_ALIAS_KEY".into(),
        )],
        "NEXGATE_TEST_ALIAS_TOKEN",
    );
    cfg.aliases.insert("short".into(), "auto".into());
    let gateway = gateway(cfg).await?;
    let client = reqwest::Client::new();
    let base = format!("http://{}", gateway.address);

    let models = client
        .get(format!("{base}/v1/models"))
        .bearer_auth("gateway-secret-token")
        .send()
        .await?
        .json::<serde_json::Value>()
        .await?;
    let ids: Vec<String> = models["data"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|model| model["id"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    assert!(ids.contains(&"auto".to_string()));
    assert!(ids.contains(&"short".to_string()));

    let mut payload = request_body();
    payload["model"] = serde_json::Value::String("short".into());
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth("gateway-secret-token")
        .json(&payload)
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn anthropic_base_without_v1_targets_v1_messages() -> Result<()> {
    let seen_path = Arc::new(Mutex::new(String::new()));
    let upstream = {
        let seen_path = Arc::clone(&seen_path);
        spawn(Router::new().route(
            "/v1/messages",
            post(move |uri: axum::http::Uri| {
                let seen_path = Arc::clone(&seen_path);
                async move {
                    if let Ok(mut slot) = seen_path.lock() {
                        *slot = uri.path().to_owned();
                    }
                    axum::Json(serde_json::json!({"type": "message"}))
                }
            }),
        ))
        .await?
    };
    std::env::set_var("NEXGATE_TEST_ANTH_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_ANTH_TOKEN", "gateway-secret-token");
    let mut cfg = Config::default();
    cfg.server.token_env = "NEXGATE_TEST_ANTH_TOKEN".into();
    cfg.providers.insert(
        "anth".into(),
        Provider {
            protocol: Protocol::Anthropic,
            base_url: format!("http://{}", upstream.address),
            api_key_env: "NEXGATE_TEST_ANTH_KEY".into(),
            ..Provider::default()
        },
    );
    cfg.models.insert(
        "claude".into(),
        Model {
            protocol: Protocol::Anthropic,
            targets: vec!["anth/claude-x".into()],
            ..Model::default()
        },
    );
    let gateway = gateway(cfg).await?;
    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/messages", gateway.address))
        .bearer_auth("gateway-secret-token")
        .header("anthropic-version", "2023-06-01")
        .json(&serde_json::json!({
            "model": "claude",
            "max_tokens": 4,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        seen_path
            .lock()
            .map(|path| path.clone())
            .unwrap_or_default(),
        "/v1/messages"
    );
    Ok(())
}

#[tokio::test]
async fn provider_headers_come_from_environment() -> Result<()> {
    let seen = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let upstream = {
        let seen = Arc::clone(&seen);
        spawn(Router::new().route(
            "/v1/chat/completions",
            post(move |headers: HeaderMap| {
                let seen = Arc::clone(&seen);
                async move {
                    if let Ok(mut slot) = seen.lock() {
                        slot.extend(headers.iter().map(|(name, value)| {
                            (
                                name.as_str().to_owned(),
                                value.to_str().unwrap_or_default().to_owned(),
                            )
                        }));
                    }
                    axum::Json(serde_json::json!({"id": "ok"}))
                }
            }),
        ))
        .await?
    };
    std::env::set_var("NEXGATE_TEST_PH_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_PH_ID", "cf-access-id-value");
    std::env::set_var("NEXGATE_TEST_PH_TOKEN", "gateway-secret-token");
    let mut cfg = config(
        vec![("ph".into(), upstream.address, "NEXGATE_TEST_PH_KEY".into())],
        "NEXGATE_TEST_PH_TOKEN",
    );
    if let Some(provider) = cfg.providers.get_mut("ph") {
        provider
            .header_env
            .insert("CF-Access-Client-Id".into(), "NEXGATE_TEST_PH_ID".into());
    }
    let gateway = gateway(cfg).await?;
    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", gateway.address))
        .bearer_auth("gateway-secret-token")
        .json(&request_body())
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let captured = seen.lock().map(|value| value.clone()).unwrap_or_default();
    assert!(captured
        .iter()
        .any(|(name, value)| name == "cf-access-client-id" && value == "cf-access-id-value"));
    Ok(())
}

#[tokio::test]
async fn configured_fallback_status_advances_the_chain() -> Result<()> {
    let first = spawn(Router::new().route(
        "/v1/chat/completions",
        post(|| async { StatusCode::NOT_FOUND }),
    ))
    .await?;
    let second = spawn(Router::new().route(
        "/v1/chat/completions",
        post(|| async { axum::Json(serde_json::json!({"id": "second"})) }),
    ))
    .await?;
    std::env::set_var("NEXGATE_TEST_FB1_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_FB2_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_FB_TOKEN", "gateway-secret-token");
    let mut cfg = config(
        vec![
            ("first".into(), first.address, "NEXGATE_TEST_FB1_KEY".into()),
            (
                "second".into(),
                second.address,
                "NEXGATE_TEST_FB2_KEY".into(),
            ),
        ],
        "NEXGATE_TEST_FB_TOKEN",
    );
    if let Some(model) = cfg.models.get_mut("auto") {
        model.fallback_statuses = vec![404];
    }
    let gateway = gateway(cfg).await?;
    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", gateway.address))
        .bearer_auth("gateway-secret-token")
        .json(&request_body())
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("x-nexgate-fallbacks")
            .and_then(|value| value.to_str().ok()),
        Some("1")
    );
    Ok(())
}

#[tokio::test]
async fn embeddings_route_proxies_to_the_upstream_embeddings_path() -> Result<()> {
    let seen_path = Arc::new(Mutex::new(String::new()));
    let upstream = {
        let seen_path = Arc::clone(&seen_path);
        spawn(Router::new().route(
            "/v1/embeddings",
            post(move |uri: axum::http::Uri| {
                let seen_path = Arc::clone(&seen_path);
                async move {
                    if let Ok(mut slot) = seen_path.lock() {
                        *slot = uri.path().to_owned();
                    }
                    axum::Json(
                        serde_json::json!({"object": "list", "data": [{"embedding": [0.1]}]}),
                    )
                }
            }),
        ))
        .await?
    };
    std::env::set_var("NEXGATE_TEST_EMB_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_EMB_TOKEN", "gateway-secret-token");
    let gateway = gateway(config(
        vec![(
            "emb".into(),
            upstream.address,
            "NEXGATE_TEST_EMB_KEY".into(),
        )],
        "NEXGATE_TEST_EMB_TOKEN",
    ))
    .await?;
    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/embeddings", gateway.address))
        .bearer_auth("gateway-secret-token")
        .json(&serde_json::json!({"model": "auto", "input": "hi"}))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("x-nexgate-cache")
            .and_then(|value| value.to_str().ok()),
        Some("not-cacheable")
    );
    assert_eq!(
        seen_path
            .lock()
            .map(|path| path.clone())
            .unwrap_or_default(),
        "/v1/embeddings"
    );
    Ok(())
}

#[tokio::test]
async fn count_tokens_route_targets_v1_messages_count_tokens() -> Result<()> {
    let seen_path = Arc::new(Mutex::new(String::new()));
    let upstream = {
        let seen_path = Arc::clone(&seen_path);
        spawn(Router::new().route(
            "/v1/messages/count_tokens",
            post(move |uri: axum::http::Uri| {
                let seen_path = Arc::clone(&seen_path);
                async move {
                    if let Ok(mut slot) = seen_path.lock() {
                        *slot = uri.path().to_owned();
                    }
                    axum::Json(serde_json::json!({"input_tokens": 7}))
                }
            }),
        ))
        .await?
    };
    std::env::set_var("NEXGATE_TEST_CT_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_CT_TOKEN", "gateway-secret-token");
    let mut cfg = Config::default();
    cfg.server.token_env = "NEXGATE_TEST_CT_TOKEN".into();
    cfg.providers.insert(
        "anth".into(),
        Provider {
            protocol: Protocol::Anthropic,
            base_url: format!("http://{}", upstream.address),
            api_key_env: "NEXGATE_TEST_CT_KEY".into(),
            ..Provider::default()
        },
    );
    cfg.models.insert(
        "claude".into(),
        Model {
            protocol: Protocol::Anthropic,
            targets: vec!["anth/claude-x".into()],
            ..Model::default()
        },
    );
    let gateway = gateway(cfg).await?;
    let response = reqwest::Client::new()
        .post(format!(
            "http://{}/v1/messages/count_tokens",
            gateway.address
        ))
        .bearer_auth("gateway-secret-token")
        .header("anthropic-version", "2023-06-01")
        .json(&serde_json::json!({
            "model": "claude",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        seen_path
            .lock()
            .map(|path| path.clone())
            .unwrap_or_default(),
        "/v1/messages/count_tokens"
    );
    Ok(())
}

#[tokio::test]
async fn model_info_exposes_litellm_shape_and_requires_auth() -> Result<()> {
    let upstream =
        spawn(Router::new().route("/v1/chat/completions", post(|| async { StatusCode::OK })))
            .await?;
    std::env::set_var("NEXGATE_TEST_INFO_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_INFO_TOKEN", "gateway-secret-token");
    let mut cfg = config(
        vec![(
            "info".into(),
            upstream.address,
            "NEXGATE_TEST_INFO_KEY".into(),
        )],
        "NEXGATE_TEST_INFO_TOKEN",
    );
    if let Some(model) = cfg.models.get_mut("auto") {
        model.info.max_input_tokens = Some(262_144);
        model.info.max_output_tokens = Some(16_384);
        model.info.supports_vision = Some(true);
    }
    cfg.aliases.insert("short".into(), "auto".into());
    let gateway = gateway(cfg).await?;
    let client = reqwest::Client::new();
    let url = format!("http://{}/model/info", gateway.address);

    assert_eq!(
        client.get(&url).send().await?.status(),
        StatusCode::UNAUTHORIZED
    );

    let body = client
        .get(&url)
        .bearer_auth("gateway-secret-token")
        .send()
        .await?
        .json::<serde_json::Value>()
        .await?;
    let entries = body["data"].as_array().cloned().unwrap_or_default();
    let names: Vec<String> = entries
        .iter()
        .filter_map(|entry| entry["model_name"].as_str().map(str::to_owned))
        .collect();
    assert!(names.contains(&"auto".to_string()));
    assert!(names.contains(&"short".to_string()));

    let entry = entries
        .iter()
        .find(|entry| entry["model_name"] == "auto")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    assert!(entry["litellm_params"]["model"]
        .as_str()
        .unwrap_or_default()
        .starts_with("openai/"));
    assert_eq!(entry["model_info"]["mode"].as_str(), Some("chat"));
    assert_eq!(
        entry["model_info"]["max_input_tokens"].as_u64(),
        Some(262_144)
    );
    assert_eq!(
        entry["model_info"]["max_output_tokens"].as_u64(),
        Some(16_384)
    );
    assert_eq!(entry["model_info"]["supports_vision"].as_bool(), Some(true));
    Ok(())
}

#[tokio::test]
async fn metrics_endpoint_is_unauthenticated_prometheus_text() -> Result<()> {
    let upstream =
        spawn(Router::new().route("/v1/chat/completions", post(|| async { StatusCode::OK })))
            .await?;
    std::env::set_var("NEXGATE_TEST_MET_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_MET_TOKEN", "gateway-secret-token");
    let gateway = gateway(config(
        vec![(
            "met".into(),
            upstream.address,
            "NEXGATE_TEST_MET_KEY".into(),
        )],
        "NEXGATE_TEST_MET_TOKEN",
    ))
    .await?;
    let client = reqwest::Client::new();

    let response = client
        .get(format!("http://{}/metrics", gateway.address))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .starts_with("text/plain"));
    let body = response.text().await?;
    assert!(body.contains("nexgate_requests_total"));
    assert!(body.contains("nexgate_cache_entries"));

    let trailing = client
        .get(format!("http://{}/metrics/", gateway.address))
        .send()
        .await?;
    assert_eq!(trailing.status(), StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn responses_bridge_translates_request_and_response() -> Result<()> {
    let seen = Arc::new(Mutex::new(serde_json::Value::Null));
    let upstream = {
        let seen = Arc::clone(&seen);
        spawn(Router::new().route(
            "/v1/chat/completions",
            post(move |body: Bytes| {
                let seen = Arc::clone(&seen);
                async move {
                    if let Ok(mut slot) = seen.lock() {
                        *slot = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                    }
                    axum::Json(serde_json::json!({
                        "id": "chatcmpl-1",
                        "object": "chat.completion",
                        "created": 1_700_000_000,
                        "model": "upstream-model",
                        "choices": [{
                            "index": 0,
                            "finish_reason": "stop",
                            "message": {"role": "assistant", "content": "hello"}
                        }],
                        "usage": {"prompt_tokens": 11, "completion_tokens": 3, "total_tokens": 14}
                    }))
                }
            }),
        ))
        .await?
    };
    std::env::set_var("NEXGATE_TEST_RESP_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_RESP_TOKEN", "gateway-secret-token");
    let gateway = gateway(config(
        vec![(
            "resp".into(),
            upstream.address,
            "NEXGATE_TEST_RESP_KEY".into(),
        )],
        "NEXGATE_TEST_RESP_TOKEN",
    ))
    .await?;
    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/responses", gateway.address))
        .bearer_auth("gateway-secret-token")
        .json(&serde_json::json!({
            "model": "auto",
            "instructions": "be terse",
            "input": "hi",
            "max_output_tokens": 16
        }))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.json::<serde_json::Value>().await?;
    assert_eq!(body["object"], "response");
    assert_eq!(body["status"], "completed");
    assert_eq!(body["output_text"], "hello");
    assert_eq!(body["output"][0]["type"], "message");
    assert_eq!(body["output"][0]["content"][0]["text"], "hello");
    assert_eq!(body["usage"]["input_tokens"], 11);
    assert_eq!(body["usage"]["output_tokens"], 3);
    assert_eq!(body["usage"]["total_tokens"], 14);

    let sent = seen
        .lock()
        .map(|value| value.clone())
        .unwrap_or(serde_json::Value::Null);
    assert_eq!(sent["model"], "upstream-model");
    assert_eq!(sent["max_tokens"], 16);
    assert_eq!(sent["stream"], false);
    assert_eq!(sent["messages"][0]["role"], "system");
    assert_eq!(sent["messages"][0]["content"], "be terse");
    assert_eq!(sent["messages"][1]["role"], "user");
    assert_eq!(sent["messages"][1]["content"], "hi");
    Ok(())
}

#[tokio::test]
async fn responses_bridge_streams_responses_events() -> Result<()> {
    let upstream = spawn(Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let stream = async_stream::stream! {
                yield Ok::<Bytes, std::io::Error>(Bytes::from_static(
                    b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"}}]}\n\n",
                ));
                yield Ok::<Bytes, std::io::Error>(Bytes::from_static(
                    b"data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"b\"},\"finish_reason\":\"stop\"}]}\n\n",
                ));
                yield Ok::<Bytes, std::io::Error>(Bytes::from_static(
                    b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2,\"total_tokens\":7}}\n\n",
                ));
                yield Ok::<Bytes, std::io::Error>(Bytes::from_static(b"data: [DONE]\n\n"));
            };
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(stream))
                .unwrap_or_else(|_| Response::new(Body::empty()))
        }),
    ))
    .await?;
    std::env::set_var("NEXGATE_TEST_RESPSTREAM_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_RESPSTREAM_TOKEN", "gateway-secret-token");
    let gateway = gateway(config(
        vec![(
            "stream".into(),
            upstream.address,
            "NEXGATE_TEST_RESPSTREAM_KEY".into(),
        )],
        "NEXGATE_TEST_RESPSTREAM_TOKEN",
    ))
    .await?;
    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/responses", gateway.address))
        .bearer_auth("gateway-secret-token")
        .json(&serde_json::json!({"model": "auto", "input": "hi", "stream": true}))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .starts_with("text/event-stream"));
    let text = response.text().await?;
    let events: Vec<String> = text
        .lines()
        .filter_map(|line| line.strip_prefix("event: "))
        .map(str::to_owned)
        .collect();
    for expected in [
        "response.created",
        "response.output_item.added",
        "response.content_part.added",
        "response.output_text.delta",
        "response.output_text.done",
        "response.content_part.done",
        "response.output_item.done",
        "response.completed",
    ] {
        assert!(
            events.iter().any(|event| event == expected),
            "missing {expected} in {events:?}"
        );
    }
    assert_eq!(
        events.last().map(String::as_str),
        Some("response.completed")
    );
    let final_payload = text.rsplit("data: ").next().unwrap_or_default();
    let final_json: serde_json::Value =
        serde_json::from_str(final_payload.trim()).unwrap_or(serde_json::Value::Null);
    assert_eq!(final_json["response"]["output_text"], "ab");
    assert_eq!(final_json["response"]["usage"]["total_tokens"], 7);
    Ok(())
}

#[tokio::test]
async fn responses_bridge_maps_tools_and_function_calls() -> Result<()> {
    let seen = Arc::new(Mutex::new(serde_json::Value::Null));
    let upstream = {
        let seen = Arc::clone(&seen);
        spawn(Router::new().route(
            "/v1/chat/completions",
            post(move |body: Bytes| {
                let seen = Arc::clone(&seen);
                async move {
                    if let Ok(mut slot) = seen.lock() {
                        *slot = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                    }
                    axum::Json(serde_json::json!({
                        "id": "chatcmpl-2",
                        "choices": [{
                            "index": 0,
                            "finish_reason": "tool_calls",
                            "message": {
                                "role": "assistant",
                                "content": serde_json::Value::Null,
                                "tool_calls": [{
                                    "id": "call_1",
                                    "type": "function",
                                    "function": {
                                        "name": "get_weather",
                                        "arguments": "{\"city\":\"Warsaw\"}"
                                    }
                                }]
                            }
                        }],
                        "usage": {"prompt_tokens": 4, "completion_tokens": 6, "total_tokens": 10}
                    }))
                }
            }),
        ))
        .await?
    };
    std::env::set_var("NEXGATE_TEST_RESPTOOL_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_RESPTOOL_TOKEN", "gateway-secret-token");
    let gateway = gateway(config(
        vec![(
            "tools".into(),
            upstream.address,
            "NEXGATE_TEST_RESPTOOL_KEY".into(),
        )],
        "NEXGATE_TEST_RESPTOOL_TOKEN",
    ))
    .await?;
    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/responses", gateway.address))
        .bearer_auth("gateway-secret-token")
        .json(&serde_json::json!({
            "model": "auto",
            "input": "weather?",
            "tools": [{
                "type": "function",
                "name": "get_weather",
                "description": "current weather",
                "parameters": {"type": "object"}
            }],
            "tool_choice": {"type": "function", "name": "get_weather"}
        }))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.json::<serde_json::Value>().await?;
    let call = body["output"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["type"] == "function_call")
                .cloned()
        })
        .unwrap_or(serde_json::Value::Null);
    assert_eq!(call["call_id"], "call_1");
    assert_eq!(call["name"], "get_weather");
    assert_eq!(call["arguments"], "{\"city\":\"Warsaw\"}");

    let sent = seen
        .lock()
        .map(|value| value.clone())
        .unwrap_or(serde_json::Value::Null);
    assert_eq!(sent["tools"][0]["type"], "function");
    assert_eq!(sent["tools"][0]["function"]["name"], "get_weather");
    assert_eq!(sent["tool_choice"]["function"]["name"], "get_weather");
    Ok(())
}

#[tokio::test]
async fn responses_rejects_requests_without_input() -> Result<()> {
    let upstream =
        spawn(Router::new().route("/v1/chat/completions", post(|| async { StatusCode::OK })))
            .await?;
    std::env::set_var("NEXGATE_TEST_RESPBAD_KEY", "provider-secret");
    std::env::set_var("NEXGATE_TEST_RESPBAD_TOKEN", "gateway-secret-token");
    let gateway = gateway(config(
        vec![(
            "bad".into(),
            upstream.address,
            "NEXGATE_TEST_RESPBAD_KEY".into(),
        )],
        "NEXGATE_TEST_RESPBAD_TOKEN",
    ))
    .await?;
    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/responses", gateway.address))
        .bearer_auth("gateway-secret-token")
        .json(&serde_json::json!({"model": "auto"}))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response.json::<serde_json::Value>().await?;
    assert_eq!(body["error"]["type"], "invalid_request_error");
    Ok(())
}

fn chatgpt_config(base: &str, auth_file: &str, token_env: &str) -> Config {
    let mut cfg = Config::default();
    cfg.server.token_env = token_env.into();
    cfg.providers.insert(
        "cg".into(),
        Provider {
            protocol: Protocol::ChatGpt,
            base_url: base.to_string(),
            auth_file: Some(auth_file.to_string()),
            ..Provider::default()
        },
    );
    cfg.models.insert(
        "chatgpt/gpt-x".into(),
        Model {
            protocol: Protocol::ChatGpt,
            targets: vec!["cg/gpt-x".into()],
            ..Model::default()
        },
    );
    cfg
}

#[tokio::test]
async fn chatgpt_upstream_error_does_not_echo_the_access_token() -> Result<()> {
    let upstream = spawn(Router::new().route(
        "/backend-api/codex/responses",
        post(|| async {
            (
                StatusCode::UNAUTHORIZED,
                axum::Json(serde_json::json!({
                    "error": {"message": "invalid token: test-access-token-abcdefgh"}
                })),
            )
        }),
    ))
    .await?;
    let dir = tempfile::tempdir()?;
    let auth_path = dir.path().join("auth.json");
    std::fs::write(
        &auth_path,
        serde_json::json!({
            "access_token": "test-access-token-abcdefgh",
            "account_id": "test-account",
            "expires_at": 4_102_444_800i64
        })
        .to_string(),
    )?;
    std::env::set_var("NEXGATE_TEST_CGREDACT_TOKEN", "gateway-secret-token");
    let gateway = gateway(chatgpt_config(
        &format!("http://{}/backend-api/codex", upstream.address),
        &auth_path.to_string_lossy(),
        "NEXGATE_TEST_CGREDACT_TOKEN",
    ))
    .await?;
    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/responses", gateway.address))
        .bearer_auth("gateway-secret-token")
        .json(&serde_json::json!({"model": "chatgpt/gpt-x", "input": "hi"}))
        .send()
        .await?;
    let text = response.text().await?;
    assert!(
        !text.contains("test-access-token-abcdefgh"),
        "chatgpt access token leaked: {text}"
    );
    assert!(text.contains("[redacted]"));
    Ok(())
}

#[tokio::test]
async fn chatgpt_responses_passthrough_sends_contract_and_merges_sse() -> Result<()> {
    let seen_headers = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let seen_body = Arc::new(Mutex::new(serde_json::Value::Null));
    let upstream = {
        let seen_headers = Arc::clone(&seen_headers);
        let seen_body = Arc::clone(&seen_body);
        spawn(Router::new().route(
            "/backend-api/codex/responses",
            post(move |headers: HeaderMap, body: Bytes| {
                let seen_headers = Arc::clone(&seen_headers);
                let seen_body = Arc::clone(&seen_body);
                async move {
                    if let Ok(mut slot) = seen_headers.lock() {
                        slot.extend(headers.iter().map(|(name, value)| {
                            (
                                name.as_str().to_owned(),
                                value.to_str().unwrap_or_default().to_owned(),
                            )
                        }));
                    }
                    if let Ok(mut slot) = seen_body.lock() {
                        *slot = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                    }
                    let stream = async_stream::stream! {
                        yield Ok::<Bytes, std::io::Error>(Bytes::from(
                            "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"status\":\"completed\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"hi there\",\"annotations\":[]}]}}\n\n"
                        ));
                        yield Ok::<Bytes, std::io::Error>(Bytes::from(
                            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"object\":\"response\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":3,\"output_tokens\":2,\"total_tokens\":5}}}\n\n"
                        ));
                    };
                    Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(Body::from_stream(stream))
                        .unwrap_or_else(|_| Response::new(Body::empty()))
                }
            }),
        ))
        .await?
    };
    let dir = tempfile::tempdir()?;
    let auth_path = dir.path().join("auth.json");
    std::fs::write(
        &auth_path,
        serde_json::json!({
            "access_token": "test-access-token",
            "refresh_token": "test-refresh-token",
            "account_id": "test-account",
            "expires_at": 4_102_444_800i64
        })
        .to_string(),
    )?;
    std::env::set_var("NEXGATE_TEST_CG_TOKEN", "gateway-secret-token");
    let gateway = gateway(chatgpt_config(
        &format!("http://{}/backend-api/codex", upstream.address),
        &auth_path.to_string_lossy(),
        "NEXGATE_TEST_CG_TOKEN",
    ))
    .await?;

    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/responses", gateway.address))
        .bearer_auth("gateway-secret-token")
        .json(&serde_json::json!({
            "model": "chatgpt/gpt-x",
            "input": [{
                "id": "0123456789abcdef0123456789abcdef_msg",
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "hi"}]
            }],
            "temperature": 0.5,
            "stream": false
        }))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.json::<serde_json::Value>().await?;
    assert_eq!(body["status"], "completed");
    assert_eq!(body["output"][0]["content"][0]["text"], "hi there");

    let headers = seen_headers
        .lock()
        .map(|value| value.clone())
        .unwrap_or_default();
    let header = |name: &str| {
        headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    assert_eq!(
        header("authorization").as_deref(),
        Some("Bearer test-access-token")
    );
    assert_eq!(header("accept").as_deref(), Some("text/event-stream"));
    assert_eq!(
        header("chatgpt-account-id").as_deref(),
        Some("test-account")
    );
    assert!(header("originator").is_some());
    assert!(header("user-agent").is_some());
    assert!(header("session_id").is_some());

    let sent = seen_body
        .lock()
        .map(|value| value.clone())
        .unwrap_or(serde_json::Value::Null);
    assert_eq!(sent["model"], "gpt-x");
    assert_eq!(sent["store"], false);
    assert_eq!(sent["stream"], true);
    assert!(sent["include"].as_array().is_some_and(|items| items
        .iter()
        .any(|item| item == "reasoning.encrypted_content")));
    assert!(sent["instructions"]
        .as_str()
        .unwrap_or_default()
        .starts_with("You are Codex"));
    assert!(sent.get("temperature").is_none());
    assert_eq!(
        sent["input"][0]["id"],
        "msg_0123456789abcdef0123456789abcdef"
    );
    Ok(())
}

#[tokio::test]
async fn chatgpt_responses_streams_events_to_the_client() -> Result<()> {
    let upstream = spawn(Router::new().route(
        "/backend-api/codex/responses",
        post(|| async {
            let stream = async_stream::stream! {
                yield Ok::<Bytes, std::io::Error>(Bytes::from(
                    "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"output\":[]}}\n\n"
                ));
            };
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(stream))
                .unwrap_or_else(|_| Response::new(Body::empty()))
        }),
    ))
    .await?;
    let dir = tempfile::tempdir()?;
    let auth_path = dir.path().join("auth.json");
    std::fs::write(
        &auth_path,
        serde_json::json!({
            "access_token": "test-access-token",
            "account_id": "test-account",
            "expires_at": 4_102_444_800i64
        })
        .to_string(),
    )?;
    std::env::set_var("NEXGATE_TEST_CGSTREAM_TOKEN", "gateway-secret-token");
    let gateway = gateway(chatgpt_config(
        &format!("http://{}/backend-api/codex", upstream.address),
        &auth_path.to_string_lossy(),
        "NEXGATE_TEST_CGSTREAM_TOKEN",
    ))
    .await?;
    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/responses", gateway.address))
        .bearer_auth("gateway-secret-token")
        .json(&serde_json::json!({
            "model": "chatgpt/gpt-x",
            "input": "hi",
            "stream": true
        }))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .starts_with("text/event-stream"));
    let text = response.text().await?;
    assert!(text.contains("response.completed"));
    Ok(())
}

#[tokio::test]
async fn chatgpt_refreshes_an_expired_token() -> Result<()> {
    let seen_auth = Arc::new(Mutex::new(serde_json::Value::Null));
    let token_server = {
        let seen_auth = Arc::clone(&seen_auth);
        spawn(Router::new().route(
            "/oauth/token",
            post(move |body: Bytes| {
                let seen_auth = Arc::clone(&seen_auth);
                async move {
                    let payload: serde_json::Value =
                        serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                    if let Ok(mut slot) = seen_auth.lock() {
                        *slot = payload;
                    }
                    axum::Json(serde_json::json!({
                        "access_token": "fresh-token",
                        "id_token": "fresh-id-token",
                        "expires_in": 3600
                    }))
                }
            }),
        ))
        .await?
    };
    let upstream_auth = Arc::new(Mutex::new(String::new()));
    let upstream = {
        let upstream_auth = Arc::clone(&upstream_auth);
        spawn(Router::new().route(
            "/backend-api/codex/responses",
            post(move |headers: HeaderMap| {
                let upstream_auth = Arc::clone(&upstream_auth);
                async move {
                    if let Ok(mut slot) = upstream_auth.lock() {
                        *slot = headers
                            .get("authorization")
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or_default()
                            .to_owned();
                    }
                    let stream = async_stream::stream! {
                        yield Ok::<Bytes, std::io::Error>(Bytes::from(
                            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"output\":[]}}\n\n"
                        ));
                    };
                    Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(Body::from_stream(stream))
                        .unwrap_or_else(|_| Response::new(Body::empty()))
                }
            }),
        ))
        .await?
    };
    let dir = tempfile::tempdir()?;
    let auth_path = dir.path().join("auth.json");
    std::fs::write(
        &auth_path,
        serde_json::json!({
            "access_token": "stale-token",
            "refresh_token": "refresh-me",
            "account_id": "test-account",
            "expires_at": 1i64
        })
        .to_string(),
    )?;
    std::env::set_var(
        "CHATGPT_OAUTH_TOKEN_URL",
        format!("http://{}/oauth/token", token_server.address),
    );
    std::env::set_var("NEXGATE_TEST_CGREFRESH_TOKEN", "gateway-secret-token");
    let gateway = gateway(chatgpt_config(
        &format!("http://{}/backend-api/codex", upstream.address),
        &auth_path.to_string_lossy(),
        "NEXGATE_TEST_CGREFRESH_TOKEN",
    ))
    .await?;
    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/responses", gateway.address))
        .bearer_auth("gateway-secret-token")
        .json(&serde_json::json!({"model": "chatgpt/gpt-x", "input": "hi"}))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let token_request = seen_auth
        .lock()
        .map(|value| value.clone())
        .unwrap_or(serde_json::Value::Null);
    assert_eq!(token_request["refresh_token"], "refresh-me");
    assert_eq!(token_request["grant_type"], "refresh_token");
    assert_eq!(token_request["scope"], "openid profile email");
    assert!(token_request["client_id"].as_str().is_some());
    assert_eq!(
        upstream_auth
            .lock()
            .map(|value| value.clone())
            .unwrap_or_default(),
        "Bearer fresh-token"
    );
    Ok(())
}

#[tokio::test]
async fn chatgpt_model_is_rejected_on_the_chat_endpoint() -> Result<()> {
    let upstream = spawn(Router::new().route(
        "/backend-api/codex/responses",
        post(|| async { StatusCode::OK }),
    ))
    .await?;
    let dir = tempfile::tempdir()?;
    let auth_path = dir.path().join("auth.json");
    std::fs::write(
        &auth_path,
        serde_json::json!({"access_token": "t", "account_id": "a", "expires_at": 4_102_444_800i64})
            .to_string(),
    )?;
    std::env::set_var("NEXGATE_TEST_CGCHAT_TOKEN", "gateway-secret-token");
    let gateway = gateway(chatgpt_config(
        &format!("http://{}/backend-api/codex", upstream.address),
        &auth_path.to_string_lossy(),
        "NEXGATE_TEST_CGCHAT_TOKEN",
    ))
    .await?;
    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", gateway.address))
        .bearer_auth("gateway-secret-token")
        .json(&serde_json::json!({
            "model": "chatgpt/gpt-x",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 8
        }))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    Ok(())
}

#[tokio::test]
async fn responses_endpoint_routes_complexity_router_models() -> Result<()> {
    let upstream = spawn(Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            axum::Json(serde_json::json!({
                "id": "chatcmpl-1",
                "model": "upstream-model",
                "choices": [{
                    "index": 0,
                    "finish_reason": "stop",
                    "message": {"role": "assistant", "content": "ok"}
                }],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
            }))
        }),
    ))
    .await?;
    std::env::set_var("NEXGATE_TEST_ROUTER_TOKEN", "gateway-secret-token");
    for name in [
        "NEXGATE_TEST_ROUTER_FIRST_KEY",
        "NEXGATE_TEST_ROUTER_SECOND_KEY",
        "NEXGATE_TEST_ROUTER_THIRD_KEY",
    ] {
        std::env::set_var(name, "provider-secret");
    }
    let gateway = gateway(router_config(
        upstream.address,
        upstream.address,
        upstream.address,
    ))
    .await?;
    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/responses", gateway.address))
        .bearer_auth("gateway-secret-token")
        .json(&serde_json::json!({"model": "router", "input": "hi"}))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await?;
    assert_eq!(body["model"], "router");
    Ok(())
}

fn router_config(first: SocketAddr, second: SocketAddr, third: SocketAddr) -> Config {
    let mut config = Config::default();
    config.server.token_env = "NEXGATE_TEST_ROUTER_TOKEN".into();
    for (name, address, key_env) in [
        ("first", first, "NEXGATE_TEST_ROUTER_FIRST_KEY"),
        ("second", second, "NEXGATE_TEST_ROUTER_SECOND_KEY"),
        ("third", third, "NEXGATE_TEST_ROUTER_THIRD_KEY"),
    ] {
        config.providers.insert(
            name.into(),
            Provider {
                protocol: Protocol::OpenAi,
                base_url: format!("http://{address}/v1"),
                api_key_env: key_env.into(),
                ..Provider::default()
            },
        );
        config.models.insert(
            name.into(),
            Model {
                targets: vec![format!("{name}/upstream-model")],
                ..Model::default()
            },
        );
    }
    let mut router = nexgate::config::ComplexityRouter::default();
    router
        .tiers
        .insert("SIMPLE".into(), vec!["first".into(), "second".into()]);
    router
        .tiers
        .insert("REASONING".into(), vec!["third".into()]);
    router.default_model = Some("second".into());
    config.models.insert(
        "router".into(),
        Model {
            targets: Vec::new(),
            complexity_router: Some(router),
            ..Model::default()
        },
    );
    config
}

#[tokio::test]
async fn complexity_router_falls_through_terminal_candidates() -> Result<()> {
    let first_calls = Arc::new(AtomicUsize::new(0));
    let second_calls = Arc::new(AtomicUsize::new(0));
    let first = {
        let calls = Arc::clone(&first_calls);
        spawn(Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let calls = Arc::clone(&calls);
                async move {
                    calls.fetch_add(1, Ordering::Relaxed);
                    StatusCode::GONE
                }
            }),
        ))
        .await?
    };
    let second = {
        let calls = Arc::clone(&second_calls);
        spawn(Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let calls = Arc::clone(&calls);
                async move {
                    calls.fetch_add(1, Ordering::Relaxed);
                    axum::Json(serde_json::json!({"id": "second-ok"}))
                }
            }),
        ))
        .await?
    };
    let third = spawn(Router::new().route(
        "/v1/chat/completions",
        post(|| async { axum::Json(serde_json::json!({"id": "third-ok"})) }),
    ))
    .await?;
    for name in [
        "NEXGATE_TEST_ROUTER_FIRST_KEY",
        "NEXGATE_TEST_ROUTER_SECOND_KEY",
        "NEXGATE_TEST_ROUTER_THIRD_KEY",
    ] {
        std::env::set_var(name, "provider-secret");
    }
    std::env::set_var("NEXGATE_TEST_ROUTER_TOKEN", "gateway-secret-token");
    let gateway = gateway(router_config(first.address, second.address, third.address)).await?;
    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", gateway.address))
        .bearer_auth("gateway-secret-token")
        .json(&serde_json::json!({
            "model": "router",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 8
        }))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await?;
    assert_eq!(body["id"], "second-ok");
    assert_eq!(first_calls.load(Ordering::Relaxed), 1);
    assert_eq!(second_calls.load(Ordering::Relaxed), 1);
    Ok(())
}

#[tokio::test]
async fn complexity_router_picks_tier_from_scored_ask() -> Result<()> {
    let first = spawn(Router::new().route(
        "/v1/chat/completions",
        post(|| async { axum::Json(serde_json::json!({"id": "first-ok"})) }),
    ))
    .await?;
    let second = spawn(Router::new().route(
        "/v1/chat/completions",
        post(|| async { axum::Json(serde_json::json!({"id": "second-ok"})) }),
    ))
    .await?;
    let third_calls = Arc::new(AtomicUsize::new(0));
    let third = {
        let calls = Arc::clone(&third_calls);
        spawn(Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let calls = Arc::clone(&calls);
                async move {
                    calls.fetch_add(1, Ordering::Relaxed);
                    axum::Json(serde_json::json!({"id": "third-ok"}))
                }
            }),
        ))
        .await?
    };
    for name in [
        "NEXGATE_TEST_ROUTER_FIRST_KEY",
        "NEXGATE_TEST_ROUTER_SECOND_KEY",
        "NEXGATE_TEST_ROUTER_THIRD_KEY",
    ] {
        std::env::set_var(name, "provider-secret");
    }
    std::env::set_var("NEXGATE_TEST_ROUTER_TOKEN", "gateway-secret-token");
    let gateway = gateway(router_config(first.address, second.address, third.address)).await?;
    let response = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", gateway.address))
        .bearer_auth("gateway-secret-token")
        .json(&serde_json::json!({
            "model": "router",
            "messages": [{"role": "user", "content":
                "Think through the database schema design and step by step explain your reasoning about the async refactor"}],
            "max_tokens": 8
        }))
        .send()
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = response.json().await?;
    assert_eq!(body["id"], "third-ok");
    assert_eq!(third_calls.load(Ordering::Relaxed), 1);
    Ok(())
}
