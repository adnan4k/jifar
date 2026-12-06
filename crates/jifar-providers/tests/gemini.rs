//! Contract tests for the Gemini transcription client against a local mock
//! server, using the documented `generateContent` REST shapes
//! (`docs/providers/gemini.md`).
//!
//! The live test at the bottom only runs with `JIFAR_LIVE_TESTS=1`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use jifar_providers::gemini::{DEFAULT_MODEL, FALLBACK_MODELS};
use jifar_providers::{
    ActionKind, ApiKey, ApiKeyStore, AsrProvider, AudioChunk, GeminiAsr, KeyringStore, LangCode,
    MemoryKeyStore, ProviderError,
};
use serde_json::json;
use wiremock::matchers::{body_partial_json, body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn chunk(dir: &tempfile::TempDir) -> AudioChunk {
    let p = dir.path().join("mic-0000.wav");
    std::fs::write(&p, b"RIFF\0\0\0\0WAVEfmt fake").unwrap();
    AudioChunk {
        request_id: "01a1cba5-b95a-7536-8b7c-f11611596675".into(),
        path: p,
        start_ms: 120_000,
        end_ms: 126_000,
    }
}

fn en() -> LangCode {
    LangCode::new("en").unwrap()
}

fn client(server: &MockServer) -> GeminiAsr {
    GeminiAsr::with_key(ApiKey::new("AIza_test").unwrap())
        .unwrap()
        .with_base_url(&server.uri())
}

fn generate_path() -> String {
    format!("/v1beta/models/{DEFAULT_MODEL}:generateContent")
}

#[tokio::test]
async fn sends_inline_wav_and_maps_segments_to_the_recording_clock() {
    let server = MockServer::start().await;
    let inner = r#"{"segments":[{"start":0.4,"end":2.1,"text":"Good morning, team."},{"start":2.5,"end":5.0,"text":"Sara will send the report on Friday."}]}"#;
    Mock::given(method("POST"))
        .and(path(generate_path()))
        .and(header("x-goog-api-key", "AIza_test"))
        .and(body_string_contains("\"mime_type\":\"audio/wav\""))
        .and(body_string_contains("English"))
        .and(body_partial_json(
            json!({"generationConfig": {"responseMimeType": "application/json"}}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "candidates": [{
                "content": {"parts": [{"text": inner}], "role": "model"},
                "finishReason": "STOP"
            }],
            "usageMetadata": {"promptTokenCount": 220, "candidatesTokenCount": 40}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().unwrap();
    let segs = client(&server)
        .transcribe(&chunk(&dir), &en())
        .await
        .unwrap();
    let got: Vec<_> = segs
        .iter()
        .map(|s| (s.start_ms, s.end_ms, s.text.as_str()))
        .collect();
    assert_eq!(
        got,
        vec![
            (120_400, 122_100, "Good morning, team."),
            (122_500, 125_000, "Sara will send the report on Friday."),
        ]
    );
}

#[tokio::test]
async fn bad_key_missing_key_and_quota_are_classified() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(generate_path()))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error": {
            "code": 400,
            "message": "API key not valid. Please pass a valid API key.",
            "status": "INVALID_ARGUMENT",
            "details": [{"reason": "API_KEY_INVALID"}]
        }})))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let err = client(&server)
        .transcribe(&chunk(&dir), &en())
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            ProviderError::ActionRequired {
                kind: ActionKind::Auth,
                ..
            }
        ),
        "{err:?}"
    );

    // No key saved: the queue pauses and the UI asks for one.
    let no_key = GeminiAsr::new(Box::new(MemoryKeyStore::default()))
        .unwrap()
        .with_base_url(&server.uri());
    let err = no_key.transcribe(&chunk(&dir), &en()).await.unwrap_err();
    let ProviderError::ActionRequired { message, .. } = err else {
        panic!("{err:?}")
    };
    assert!(message.contains("Gemini"), "{message}");

    let busy = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "20")
                .set_body_json(json!({"error": {"code": 429, "status": "RESOURCE_EXHAUSTED"}})),
        )
        .mount(&busy)
        .await;
    let err = client(&busy)
        .transcribe(&chunk(&dir), &en())
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            ProviderError::Retryable {
                retry_after: Some(d),
                ..
            } if d.as_secs() == 20
        ),
        "{err:?}"
    );
}

