//! Edge TTS synthesis (`POST /api/tts`).
//!
//! The endpoint synthesizes speech locally via the edge-tts service
//! ([`crate::services::edge_tts`]) — no upstream proxy, no API key. The
//! request shape is our own (`{input, voice?, speed?}`); it replaces the
//! previous OpenAI-compatible `/v1/audio/speech` proxy, which was never
//! reachable from the frontend (the `/v1` prefix is not proxied) and had no
//! callers. The route is public so anonymous readers can listen to posts;
//! valid requests are throttled per client IP via Redis.

use axum::body::Bytes;
use axum::extract::State;
use axum::extract::rejection::BytesRejection;
use axum::http::{StatusCode, header};
use axum::response::Response;
use serde::{Deserialize, Deserializer};
use sha2::{Digest, Sha256};

#[cfg(test)]
use serde_json::json;

use crate::error::AppError;
use crate::middleware::client_ip::ClientIp;
use crate::services::rate_limit;
use crate::state::SharedState;

/// Matches the old proxy's `input` cap scale but sized for whole blog posts.
const MAX_INPUT_CHARS: usize = 100_000;
const MIN_SPEED: f64 = 0.5;
const MAX_SPEED: f64 = 2.0;
/// Total time allowed for synthesizing one request before the handler bails.
pub(crate) const SYNTHESIS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);
/// Synthesized MP3s are deterministic per `(input, voice, rate)`; caching them
/// in Redis lets repeat plays skip the slow Edge TTS round-trip entirely.
pub(crate) const CACHE_TTL_SECONDS: u64 = 7 * 24 * 3600;
/// Guard against caching unexpectedly large payloads (a 240-char chunk is ~200 KB).
pub(crate) const MAX_CACHE_BYTES: usize = 5 * 1024 * 1024;

#[derive(Debug, Default, Deserialize)]
pub(crate) struct TtsRequest {
    #[serde(default, deserialize_with = "null_as_default")]
    pub(crate) input: String,
    /// Full edge-tts voice name, e.g. `zh-CN-XiaoxiaoNeural`.
    #[serde(default, deserialize_with = "null_as_default")]
    pub(crate) voice: String,
    /// `None` means "use the configured default rate".
    #[serde(default)]
    pub(crate) speed: Option<f64>,
}

/// Plain serde rejects `null` for `String` fields where Go's `encoding/json`
/// treats it as a no-op; map `null` (and a missing field) to `""` instead.
fn null_as_default<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug)]
pub(crate) struct PreparedTts {
    pub(crate) input: String,
    pub(crate) voice: String,
    /// SSML prosody rate, e.g. `+0%` or `-20%`.
    pub(crate) rate: String,
}

