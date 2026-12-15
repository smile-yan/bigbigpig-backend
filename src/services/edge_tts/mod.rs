//! Client for Microsoft Edge's online text-to-speech service ("edge-tts").
//!
//! A from-scratch Rust port of the wire protocol implemented by
//! `rany2/edge-tts` (`communicate.py` / `protocol.py` / `text.py`): one
//! WebSocket connection to the consumer `readaloud` endpoint per ≤4096-byte
//! text chunk, a `speech.config` command followed by an SSML request, then
//! audio binary frames until `turn.end`. Long input is split at sentence
//! boundaries by [`split_text`] and the per-chunk MP3 streams are
//! concatenated (frame-aligned CBR MP3, so byte-level concat is safe).

pub mod drm;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use rand::RngExt;
use thiserror::Error;
use tokio::sync::watch;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{connect_async, tungstenite};

use drm::generate_sec_ms_gec;

const BASE_URL: &str = "speech.platform.bing.com/consumer/speech/synthesize/readaloud";
const CHROMIUM_FULL_VERSION: &str = "143.0.3650.75";
const CHROMIUM_MAJOR_VERSION: &str = "143";
const OUTPUT_FORMAT: &str = "audio-24khz-48kbitrate-mono-mp3";
/// Max bytes per SSML request, mirroring `split_text_by_byte_length(..., 4096)`.
const MAX_CHUNK_BYTES: usize = 4096;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const RECEIVE_TIMEOUT: Duration = Duration::from_secs(60);
/// A chunk that fails before any audio arrives is retried with a short backoff;
/// the service occasionally drops or stalls fresh connections (rate limiting).
const MAX_ATTEMPTS: usize = 3;
const RETRY_BACKOFF: Duration = Duration::from_millis(400);

#[derive(Debug, Error)]
pub enum EdgeTtsError {
    #[error("failed to connect to TTS service")]
    Connect(#[source] tungstenite::Error),
    #[error("TTS service closed the connection before sending audio")]
    ClosedBeforeAudio,
    #[error("TTS service closed the connection mid-audio")]
    IncompleteAudio,
    #[error("TTS service finished without sending audio")]
    NoAudioReceived,
    #[error("unexpected response from TTS service")]
    UnexpectedResponse(&'static str),
    #[error("TTS request timed out")]
    TimedOut,
    #[error("TTS synthesis cancelled by downstream")]
    Cancelled,
}

fn user_agent() -> String {
    format!(
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) \
         Chrome/{CHROMIUM_MAJOR_VERSION}.0.0.0 Safari/537.36 Edg/{CHROMIUM_MAJOR_VERSION}.0.0.0"
    )
}

fn now_unix() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn connect_id() -> String {
    hex::encode(rand::rng().random::<[u8; 16]>())
}

fn muid() -> String {
    hex::encode_upper(rand::rng().random::<[u8; 16]>())
}

/// JavaScript-style date string the protocol expects in message headers.
fn date_to_string() -> String {
    chrono::Utc::now()
        .format("%a %b %d %Y %H:%M:%S GMT+0000 (Coordinated Universal Time)")
        .to_string()
}

fn wss_url(endpoint: Option<&str>) -> String {
    // `endpoint` is a test/self-host override ("wss://…/edge/v1" or "ws://…");
    // production always talks to Microsoft's consumer endpoint.
    let base = endpoint
        .map(str::to_string)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| format!("wss://{BASE_URL}/edge/v1"));
    format!(
        "{base}?TrustedClientToken={}&ConnectionId={}\
         &Sec-MS-GEC={}&Sec-MS-GEC-Version=2-{CHROMIUM_FULL_VERSION}",
        drm::TRUSTED_CLIENT_TOKEN,
        connect_id(),
        generate_sec_ms_gec(now_unix()),
    )
}