#[tokio::test]
async fn busy_or_unknown_models_fall_back_to_the_next() {
    let server = MockServer::start().await;
    Mock::given(path(generate_path()))
        .respond_with(ResponseTemplate::new(503).set_body_json(json!({"error": {
            "code": 503, "status": "UNAVAILABLE",
            "message": "This model is currently experiencing high demand."
        }})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path(format!(
        "/v1beta/models/{}:generateContent",
        FALLBACK_MODELS[0]
    )))
    .respond_with(ResponseTemplate::new(404).set_body_json(json!({"error": {
        "code": 404, "status": "NOT_FOUND"
    }})))
    .expect(1)
    .mount(&server)
    .await;
    Mock::given(path(format!(
        "/v1beta/models/{}:generateContent",
        FALLBACK_MODELS[1]
    )))
    .respond_with(ResponseTemplate::new(200).set_body_json(json!({
        "candidates": [{"content": {"parts": [{"text":
            r#"{"segments":[{"start":0,"end":1.5,"text":"Hello."}]}"#}]}}]
    })))
    .expect(1)
    .mount(&server)
    .await;
    let dir = tempfile::tempdir().unwrap();
    let segs = client(&server)
        .transcribe(&chunk(&dir), &en())
        .await
        .unwrap();
    assert_eq!(segs[0].text, "Hello.");

    // All busy: retryable, so the queue tries again later.
    let busy = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1 + FALLBACK_MODELS.len() as u64)
        .mount(&busy)
        .await;
    assert!(
        client(&busy)
            .transcribe(&chunk(&dir), &en())
            .await
            .unwrap_err()
            .is_retryable()
    );
}

#[tokio::test]
async fn non_english_is_refused_without_a_request() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let err = client(&server)
        .transcribe(&chunk(&dir), &LangCode::new("om").unwrap())
        .await
        .unwrap_err();
    assert!(matches!(err, ProviderError::Permanent { .. }), "{err:?}");
}

#[tokio::test]
async fn check_key_reads_model_metadata() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/v1beta/models/{DEFAULT_MODEL}")))
        .and(header("x-goog-api-key", "AIza_test"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"name": "models/x"})))
        .mount(&server)
        .await;
    client(&server).check_key().await.unwrap();

    let offline = GeminiAsr::with_key(ApiKey::new("AIza_test").unwrap())
        .unwrap()
        .with_base_url("http://127.0.0.1:9");
    assert!(offline.check_key().await.unwrap_err().is_retryable());
}

/// Real API. Needs `JIFAR_LIVE_TESTS=1`, a key (`GEMINI_API_KEY` or the
/// keyring entry `jifar/gemini`) and `JIFAR_LIVE_WAV_EN=<16 kHz WAV of
/// English speech>`. Costs a fraction of a cent.
#[tokio::test]
async fn live_transcribes_english() {
    if std::env::var_os("JIFAR_LIVE_TESTS").is_none() {
        eprintln!("skipping live test (set JIFAR_LIVE_TESTS=1)");
        return;
    }
    let key = std::env::var("GEMINI_API_KEY")
        .ok()
        .and_then(|k| ApiKey::new(&k))
        .or_else(|| KeyringStore.get("gemini").ok().flatten())
        .expect("set GEMINI_API_KEY or save a key in Settings");
    let wav = std::env::var("JIFAR_LIVE_WAV_EN").expect("set JIFAR_LIVE_WAV_EN");
    let secs = std::fs::metadata(&wav).unwrap().len() as i64 / 32;
    let chunk = AudioChunk {
        request_id: "live-test".into(),
        path: wav.into(),
        start_ms: 0,
        end_ms: secs,
    };
    let segs = GeminiAsr::with_key(key)
        .unwrap()
        .transcribe(&chunk, &en())
        .await
        .unwrap();
    for s in &segs {
        eprintln!("[{}–{}] {}", s.start_ms, s.end_ms, s.text);
    }
    assert!(!segs.is_empty());
}