/// `POST /api/tts`
pub async fn text_to_speech(
    State(state): State<SharedState>,
    ClientIp(ip): ClientIp,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, AppError> {
    let body = body.map_err(|_| AppError::BadRequest("Invalid request body"))?;
    let request: Option<TtsRequest> =
        serde_json::from_slice(&body).map_err(|_| AppError::BadRequest("Invalid request body"))?;
    let request = request.unwrap_or_default();

    let prepared = validate(request, &state.cfg.tts)?;

    let allowed = rate_limit::check_tts(
        &state.redis,
        &ip,
        state.cfg.tts.rate_limit_per_minute,
        state.cfg.tts.rate_limit_window_seconds,
    )
    .await
    .map_err(|err| AppError::internal_msg("Failed to check rate limit", err))?;
    if !allowed {
        return Err(AppError::TooManyRequests(
            "Too many requests, please try again later",
        ));
    }

    let endpoint = (!state.cfg.tts.endpoint.is_empty()).then_some(state.cfg.tts.endpoint.as_str());
    let key = cache_key(&prepared);
    let mut redis = state.redis.clone();
    match redis::cmd("GET")
        .arg(&key)
        .query_async::<Option<Vec<u8>>>(&mut redis)
        .await
    {
        Ok(Some(audio)) if !audio.is_empty() => {
            tracing::info!(
                input_chars = prepared.input.chars().count(),
                audio_bytes = audio.len(),
                "TTS cache hit"
            );
            return audio_response(audio, "hit");
        }
        Ok(_) => {}
        Err(err) => tracing::warn!(error = %err, "failed to read TTS cache"),
    }

    let audio = synthesize(&prepared, endpoint).await?;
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
    audio_response(audio, "miss")
}

pub(crate) fn validate(
    request: TtsRequest,
    cfg: &crate::config::TtsConfig,
) -> Result<PreparedTts, AppError> {
    if request.input.trim().is_empty() {
        return Err(AppError::BadRequest("input is required"));
    }
    // Edge TTS returns `turn.end` with zero audio frames for punctuation-only
    // input (e.g. a Markdown table separator `| --- | --- |`); reject it up
    // front instead of failing the whole request with a 500.
    if !request.input.chars().any(char::is_alphanumeric) {
        return Err(AppError::BadRequest(
            "input must contain speakable characters",
        ));
    }
    if request.input.chars().count() > MAX_INPUT_CHARS {
        return Err(AppError::BadRequest(
            "input must be at most 100000 characters",
        ));
    }

    if let Some(speed) = request.speed
        && !(MIN_SPEED..=MAX_SPEED).contains(&speed)
    {
        return Err(AppError::BadRequest("speed must be between 0.50 and 2.00"));
    }

    let voice = if request.voice.is_empty() {
        cfg.voice.clone()
    } else {
        request.voice
    };
    if voice.is_empty() {
        return Err(AppError::BadRequest("voice is required"));
    }

    let rate = match request.speed {
        Some(speed) => {
            let percent = ((speed - 1.0) * 100.0).round() as i64;
            if percent >= 0 {
                format!("+{percent}%")
            } else {
                format!("{percent}%")
            }
        }
        None if cfg.rate.trim().is_empty() => "+0%".to_string(),
        None => cfg.rate.clone(),
    };

    Ok(PreparedTts {
        input: request.input,
        voice,
        rate,
    })
}

/// SHA-256 key over every input that shapes the synthesized MP3 bytes.
pub(crate) fn cache_key(prepared: &PreparedTts) -> String {
    let mut hasher = Sha256::new();
    hasher.update(prepared.voice.as_bytes());
    hasher.update(b"\n");
    hasher.update(prepared.rate.as_bytes());
    hasher.update(b"\n");
    hasher.update(prepared.input.as_bytes());
    format!("tts:cache:{}", hex::encode(hasher.finalize()))
}

fn audio_response(audio: Vec<u8>, cache: &'static str) -> Result<Response, AppError> {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "audio/mpeg")
        .header("x-tts-cache", cache)
        .body(axum::body::Body::from(audio))
        .map_err(|err| AppError::Internal(err.into()))
}

async fn synthesize(prepared: &PreparedTts, endpoint: Option<&str>) -> Result<Vec<u8>, AppError> {
    let audio = tokio::time::timeout(
        SYNTHESIS_TIMEOUT,
        crate::services::edge_tts::synthesize_with(
            &prepared.input,
            &prepared.voice,
            &prepared.rate,
            endpoint,
        ),
    )
    .await
    .map_err(|_| {
        tracing::error!("TTS synthesis timed out");
        anyhow::anyhow!("synthesis timed out")
    })
    .and_then(|result| result.map_err(anyhow::Error::from))
    .map_err(|err| AppError::internal_msg("Failed to synthesize speech", err))?;

    tracing::info!(
        input_chars = prepared.input.chars().count(),
        audio_bytes = audio.len(),
        voice = %prepared.voice,
        "TTS synthesized"
    );
    Ok(audio)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::TtsConfig;

    fn config() -> TtsConfig {
        TtsConfig {
            voice: "zh-CN-XiaoxiaoNeural".to_string(),
            rate: "+0%".to_string(),
            endpoint: String::new(),
            rate_limit_per_minute: 30,
            rate_limit_window_seconds: 60,
        }
    }

    fn request(value: serde_json::Value) -> TtsRequest {
        serde_json::from_value(value).expect("valid request")
    }

    fn error_message(request: TtsRequest, cfg: &TtsConfig) -> String {
        validate(request, cfg)
            .expect_err("request must be rejected")
            .to_string()
    }

    #[test]
    fn validation_messages() {
        let cfg = config();

        assert_eq!(
            error_message(request(json!({"input": "   "})), &cfg),
            "input is required"
        );
        assert_eq!(
            error_message(request(json!({"input": "| --- | --- |"})), &cfg),
            "input must contain speakable characters"
        );
        assert_eq!(
            error_message(request(json!({"input": "！！！"})), &cfg),
            "input must contain speakable characters"
        );
        // CJK ideographs are Unicode letters and count as speakable.
        assert!(validate(request(json!({"input": "你好"})), &cfg).is_ok());
        assert_eq!(
            error_message(request(json!({"input": "a".repeat(100_001)})), &cfg),
            "input must be at most 100000 characters"
        );
        assert_eq!(
            error_message(request(json!({"input": "hello", "speed": 0.4})), &cfg),
            "speed must be between 0.50 and 2.00"
        );
        assert_eq!(
            error_message(request(json!({"input": "hello", "speed": 2.1})), &cfg),
            "speed must be between 0.50 and 2.00"
        );

        // voice defaults to the configured voice.
        let prepared = validate(request(json!({"input": "hello"})), &cfg).expect("valid");
        assert_eq!(prepared.voice, "zh-CN-XiaoxiaoNeural");
        assert_eq!(prepared.rate, "+0%");
    }

    #[test]
    fn cache_key_covers_voice_rate_and_input() {
        let base = validate(request(json!({"input": "你好"})), &config()).expect("valid");
        let same = validate(request(json!({"input": "你好"})), &config()).expect("valid");
        let other_input = validate(request(json!({"input": "你好！"})), &config()).expect("valid");
        let other_rate =
            validate(request(json!({"input": "你好", "speed": 1.5})), &config()).expect("valid");
        let other_voice = validate(
            request(json!({"input": "你好", "voice": "en-US-EmmaMultilingualNeural"})),
            &config(),
        )
        .expect("valid");

        assert!(cache_key(&base).starts_with("tts:cache:"));
        assert_eq!(cache_key(&base), cache_key(&same));
        assert_ne!(cache_key(&base), cache_key(&other_input));
        assert_ne!(cache_key(&base), cache_key(&other_rate));
        assert_ne!(cache_key(&base), cache_key(&other_voice));
    }

    #[test]
    fn speed_maps_to_ssml_rate() {
        let cfg = config();
        let prepared =
            validate(request(json!({"input": "hello", "speed": 1.5})), &cfg).expect("valid");
        assert_eq!(prepared.rate, "+50%");

        let prepared =
            validate(request(json!({"input": "hello", "speed": 0.75})), &cfg).expect("valid");
        assert_eq!(prepared.rate, "-25%");
    }

    #[test]
    fn empty_voice_config_is_a_400() {
        let cfg = TtsConfig {
            voice: String::new(),
            ..config()
        };
        let err = validate(request(json!({"input": "hello"})), &cfg)
            .expect_err("no configured voice must fail");
        assert_eq!(err.to_string(), "voice is required");
    }

    #[test]
    fn null_fields_are_treated_as_empty() {
        let cfg = config();
        let err = validate(request(json!({"input": null})), &cfg)
            .expect_err("null input becomes the empty string");
        assert_eq!(err.to_string(), "input is required");

        let top_level: Option<TtsRequest> = serde_json::from_str("null").expect("null binds");
        let err = validate(top_level.unwrap_or_default(), &cfg)
            .expect_err("a top-level null is an empty request");
        assert_eq!(err.to_string(), "input is required");
    }
}