fn speech_config_message() -> String {
    format!(
        "X-Timestamp:{}\r\n\
         Content-Type:application/json; charset=utf-8\r\n\
         Path:speech.config\r\n\r\n\
         {{\"context\":{{\"synthesis\":{{\"audio\":{{\"metadataoptions\":{{\
         \"sentenceBoundaryEnabled\":\"true\",\"wordBoundaryEnabled\":\"false\"\
         }},\
         \"outputFormat\":\"{OUTPUT_FORMAT}\"}}}}}}}}\r\n",
        date_to_string(),
    )
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn ssml_message(text_escaped: &str, voice: &str, rate: &str) -> String {
    let ssml = format!(
        "<speak version='1.0' xmlns='http://www.w3.org/2001/10/synthesis' xml:lang='en-US'>\
         <voice name='{voice}'>\
         <prosody pitch='+0Hz' rate='{rate}' volume='+0%'>\
         {text_escaped}\
         </prosody>\
         </voice>\
         </speak>"
    );
    // The trailing "Z" after the timestamp is not a typo — the reference
    // client keeps it to match Microsoft Edge's behavior.
    format!(
        "X-RequestId:{}\r\n\
         Content-Type:application/ssml+xml\r\n\
         X-Timestamp:{}Z\r\n\
         Path:ssml\r\n\r\n\
         {ssml}",
        connect_id(),
        date_to_string(),
    )
}

/// The service rejects a few control-character ranges (vertical tab from
/// OCR-ed PDFs being the common one); mirror `remove_incompatible_characters`.
pub fn remove_incompatible_characters(text: &str) -> String {
    text.chars()
        .map(|c| {
            let code = c as u32;
            if code <= 8 || (11..=12).contains(&code) || (14..=31).contains(&code) {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// Split text into chunks of at most [`MAX_CHUNK_BYTES`] UTF-8 bytes, split at
/// the last newline/space inside the limit, never inside a multi-byte
/// character or an XML entity. Port of `split_text_by_byte_length`.
pub fn split_text(text: &str) -> Vec<String> {
    let mut text = text.as_bytes().to_vec();
    let mut chunks = Vec::new();
    while text.len() > MAX_CHUNK_BYTES {
        let window = &text[..MAX_CHUNK_BYTES];
        let mut split_at = window
            .iter()
            .rposition(|&b| b == b'\n')
            .or_else(|| window.iter().rposition(|&b| b == b' '))
            .unwrap_or_else(|| {
                // No natural boundary: fall back to the largest valid UTF-8 prefix.
                let mut at = MAX_CHUNK_BYTES;
                while at > 0 && std::str::from_utf8(&text[..at]).is_err() {
                    at -= 1;
                }
                at
            });
        // Do not split inside an XML entity such as `&amp;`.
        while split_at > 0 && text[..split_at].contains(&b'&') {
            let amp = text[..split_at]
                .iter()
                .rposition(|&b| b == b'&')
                .expect("contains &");
            if text[amp..split_at].contains(&b';') {
                break;
            }
            split_at = amp;
        }
        if split_at == 0 {
            // Pathological input (no boundary at all); skip one byte rather
            // than loop forever. Cannot happen with a 4096-byte window.
            split_at = 1;
        }
        let chunk = String::from_utf8_lossy(&text[..split_at])
            .trim()
            .to_string();
        if !chunk.is_empty() {
            chunks.push(chunk);
        }
        text.drain(..split_at);
    }
    let remaining = String::from_utf8_lossy(&text).trim().to_string();
    if !remaining.is_empty() {
        chunks.push(remaining);
    }
    chunks
}

/// Parse the `Key:Value` header block used by both text and binary messages.
fn parse_headers(block: &[u8]) -> Vec<(String, String)> {
    block
        .split(|&b| b == b'\r')
        .filter(|line| !line.is_empty())
        .filter_map(|line| {
            let line = line.strip_prefix(b"\n").unwrap_or(line);
            let colon = line.iter().position(|&b| b == b':')?;
            Some((
                String::from_utf8_lossy(&line[..colon]).into_owned(),
                String::from_utf8_lossy(&line[colon + 1..])
                    .trim()
                    .to_string(),
            ))
        })
        .collect()
}

fn header_path(headers: &[(String, String)]) -> Option<&str> {
    headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("Path"))
        .map(|(_, value)| value.as_str())
}

/// Synthesize `text` with the given edge-tts voice (e.g. `zh-CN-XiaoxiaoNeural`)
/// and rate adjustment (e.g. `+0%`, `-20%`), returning MP3 bytes.
pub async fn synthesize(text: &str, voice: &str, rate: &str) -> Result<Vec<u8>, EdgeTtsError> {
    synthesize_with(text, voice, rate, None).await
}

/// Like [`synthesize`], but against an explicit WebSocket endpoint (used by
/// contract tests with a local mock server, or to follow a service redirect).
pub async fn synthesize_with(
    text: &str,
    voice: &str,
    rate: &str,
    endpoint: Option<&str>,
) -> Result<Vec<u8>, EdgeTtsError> {
    let cleaned = xml_escape(&remove_incompatible_characters(text));
    let chunks = split_text(&cleaned);
    if chunks.is_empty() {
        return Err(EdgeTtsError::NoAudioReceived);
    }

    let mut audio = Vec::new();
    for chunk in &chunks {
        let bytes = synthesize_chunk(endpoint, chunk, voice, rate, None, &mut |_| true).await?;
        audio.extend_from_slice(&bytes);
    }
    Ok(audio)
}

/// Synthesize one chunk of raw `text` and push each MP3 frame to `on_audio`
/// as soon as the service emits it, while also collecting the full chunk
/// bytes so the caller can cache them. `on_audio` returns `false` once the
/// downstream client has gone away, aborting the upstream request early.
/// `cancel` interrupts an in-flight connect/read even while the upstream is
/// silent (e.g. when the user seeks during a slow cross-border response).
pub async fn synthesize_chunk_streaming(
    endpoint: Option<&str>,
    text: &str,
    voice: &str,
    rate: &str,
    cancel: Option<&mut watch::Receiver<()>>,
    on_audio: &mut (dyn FnMut(Bytes) -> bool + Send),
) -> Result<Vec<u8>, EdgeTtsError> {
    let cleaned = xml_escape(&remove_incompatible_characters(text));
    if cleaned.trim().is_empty() {
        return Err(EdgeTtsError::NoAudioReceived);
    }
    synthesize_chunk(endpoint, &cleaned, voice, rate, cancel, on_audio).await
}

/// Await `fut`, returning [`EdgeTtsError::Cancelled`] immediately if a cancel
/// signal was already sent (or the sender was dropped) or arrives while waiting.
async fn or_cancel<T>(
    fut: impl std::future::Future<Output = T>,
    cancel: &mut Option<&mut watch::Receiver<()>>,
) -> Result<T, EdgeTtsError> {
    if let Some(rx) = cancel.as_deref_mut() {
        tokio::select! {
            biased;
            _ = rx.changed() => Err(EdgeTtsError::Cancelled),
            out = fut => Ok(out),
        }
    } else {
        Ok(fut.await)
    }
}

async fn synthesize_chunk(
    endpoint: Option<&str>,
    text_escaped: &str,
    voice: &str,
    rate: &str,
    mut cancel: Option<&mut watch::Receiver<()>>,
    on_audio: &mut (dyn FnMut(Bytes) -> bool + Send),
) -> Result<Vec<u8>, EdgeTtsError> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let mut emitted = false;
        match run_chunk(
            endpoint,
            text_escaped,
            voice,
            rate,
            cancel.as_deref_mut(),
            &mut |bytes| {
                emitted = true;
                on_audio(bytes)
            },
        )
        .await
        {
            Ok(audio) => return Ok(audio),
            // Only retry when nothing was emitted yet: once audio frames have
            // reached the client, replaying the chunk would duplicate speech.
            Err(err)
                if !emitted
                    && attempt < MAX_ATTEMPTS
                    && matches!(
                        err,
                        EdgeTtsError::ClosedBeforeAudio
                            | EdgeTtsError::Connect(_)
                            | EdgeTtsError::IncompleteAudio
                            | EdgeTtsError::TimedOut
                    ) =>
            {
                tracing::warn!(error = %err, attempt, "retrying TTS chunk after connection failure");
                or_cancel(tokio::time::sleep(RETRY_BACKOFF), &mut cancel).await?;
            }
            Err(err) => return Err(err),
        }
    }
}

async fn run_chunk(
    endpoint: Option<&str>,
    text_escaped: &str,
    voice: &str,
    rate: &str,
    mut cancel: Option<&mut watch::Receiver<()>>,
    on_audio: &mut (dyn FnMut(Bytes) -> bool + Send),
) -> Result<Vec<u8>, EdgeTtsError> {
    let mut request = wss_url(endpoint)
        .into_client_request()
        .map_err(EdgeTtsError::Connect)?;
    let headers = request.headers_mut();
    headers.insert("Pragma", "no-cache".parse().expect("static header value"));
    headers.insert(
        "Cache-Control",
        "no-cache".parse().expect("static header value"),
    );
    headers.insert(
        "Origin",
        "chrome-extension://jdiccldimpdaibmpdkjnbmckianbfold"
            .parse()
            .expect("static header value"),
    );
    headers.insert(
        "User-Agent",
        user_agent().parse().expect("static header value"),
    );
    headers.insert(
        "Cookie",
        format!("muid={}", muid())
            .parse()
            .expect("static header value"),
    );

    let (mut ws, _) = or_cancel(
        timeout(CONNECT_TIMEOUT, connect_async(request)),
        &mut cancel,
    )
    .await?
    .map_err(|_| EdgeTtsError::TimedOut)?
    .map_err(EdgeTtsError::Connect)?;

    ws.send(Message::Text(speech_config_message().into()))
        .await
        .map_err(EdgeTtsError::Connect)?;
    ws.send(Message::Text(
        ssml_message(text_escaped, voice, rate).into(),
    ))
    .await
    .map_err(EdgeTtsError::Connect)?;

    let mut audio = Vec::new();
    loop {
        let message = or_cancel(timeout(RECEIVE_TIMEOUT, ws.next()), &mut cancel)
            .await?
            .map_err(|_| EdgeTtsError::TimedOut)?
            .ok_or(EdgeTtsError::ClosedBeforeAudio)?
            .map_err(EdgeTtsError::Connect)?;
        match message {
            Message::Text(text) => {
                let bytes = text.as_bytes();
                let split = bytes.windows(4).position(|w| w == b"\r\n\r\n").ok_or(
                    EdgeTtsError::UnexpectedResponse("text message missing header terminator"),
                )?;
                let headers = parse_headers(&bytes[..split]);
                match header_path(&headers) {
                    Some("turn.end") => break,
                    Some("response") | Some("turn.start") | Some("audio.metadata") => {}
                    Some(other) => {
                        return Err(EdgeTtsError::UnexpectedResponse(match other {
                            "audio" => "audio sent as text message",
                            _ => "unknown path in text message",
                        }));
                    }
                    None => {
                        return Err(EdgeTtsError::UnexpectedResponse(
                            "text message missing Path header",
                        ));
                    }
                }
            }
            Message::Binary(data) => {
                if data.len() < 2 {
                    return Err(EdgeTtsError::UnexpectedResponse(
                        "binary message missing header length",
                    ));
                }
                let header_length = u16::from_be_bytes([data[0], data[1]]) as usize;
                if header_length + 2 > data.len() {
                    return Err(EdgeTtsError::UnexpectedResponse(
                        "header length exceeds message length",
                    ));
                }
                let headers = parse_headers(&data[2..2 + header_length]);
                if header_path(&headers) != Some("audio") {
                    return Err(EdgeTtsError::UnexpectedResponse(
                        "binary message path is not audio",
                    ));
                }
                let content_type = headers
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case("Content-Type"))
                    .map(|(_, value)| value.as_str());
                let payload = &data[2 + header_length..];
                match content_type {
                    Some("audio/mpeg") => {
                        if !payload.is_empty() {
                            let frame = Bytes::copy_from_slice(payload);
                            if !on_audio(frame.clone()) {
                                return Err(EdgeTtsError::Cancelled);
                            }
                            audio.extend_from_slice(&frame);
                        }
                    }
                    // Empty no-Content-Type terminator frame is expected.
                    None if payload.is_empty() => {}
                    None => {
                        return Err(EdgeTtsError::UnexpectedResponse(
                            "binary message without Content-Type but with data",
                        ));
                    }
                    Some(_) => {
                        return Err(EdgeTtsError::UnexpectedResponse(
                            "binary message with unexpected Content-Type",
                        ));
                    }
                }
            }
            Message::Close(frame) => {
                tracing::warn!(
                    ?frame,
                    audio_bytes = audio.len(),
                    "TTS service closed the connection"
                );
                return Err(if audio.is_empty() {
                    EdgeTtsError::ClosedBeforeAudio
                } else {
                    EdgeTtsError::IncompleteAudio
                });
            }
            Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
        }
    }

    if audio.is_empty() {
        return Err(EdgeTtsError::NoAudioReceived);
    }
    Ok(audio)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incompatible_control_characters_become_spaces() {
        assert_eq!(
            remove_incompatible_characters("a\u{0}b\u{0b}c\u{1f}d"),
            "a b c d"
        );
        assert_eq!(remove_incompatible_characters("正常\t文本"), "正常\t文本");
    }

    #[test]
    fn split_respects_byte_limit_and_boundaries() {
        // 4096 bytes of ASCII with spaces: splits at the last space in-window.
        let text = "word ".repeat(2000);
        let chunks = split_text(&text);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            assert!(chunk.len() <= MAX_CHUNK_BYTES);
        }
        assert_eq!(chunks.concat().replace(' ', ""), text.replace(' ', ""));
    }

    #[test]
    fn split_never_breaks_multibyte_characters() {
        let text = "中".repeat(3000); // 9000 bytes
        let chunks = split_text(&text);
        assert_eq!(chunks.len(), 3);
        for chunk in &chunks {
            assert!(chunk.len() <= MAX_CHUNK_BYTES);
            assert!(std::str::from_utf8(chunk.as_bytes()).is_ok());
        }
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn split_avoids_breaking_xml_entities() {
        let text = format!(
            "{}&amp;{}",
            "x".repeat(MAX_CHUNK_BYTES - 8),
            "y".repeat(100)
        );
        let chunks = split_text(&text);
        for chunk in &chunks {
            assert!(!chunk.ends_with('&'));
        }
    }

    #[test]
    fn speech_config_payload_is_balanced_json() {
        let message = speech_config_message();
        let payload = message.split_once("\r\n\r\n").expect("header terminator").1;
        let json: serde_json::Value = serde_json::from_str(payload.trim_end())
            .expect("speech.config payload must be valid JSON");
        assert_eq!(
            json["context"]["synthesis"]["audio"]["outputFormat"],
            serde_json::json!("audio-24khz-48kbitrate-mono-mp3")
        );
        assert_eq!(
            json["context"]["synthesis"]["audio"]["metadataoptions"]["sentenceBoundaryEnabled"],
            serde_json::json!("true")
        );
    }

    #[test]
    fn xml_escape_covers_specials() {
        assert_eq!(
            xml_escape("a<b>&'c'\"d\""),
            "a&lt;b&gt;&amp;&apos;c&apos;&quot;d&quot;"
        );
    }

    #[tokio::test]
    async fn cancel_interrupts_stalled_upstream_without_waiting_for_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("ws://{}/edge/v1", listener.local_addr().expect("addr"));
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let mut ws = tokio_tungstenite::accept_async(stream)
                .await
                .expect("handshake");
            let _ = ws.next().await; // speech.config
            let _ = ws.next().await; // ssml
            ws.send(Message::Text(
                "X-RequestId:00000000000000000000000000000000\r\nPath:turn.start\r\n\r\n".into(),
            ))
            .await
            .expect("send turn.start");
            // Stall forever: never send audio or turn.end.
            while let Some(Ok(_)) = ws.next().await {}
        });

        let (cancel_tx, mut cancel_rx) = watch::channel(());
        let started = tokio::time::Instant::now();
        let handle = tokio::spawn(async move {
            synthesize_chunk_streaming(
                Some(&url),
                "你好",
                "zh-CN-XiaoxiaoNeural",
                "+0%",
                Some(&mut cancel_rx),
                &mut |_| true,
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel_tx.send(()).expect("send cancel");

        let result = handle.await.expect("join");
        assert!(matches!(result, Err(EdgeTtsError::Cancelled)));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[tokio::test]
    async fn retries_closed_before_audio_then_succeeds() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let url = format!("ws://{}/edge/v1", listener.local_addr().expect("addr"));
        let connections = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = connections.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let n = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(stream)
                        .await
                        .expect("handshake");
                    let _ = ws.next().await;
                    let _ = ws.next().await;
                    if n == 0 {
                        let _ = ws.close(None).await;
                        return;
                    }
                    let headers = b"Path:audio\r\nContent-Type:audio/mpeg\r\n";
                    let mut frame = Vec::with_capacity(2 + headers.len() + 4);
                    frame.extend_from_slice(&(headers.len() as u16).to_be_bytes());
                    frame.extend_from_slice(headers);
                    frame.extend_from_slice(b"MP3!");
                    ws.send(Message::Binary(frame.into())).await.unwrap();
                    ws.send(Message::Text("Path:turn.end\r\n\r\n".into()))
                        .await
                        .unwrap();
                    let _ = ws.close(None).await;
                });
            }
        });

        let audio = synthesize_chunk_streaming(
            Some(&url),
            "你好",
            "zh-CN-XiaoxiaoNeural",
            "+0%",
            None,
            &mut |_| true,
        )
        .await
        .expect("retry should succeed");
        assert_eq!(audio, b"MP3!");
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
}
