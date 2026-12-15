//! Streaming article narration over WebSocket (`GET /api/tts/ws`).
//!
//! The client sends one `{"type":"start","input":...}` message per playback;
//! the server checks the per-IP quota once, splits the article into ~600-char
//! chunks, reuses the Redis MP3 cache from `handlers::tts`, and pushes Edge
//! TTS audio frames to the browser as soon as they arrive instead of making
//! the frontend poll one HTTP request per paragraph.

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::response::Response;
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

use crate::error::AppError;
use crate::handlers::tts::{
    CACHE_TTL_SECONDS, MAX_CACHE_BYTES, PreparedTts, SYNTHESIS_TIMEOUT, TtsRequest, cache_key,
    validate,
};
use crate::middleware::client_ip::ClientIp;
use crate::services::edge_tts::{self, EdgeTtsError};
use crate::services::rate_limit;
use crate::state::SharedState;

/// Target characters per upstream/cache chunk: small enough to start playback
/// quickly, large enough to keep Redis keys and Edge TTS connections modest.
const WS_CHUNK_CHARS: usize = 600;
/// Upstream SSML hard limit (`split_text` splits above this byte count).
const MAX_UPSTREAM_BYTES: usize = 4096;
/// A client must send `start` within this window after upgrading.
const START_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum ClientMessage {
    Start {
        #[serde(flatten)]
        request: TtsRequest,
    },
    /// Jump to the 0-based chunk index and resume streaming from there.
    Seek {
        index: usize,
    },
    Stop,
    Ping,
}

enum Outbound {
    Audio(Bytes),
    Control(serde_json::Value),
    Done,
    Failed(AppError),
}

pub async fn text_to_speech_ws(
    State(state): State<SharedState>,
    ClientIp(ip): ClientIp,
    ws: WebSocketUpgrade,
) -> Response {
    // 100k characters of JSON is well under 1 MiB; cap frames so a client
    // cannot force a huge allocation before `start` is parsed.
    ws.max_message_size(2 * 1024 * 1024)
        .max_frame_size(2 * 1024 * 1024)
        .on_upgrade(move |socket| handle_socket(socket, state, ip))
}

async fn handle_socket(socket: WebSocket, state: SharedState, ip: String) {
    let (mut ws_tx, mut ws_rx) = socket.split();

    let request = loop {
        let next = timeout(START_TIMEOUT, ws_rx.next()).await;
        let message = match next {
            Ok(Some(Ok(message))) => message,
            _ => return,
        };
        match message {
            Message::Text(text) => match serde_json::from_str::<ClientMessage>(&text) {
                Ok(ClientMessage::Start { request }) => break request,
                Ok(ClientMessage::Ping) => {
                    if send_json(&mut ws_tx, &json!({"type": "pong"}))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                Ok(ClientMessage::Stop) => return,
                Ok(ClientMessage::Seek { .. }) | Err(_) => {
                    let _ = send_error(&mut ws_tx, &AppError::BadRequest("Invalid message")).await;
                    return;
                }
            },
            Message::Ping(payload) => {
                if ws_tx.send(Message::Pong(payload)).await.is_err() {
                    return;
                }
            }
            Message::Close(_) => return,
            Message::Binary(_) | Message::Pong(_) => {}
        }
    };

    let prepared = match validate(request, &state.cfg.tts) {
        Ok(prepared) => prepared,
        Err(err) => {
            let _ = send_error(&mut ws_tx, &err).await;
            return;
        }
    };

    let allowed = match rate_limit::check_tts(
        &state.redis,
        &ip,
        state.cfg.tts.rate_limit_per_minute,
        state.cfg.tts.rate_limit_window_seconds,
    )
    .await
    {
        Ok(allowed) => allowed,
        Err(err) => {
            let _ = send_error(
                &mut ws_tx,
                &AppError::internal_msg("Failed to check rate limit", err),
            )
            .await;
            return;
        }
    };
    if !allowed {
        let _ = send_error(
            &mut ws_tx,
            &AppError::TooManyRequests("Too many requests, please try again later"),
        )
        .await;
        return;
    }

    let chunks = split_ws_chunks(&prepared.input);
    let chunk_chars: Vec<usize> = chunks.iter().map(|c| c.chars().count()).collect();
    let total_chars = chunk_chars.iter().sum::<usize>();
    let total_chunks = chunks.len();

    if send_json(
        &mut ws_tx,
        &json!({
            "type": "started",
            "total_chunks": total_chunks,
            "total_chars": total_chars,
            "chunk_chars": chunk_chars,
        }),
    )
    .await
    .is_err()
    {
        return;
    }

    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let (stop_tx, mut stop_rx) = watch::channel(false);
    // Stores `chunk_index + 1` so 0 means "no pending seek"; the latest seek
    // always supersedes earlier ones, including one in-flight upstream chunk.
    let seek_target = Arc::new(AtomicUsize::new(0));
    // Bumped on every seek so a stalled upstream connect/read can be aborted
    // immediately instead of waiting for the next audio frame from Microsoft.
    let (seek_cancel_tx, seek_cancel_rx) = watch::channel(());
    let synth_state = state.clone();
    let synth_seek = seek_target.clone();
    let synth_task = tokio::spawn(async move {
        let outcome = stream_article(
            &synth_state,
            prepared,
            chunks,
            &event_tx,
            &mut stop_rx,
            synth_seek,
            seek_cancel_rx,
        )
        .await;
        let event = match outcome {
            Ok(()) => Outbound::Done,
            Err(err) => Outbound::Failed(err),
        };
        let _ = event_tx.send(event);
    });

    loop {
        tokio::select! {
            event = event_rx.recv() => {
                match event {
                    Some(Outbound::Audio(bytes)) => {
                        if ws_tx.send(Message::Binary(bytes)).await.is_err() {
                            break;
                        }
                        // Large cached chunks can fill the socket buffer without yielding;
                        // let the runtime poll ws_rx so seek/stop frames are not starved.
                        tokio::task::yield_now().await;
                    }
                    Some(Outbound::Control(value)) => {
                        if send_json(&mut ws_tx, &value).await.is_err() {
                            break;
                        }
                    }
                    Some(Outbound::Done) => {
                        let _ = send_json(&mut ws_tx, &json!({"type": "done"})).await;
                        break;
                    }
                    Some(Outbound::Failed(err)) => {
                        let _ = send_error(&mut ws_tx, &err).await;
                        break;
                    }
                    None => break,
                }
            }
            message = ws_rx.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        match serde_json::from_str::<ClientMessage>(&text) {
                            Ok(ClientMessage::Stop) | Err(_) => {
                                let _ = stop_tx.send(true);
                                break;
                            }
                            Ok(ClientMessage::Ping) => {
                                if send_json(&mut ws_tx, &json!({"type": "pong"})).await.is_err() {
                                    break;
                                }
                            }
                            Ok(ClientMessage::Seek { index }) => {
                                if total_chunks > 0 {
                                    let target = index.min(total_chunks - 1).saturating_add(1);
                                    seek_target.store(target, Ordering::SeqCst);
                                    let _ = seek_cancel_tx.send(());
                                }
                            }
                            Ok(ClientMessage::Start { .. }) => {}
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if ws_tx.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                        let _ = stop_tx.send(true);
                        break;
                    }
                    Some(Ok(Message::Binary(_) | Message::Pong(_))) => {}
                }
            }
        }
    }

    synth_task.abort();
    let _ = ws_tx.send(Message::Close(None)).await;
}

