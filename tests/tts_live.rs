//! Live smoke test for the edge-tts client: synthesizes a short Chinese
//! sentence against the real Microsoft service and checks we get plausible
//! MP3 bytes back.
//!
//! Not part of the default suite (network dependency, rate limiting): run
//! explicitly with `cargo test --test tts_live -- --ignored`.

#[tokio::test]
#[ignore = "hits the live Microsoft edge-tts service"]
async fn synthesizes_chinese_via_live_service() {
    let audio = smileyan_backend::services::edge_tts::synthesize(
        "你好，这是一段语音合成测试。",
        "zh-CN-XiaoxiaoNeural",
        "+0%",
    )
    .await
    .expect("live synthesis failed; check network/service availability");

    assert!(
        audio.starts_with(b"ID3")
            || audio.starts_with(&[0xFF, 0xFB])
            || audio.starts_with(&[0xFF, 0xF3]),
        "expected an MP3 stream, got {:02x?}...",
        &audio[..4.min(audio.len())]
    );
    assert!(audio.len() > 1000, "audio too small: {} bytes", audio.len());

    if let Ok(out) = std::env::var("TTS_LIVE_OUT") {
        std::fs::write(&out, &audio).expect("write sample");
        eprintln!("wrote {out} ({} bytes)", audio.len());
    }
}
