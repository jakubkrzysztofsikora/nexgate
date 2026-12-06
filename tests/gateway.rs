use anyhow::{Context, Result};
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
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
    let first = client.post(&url).json(&request_body()).send().await?;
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
    let second = client.post(&url).json(&request_body()).send().await?;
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