/// Brief pause after aborting an upstream stream mid-chunk so an immediate
/// reconnect for the seek target does not trip Edge TTS connection throttling.
const SEEK_RECONNECT_DELAY: std::time::Duration = std::time::Duration::from_millis(300);

async fn stream_article(
    state: &SharedState,
    prepared: PreparedTts,
    chunks: Vec<String>,
    event_tx: &mpsc::UnboundedSender<Outbound>,
    stop_rx: &mut watch::Receiver<bool>,
    seek_target: Arc<AtomicUsize>,
    mut seek_cancel_rx: watch::Receiver<()>,
) -> Result<(), AppError> {
    let endpoint = (!state.cfg.tts.endpoint.is_empty()).then_some(state.cfg.tts.endpoint.as_str());
    let total_chunks = chunks.len();
    let mut next_index = 0;
    let mut cancelled_mid_stream = false;

    while next_index < total_chunks {
        if *stop_rx.borrow() || event_tx.is_closed() {
            return Ok(());
        }

        let pending_seek = seek_target.swap(0, Ordering::SeqCst);
        // Mark any consumed seek as seen on the base receiver before cloning it
        // for the next chunk; Receiver::clone() otherwise copies unseen versions.
        seek_cancel_rx.borrow_and_update();
        if pending_seek > 0 {
            next_index = (pending_seek - 1).min(total_chunks - 1);
            if event_tx
                .send(Outbound::Control(json!({
                    "type": "seeked",
                    "index": next_index,
                })))
                .is_err()
            {
                return Ok(());
            }
            if cancelled_mid_stream {
                cancelled_mid_stream = false;
                tokio::select! {
                    _ = tokio::time::sleep(SEEK_RECONNECT_DELAY) => {}
                    _ = stop_rx.changed() => return Ok(()),
                }
            }
        }

        let index = next_index;
        next_index += 1;
        let chunk = PreparedTts {
            input: chunks[index].clone(),
            voice: prepared.voice.clone(),
            rate: prepared.rate.clone(),
        };

        if event_tx
            .send(Outbound::Control(json!({
                "type": "chunk_start",
                "index": index,
                "chars": chunk.input.chars().count(),
            })))
            .is_err()
        {
            return Ok(());
        }

        let key = cache_key(&chunk);
        let mut redis = state.redis.clone();
        let mut cached_audio = None;
        match redis::cmd("GET")
            .arg(&key)
            .query_async::<Option<Vec<u8>>>(&mut redis)
            .await
        {
            Ok(Some(audio)) if !audio.is_empty() => {
                cached_audio = Some(audio);
            }
            Ok(_) => {}
            Err(err) => tracing::warn!(error = %err, "failed to read TTS cache"),
        }

        if let Some(audio) = cached_audio {
            if event_tx.send(Outbound::Audio(Bytes::from(audio))).is_err() {
                return Ok(());
            }
        } else {
            // Fresh receiver for this chunk: any newer seek interrupts connect/read.
            let mut chunk_cancel = seek_cancel_rx.clone();
            let synthesis = timeout(
                SYNTHESIS_TIMEOUT,
                edge_tts::synthesize_chunk_streaming(
                    endpoint,
                    &chunk.input,
                    &chunk.voice,
                    &chunk.rate,
                    Some(&mut chunk_cancel),
                    &mut |frame| {
                        if *stop_rx.borrow() || seek_target.load(Ordering::SeqCst) != 0 {
                            return false;
                        }
                        event_tx.send(Outbound::Audio(frame)).is_ok()
                    },
                ),
            )
            .await;

            let audio = match synthesis {
                Ok(Ok(audio)) => audio,
                // A seek arrived while the chunk was streaming: partial audio is
                // neither sent further nor cached; jump straight to the target.
                Ok(Err(EdgeTtsError::Cancelled)) if seek_target.load(Ordering::SeqCst) != 0 => {
                    cancelled_mid_stream = true;
                    continue;
                }
                Ok(Err(err)) => {
                    return Err(AppError::internal_msg("Failed to synthesize speech", err));
                }
                Err(_) => {
                    return Err(AppError::internal_msg(
                        "Failed to synthesize speech",
                        anyhow::anyhow!("synthesis timed out"),
                    ));
                }
            };

            if *stop_rx.borrow() || event_tx.is_closed() {
                return Ok(());
            }
            if audio.len() <= MAX_CACHE_BYTES
                && let Err(err) = redis::cmd("SET")
                    .arg(&key)
                    .arg(&audio)
                    .arg("EX")
                    .arg(CACHE_TTL_SECONDS)
                    .query_async::<()>(&mut redis)
                    .await
            {
                tracing::warn!(error = %err, "failed to write TTS cache");
            }
        }

        if event_tx
            .send(Outbound::Control(
                json!({"type": "chunk_done", "index": index}),
            ))
            .is_err()
        {
            return Ok(());
        }
    }
    Ok(())
}

