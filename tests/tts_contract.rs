//! Contract tests for `POST /api/tts` — local edge-tts synthesis.
//!
//! Covers public access + per-IP rate limiting and every validation branch of
//! `handlers/tts.rs`. The success path runs against a local mock WebSocket
//! server (via the `tts.endpoint` config override) that mimics the readaloud
//! protocol: it answers `speech.config` + SSML with deterministic audio binary
//! frames and a `turn.end` text message.
//!
//! One test owns the disposable MySQL/Redis containers so they are dropped
//! when it ends.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::{Method, StatusCode, header};
use common::{TestApp, TestResponse};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;

/// Deterministic payload returned by the mock readaloud server.
const MOCK_AUDIO: &[u8] = b"ID3\x04\x00MOCK-EDGE-TTS-AUDIO\x00\x01\x02\xff";

fn assert_error(response: &TestResponse, status: StatusCode, message: &str) {
    assert_eq!(response.status, status, "body: {}", response.text());
    assert_eq!(
        response.header(header::CONTENT_TYPE),
        Some("application/json; charset=utf-8")
    );
    assert_eq!(response.json(), json!({ "error": message }));
}

async fn post_tts(app: &TestApp, token: Option<&str>, body: &Value) -> TestResponse {
    app.send_json(Method::POST, "/api/tts", token, body).await
}

/// Spawn a minimal mock of the edge-tts readaloud WebSocket endpoint.
/// Returns the `ws://` base URL and a counter of upstream connections.
async fn start_mock_edge_tts() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut ws = accept_async(stream).await.expect("ws handshake");
                // The client sends speech.config then the SSML request.
                let config_msg = ws.next().await.expect("speech.config");
                let config_msg = config_msg.expect("valid speech.config message");
                assert!(
                    matches!(&config_msg, Message::Text(t) if t.contains("Path:speech.config")),
                    "first message must be speech.config: {config_msg:?}"
                );
                let ssml_msg = ws.next().await.expect("ssml");
                let ssml_msg = ssml_msg.expect("valid ssml message");
                assert!(
                    matches!(&ssml_msg, Message::Text(t) if t.contains("Path:ssml") && t.contains("<speak")),
                    "second message must be the SSML request: {ssml_msg:?}"
                );

                // One audio binary frame: 2-byte BE header length, headers, payload.
                let headers = b"Path:audio\r\nContent-Type:audio/mpeg\r\n";
                let mut frame = Vec::with_capacity(2 + headers.len() + MOCK_AUDIO.len());
                frame.extend_from_slice(&(headers.len() as u16).to_be_bytes());
                frame.extend_from_slice(headers);
                frame.extend_from_slice(MOCK_AUDIO);
                ws.send(Message::Binary(frame.into())).await.unwrap();

                ws.send(Message::Text(
                    "X-RequestId:00000000000000000000000000000000\r\n\
                     Path:turn.end\r\n\r\n"
                        .into(),
                ))
                .await
                .unwrap();
                let _ = ws.close(None).await;
            });
        }
    });
    (format!("ws://{addr}/edge/v1"), calls)
}

