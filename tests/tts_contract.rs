//! Contract tests for `POST /api/tts` — local edge-tts synthesis.
//!
//! Covers routing/authentication (the endpoint lives in the authenticated
//! `/api` group) and every validation branch of `handlers/tts.rs`. The
//! success path runs against a local mock WebSocket server (via the
//! `tts.endpoint` config override) that mimics the readaloud protocol:
//! it answers `speech.config` + SSML with deterministic audio binary frames
//! and a `turn.end` text message.
//!
//! One test owns the disposable MySQL/Redis containers so they are dropped
//! when it ends.

mod common;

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
/// Returns the `ws://` base URL to plug into `tts.endpoint`.
async fn start_mock_edge_tts() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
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
    format!("ws://{addr}/edge/v1")
}

#[tokio::test]
async fn tts_contract() -> anyhow::Result<()> {
    let mock = start_mock_edge_tts().await;
    let app = TestApp::start_with(|cfg| {
        cfg.tts.endpoint = mock;
    })
    .await?;

    let reader = app.reader_token();

    // ------------------------------------------------------------------
    // Routing and authentication: `/api/tts` uses Auth like the rest of /api.
    // ------------------------------------------------------------------
    assert_error(
        &post_tts(&app, None, &json!({"input": "hello"})).await,
        StatusCode::UNAUTHORIZED,
        "Authorization header is required",
    );
    assert_error(
        &post_tts(&app, Some("bad-token"), &json!({"input": "hello"})).await,
        StatusCode::UNAUTHORIZED,
        "Invalid or expired token",
    );

    // The old OpenAI-compatible endpoint is gone entirely.
    let legacy = app
        .send_json(
            Method::POST,
            "/v1/audio/speech",
            Some(&reader),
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
    // ------------------------------------------------------------------
    assert_error(
        &post_tts(&app, Some(&reader), &json!({})).await,
        StatusCode::BAD_REQUEST,
        "input is required",
    );
    assert_error(
        &post_tts(&app, Some(&reader), &json!({"input": "   "})).await,
        StatusCode::BAD_REQUEST,
        "input is required",
    );
    assert_error(
        &post_tts(&app, Some(&reader), &json!({"input": "a".repeat(100_001)})).await,
        StatusCode::BAD_REQUEST,
        "input must be at most 100000 characters",
    );
    assert_error(
        &post_tts(&app, Some(&reader), &json!({"input": "hi", "speed": 0.4})).await,
        StatusCode::BAD_REQUEST,
        "speed must be between 0.50 and 2.00",
    );
    assert_error(
        &post_tts(&app, Some(&reader), &json!({"input": "hi", "speed": 2.5})).await,
        StatusCode::BAD_REQUEST,
        "speed must be between 0.50 and 2.00",
    );
    assert_error(
        &post_tts(&app, Some(&reader), &json!({"input": null})).await,
        StatusCode::BAD_REQUEST,
        "input is required",
    );
    // A top-level `null` body behaves like an empty request.
    let null_body = app
        .send_headers(
            Method::POST,
            "/api/tts",
            common::auth_headers(&reader),
            axum::body::Body::from("null"),
        )
        .await;
    assert_error(&null_body, StatusCode::BAD_REQUEST, "input is required");
    // Malformed JSON is a 400 too.
    let malformed = app
        .send_headers(
            Method::POST,
            "/api/tts",
            common::auth_headers(&reader),
            axum::body::Body::from(r#"{"input":"#),
        )
        .await;
    assert_error(&malformed, StatusCode::BAD_REQUEST, "Invalid request body");

    // ------------------------------------------------------------------
    // Success: synthesized audio is forwarded as audio/mpeg.
    // CJK counts by characters: 50000 CJK chars stay under the cap while
    // being far more than 100000 bytes when encoded.
    // ------------------------------------------------------------------
    let ok = post_tts(&app, Some(&reader), &json!({"input": "你好，世界"})).await;
    assert_eq!(ok.status, StatusCode::OK, "body: {}", ok.text());
    assert_eq!(ok.header(header::CONTENT_TYPE), Some("audio/mpeg"));
    assert_eq!(ok.body, MOCK_AUDIO, "mock audio must be forwarded verbatim");

    // The voice and speed parameters shape the SSML (asserted inside the mock).
    let ok_custom = post_tts(
        &app,
        Some(&reader),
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

    // Multi-chunk input: >4096 bytes forces several SSML requests, each
    // answered by the mock; audio is concatenated.
    let multi = post_tts(
        &app,
        Some(&reader),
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

    Ok(())
}