/// Pack sentences/paragraphs into ~[`WS_CHUNK_CHARS`] chunks, then enforce the
/// upstream 4096-byte SSML limit via [`edge_tts::split_text`].
pub(crate) fn split_ws_chunks(text: &str) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    for segment in text.split_inclusive(['\n', '。', '！', '？', '；', '!', '?', ';']) {
        if current.chars().count() + segment.chars().count() > WS_CHUNK_CHARS
            && !current.trim().is_empty()
        {
            let chunk = std::mem::take(&mut current);
            chunks.push(chunk.trim().to_string());
        }
        current.push_str(segment);
    }
    if !current.trim().is_empty() {
        chunks.push(current.trim().to_string());
    }

    chunks
        .into_iter()
        .flat_map(|chunk| {
            if chunk.len() > MAX_UPSTREAM_BYTES {
                edge_tts::split_text(&chunk)
            } else {
                vec![chunk]
            }
        })
        .filter(|chunk| !chunk.is_empty())
        .collect()
}

async fn send_json(
    ws_tx: &mut futures::stream::SplitSink<WebSocket, Message>,
    value: &serde_json::Value,
) -> Result<(), axum::Error> {
    ws_tx.send(Message::Text(value.to_string().into())).await
}

async fn send_error(
    ws_tx: &mut futures::stream::SplitSink<WebSocket, Message>,
    err: &AppError,
) -> Result<(), axum::Error> {
    let status = err.status();
    if status == StatusCode::INTERNAL_SERVER_ERROR {
        tracing::error!(error = %err, "TTS WebSocket failed");
    }
    send_json(
        ws_tx,
        &json!({
            "type": "error",
            "status": status.as_u16(),
            "message": err.to_string(),
        }),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_message_parses_flattened_request() {
        let msg: ClientMessage =
            serde_json::from_str(r#"{"type":"start","input":"你好","speed":1.25}"#).unwrap();
        match msg {
            ClientMessage::Start { request } => {
                assert_eq!(request.input, "你好");
                assert!(request.voice.is_empty());
                assert_eq!(request.speed, Some(1.25));
            }
            _ => panic!("expected start"),
        }
    }

    #[test]
    fn seek_message_parses_index() {
        let msg: ClientMessage = serde_json::from_str(r#"{"type":"seek","index":3}"#).unwrap();
        assert!(matches!(msg, ClientMessage::Seek { index: 3 }));
    }

    #[test]
    fn chunks_split_on_sentences_and_cap_upstream_bytes() {
        let short = "第一句。第二句！\n第三句？";
        assert_eq!(split_ws_chunks(short), vec![short]);

        let long_sentence = "中".repeat(3000);
        let chunks = split_ws_chunks(&long_sentence);
        assert_eq!(chunks.len(), 3);
        assert!(chunks.iter().all(|c| c.len() <= MAX_UPSTREAM_BYTES));
        assert_eq!(chunks.concat(), long_sentence);
    }
}