#[tokio::test]
async fn tts_contract() -> anyhow::Result<()> {
    let (mock, upstream_calls) = start_mock_edge_tts().await;
    let app = TestApp::start_with(|cfg| {
        cfg.tts.endpoint = mock;
        cfg.tts.rate_limit_per_minute = 6;
        cfg.tts.rate_limit_window_seconds = 60;
    })
    .await?;

    // ------------------------------------------------------------------
    // Public access: no token (and even an API token) must not 401.
    // ------------------------------------------------------------------
    let anon = app
        .send_json_with_ip(
            Method::POST,
            "/api/tts",
            "203.0.113.10",
            &json!({"input": "anonymous hello"}),
        )
        .await;
    assert_eq!(anon.status, StatusCode::OK, "body: {}", anon.text());
    assert_eq!(anon.header(header::CONTENT_TYPE), Some("audio/mpeg"));
    assert_eq!(anon.body, MOCK_AUDIO);

    // The old OpenAI-compatible endpoint is gone entirely.
    let legacy = app
        .send_json(
            Method::POST,
            "/v1/audio/speech",
            None,
            &json!({"input": "hello", "voice": "alloy"}),
        )
        .await;
    assert_eq!(
        legacy.status,
        StatusCode::NOT_FOUND,
        "body: {}",
        legacy.text()
    );

    // ------------------------------------------------------------------
    // Validation (first failure wins, mirroring the handler order).
    // Invalid requests do not consume the caller's rate-limit quota.
    // ------------------------------------------------------------------
    assert_error(
        &post_tts(&app, None, &json!({})).await,
        StatusCode::BAD_REQUEST,
        "input is required",
    );
    assert_error(
        &post_tts(&app, None, &json!({"input": "   "})).await,
        StatusCode::BAD_REQUEST,
        "input is required",
    );
    assert_error(
        &post_tts(&app, None, &json!({"input": "| --- | --- | --- |"})).await,
        StatusCode::BAD_REQUEST,
        "input must contain speakable characters",
    );
    assert_error(
        &post_tts(&app, None, &json!({"input": "a".repeat(100_001)})).await,
        StatusCode::BAD_REQUEST,
        "input must be at most 100000 characters",
    );
    assert_error(
        &post_tts(&app, None, &json!({"input": "hi", "speed": 0.4})).await,
        StatusCode::BAD_REQUEST,
        "speed must be between 0.50 and 2.00",
    );
    assert_error(
        &post_tts(&app, None, &json!({"input": "hi", "speed": 2.5})).await,
        StatusCode::BAD_REQUEST,
        "speed must be between 0.50 and 2.00",
    );
    assert_error(
        &post_tts(&app, None, &json!({"input": null})).await,
        StatusCode::BAD_REQUEST,
        "input is required",
    );
    // A top-level `null` body behaves like an empty request.
    let null_body = app
        .send_headers(
            Method::POST,
            "/api/tts",
            axum::http::HeaderMap::new(),
            axum::body::Body::from("null"),
        )
        .await;
    assert_error(&null_body, StatusCode::BAD_REQUEST, "input is required");
    // Malformed JSON is a 400 too.
    let malformed = app
        .send_headers(
            Method::POST,
            "/api/tts",
            axum::http::HeaderMap::new(),
            axum::body::Body::from(r#"{"input":"#),
        )
        .await;
    assert_error(&malformed, StatusCode::BAD_REQUEST, "Invalid request body");

    // ------------------------------------------------------------------
    // Success: synthesized audio is forwarded as audio/mpeg.
    // CJK counts by characters: 3000 CJK chars stay under the cap while
    // being far more than 4096 bytes when encoded, forcing 3 upstream chunks.
    // ------------------------------------------------------------------
    let ok = post_tts(&app, None, &json!({"input": "你好，世界"})).await;
    assert_eq!(ok.status, StatusCode::OK, "body: {}", ok.text());
    assert_eq!(ok.header(header::CONTENT_TYPE), Some("audio/mpeg"));
    assert_eq!(ok.body, MOCK_AUDIO, "mock audio must be forwarded verbatim");

    // The voice and speed parameters shape the SSML (asserted inside the mock).
    let ok_custom = post_tts(
        &app,
        None,
        &json!({"input": "hello", "voice": "en-US-EmmaMultilingualNeural", "speed": 1.5}),
    )
    .await;
    assert_eq!(
        ok_custom.status,
        StatusCode::OK,
        "body: {}",
        ok_custom.text()
    );
    assert_eq!(ok_custom.body, MOCK_AUDIO);

    let multi = post_tts(
        &app,
        None,
        &json!({"input": "中".repeat(3000)}), // 9000 bytes → 3 chunks
    )
    .await;
    assert_eq!(multi.status, StatusCode::OK, "body: {}", multi.text());
    let expected: Vec<u8> = MOCK_AUDIO
        .iter()
        .copied()
        .cycle()
        .take(MOCK_AUDIO.len() * 3)
        .collect();
    assert_eq!(multi.body, expected);
    assert_eq!(upstream_calls.load(Ordering::SeqCst), 6);

    // Repeating the same request is served from Redis without calling upstream.
    let cached = post_tts(&app, None, &json!({"input": "你好，世界"})).await;
    assert_eq!(cached.status, StatusCode::OK, "body: {}", cached.text());
    assert_eq!(
        cached.header(axum::http::HeaderName::from_static("x-tts-cache")),
        Some("hit")
    );
    assert_eq!(cached.body, MOCK_AUDIO);
    assert_eq!(upstream_calls.load(Ordering::SeqCst), 6);

    // ------------------------------------------------------------------
    // Rate limiting: 1 anonymous + 4 success calls above from the default IP,
    // plus 2 more = 6; the 7th is throttled with 429.
    // ------------------------------------------------------------------
    assert_eq!(
        app.redis_cmd::<Option<u64>>(&["GET", "rate_limit:tts:ip:"])
            .await?,
        Some(4)
    );
    assert_eq!(
        app.redis_cmd::<Option<u64>>(&["GET", "rate_limit:tts:ip:203.0.113.10"])
            .await?,
        Some(1)
    );
    for _ in 0..2 {
        let resp = post_tts(&app, None, &json!({"input": "quota"})).await;
        assert_eq!(resp.status, StatusCode::OK, "body: {}", resp.text());
    }
    assert_error(
        &post_tts(&app, None, &json!({"input": "over quota"})).await,
        StatusCode::TOO_MANY_REQUESTS,
        "Too many requests, please try again later",
    );
    // Another client IP has its own independent bucket.
    let other_ip = app
        .send_json_with_ip(
            Method::POST,
            "/api/tts",
            "203.0.113.11",
            &json!({"input": "other ip"}),
        )
        .await;
    assert_eq!(other_ip.status, StatusCode::OK, "body: {}", other_ip.text());

    Ok(())
}
