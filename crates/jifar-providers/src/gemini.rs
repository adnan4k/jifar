//! Google Gemini as an [`AsrProvider`], used for English meetings (Addis
//! Scribe has no English). API notes and decisions: `docs/providers/gemini.md`.
//!
//! One `POST /v1beta/models/<model>:generateContent` per VAD chunk, with the
//! WAV inline (chunks are short, far below the inline size limit) and a JSON
//! response schema asking for `{segments: [{start, end, text}]}` in seconds
//! from the chunk start. Gemini's timestamps are approximate, so they are
//! clamped to the chunk like any provider output; without usable timestamps
//! the whole chunk becomes one segment (SPEC §6.5).
//!
//! Gemini has no idempotency key: a retried chunk may be billed again. Chunks
//! are short and the price per chunk is tiny, so this is accepted.

use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::json;
use tracing::warn;

use crate::addis::{CONNECT_TIMEOUT, KeySource, network_error, request_header, retry_after};
use crate::keys::{ApiKeyStore, GEMINI_ACCOUNT};
use crate::{ActionKind, ApiKey, AsrProvider, AudioChunk, LangCode, ProviderError, RawSegment};

pub const PROVIDER_ID: &str = "gemini";
pub const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com";
/// Model used for transcription. One place to change when Google renames it.
pub const DEFAULT_MODEL: &str = "gemini-3.8-flash";
/// Tried in order when the model before is overloaded (429/5xx) or unknown
/// (404), so one busy model doesn't stop English transcription.
pub const FALLBACK_MODELS: [&str; 3] = [
    "gemini-3.6-flash",
    "gemini-3.5-flash",
    "gemini-3.5-flash-lite",
];
/// Languages Jifar sends to Gemini. Others go to Addis Scribe.
pub const LANGUAGES: [&str; 1] = ["en"];

const VENDOR: &str = "Gemini";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

pub struct GeminiAsr {
    http: reqwest::Client,
    base_url: String,
    /// First the main model, then fallbacks.
    models: Vec<String>,
    key: KeySource,
}

impl GeminiAsr {
    /// Uses the Gemini key ([`GEMINI_ACCOUNT`]) from `store`, read on every
    /// request so a key added in Settings works without a restart.
    pub fn new(store: Box<dyn ApiKeyStore>) -> Result<Self, ProviderError> {
        Self::build(KeySource::Store(store))
    }

    /// Uses `key` directly (tests, key check).
    pub fn with_key(key: ApiKey) -> Result<Self, ProviderError> {
        Self::build(KeySource::Fixed(key))
    }

    /// Points at another server (tests use a local mock).
    pub fn with_base_url(mut self, base_url: &str) -> Self {
        self.base_url = base_url.trim_end_matches('/').to_owned();
        self
    }

    /// Uses only `models`, in order (tests, or to pin one model).
    pub fn with_models(mut self, models: &[&str]) -> Self {
        self.models = models.iter().map(|m| (*m).to_owned()).collect();
        self
    }

    fn build(key: KeySource) -> Result<Self, ProviderError> {
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .user_agent(concat!("jifar/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| ProviderError::permanent(format!("HTTP client setup failed: {e}")))?;
        Ok(Self {
            http,
            base_url: DEFAULT_BASE_URL.to_owned(),
            models: std::iter::once(DEFAULT_MODEL)
                .chain(FALLBACK_MODELS)
                .map(str::to_owned)
                .collect(),
            key,
        })
    }

    fn api_key(&self) -> Result<ApiKey, ProviderError> {
        self.key.resolve_for(GEMINI_ACCOUNT, VENDOR)
    }

    /// Checks the key by reading the model's metadata. Free; used by the
    /// Settings "Test" button. Errors are classified like `transcribe`'s.
    pub async fn check_key(&self) -> Result<(), ProviderError> {
        let key = self.api_key()?;
        let res = self
            .http
            .get(format!(
                "{}/v1beta/models/{}",
                self.base_url, self.models[0]
            ))
            .header("x-goog-api-key", key.expose())
            .send()
            .await
            .map_err(network_error)?;
        let status = res.status();
        let retry = retry_after(res.headers());
        if status.is_success() {
            return Ok(());
        }
        let body = res.text().await.map_err(network_error)?;
        Err(classify(status, &body, retry))
    }
}

#[async_trait]
impl AsrProvider for GeminiAsr {
    fn id(&self) -> &'static str {
        PROVIDER_ID
    }

    async fn transcribe(
        &self,
        chunk: &AudioChunk,
        language: &LangCode,
    ) -> Result<Vec<RawSegment>, ProviderError> {
        if !LANGUAGES.contains(&language.as_str()) {
            return Err(ProviderError::permanent(format!(
                "Gemini transcription is not set up for language {language:?}"
            )));
        }
        let key = self.api_key()?;
        let audio = tokio::fs::read(&chunk.path).await.map_err(|e| {
            ProviderError::permanent(format!("cannot read {}: {e}", chunk.path.display()))
        })?;
        let body = request_body(&audio, language);
        let mut last = None;
        for model in &self.models {
            match self.generate(model, &key, chunk, &body).await {
                Ok(transcript) => return Ok(to_segments(&transcript, chunk)),
                Err(Attempt::NextModel(e)) => {
                    warn!(%model, error = %e, "Gemini model unavailable; trying the next one");
                    // Report "busy, retry later" over "unknown model" when both happened.
                    if e.is_retryable() || !last.as_ref().is_some_and(ProviderError::is_retryable) {
                        last = Some(e);
                    }
                }
                Err(Attempt::Stop(e)) => return Err(e),
            }
        }
        Err(last.unwrap_or_else(|| ProviderError::permanent("no Gemini model configured")))
    }
}

/// Outcome of one model's failed request.
enum Attempt {
    /// Overloaded or unknown model: another model may work.
    NextModel(ProviderError),
    /// Bad key, bad audio, refusal: no model will do better.
    Stop(ProviderError),
}

impl GeminiAsr {
    async fn generate(
        &self,
        model: &str,
        key: &ApiKey,
        chunk: &AudioChunk,
        body: &serde_json::Value,
    ) -> Result<Transcript, Attempt> {
        let res = self
            .http
            .post(format!(
                "{}/v1beta/models/{model}:generateContent",
                self.base_url
            ))
            .header("x-goog-api-key", key.expose())
            .header("x-request-id", request_header(&chunk.request_id))
            .json(body)
            .send()
            .await
            .map_err(|e| Attempt::Stop(network_error(e)))?;

        let status = res.status();
        let retry = retry_after(res.headers());
        let text = res
            .text()
            .await
            .map_err(|e| Attempt::Stop(network_error(e)))?;
        if status != StatusCode::OK {
            let err = classify(status, &text, retry);
            let next = status == StatusCode::NOT_FOUND || err.is_retryable();
            return Err(if next {
                Attempt::NextModel(err)
            } else {
                Attempt::Stop(err)
            });
        }
        parse_response(&text).map_err(Attempt::Stop)
    }
}

// ---- Request --------------------------------------------------------------

fn language_name(lang: &LangCode) -> &str {
    match lang.as_str() {
        "en" => "English",
        other => other,
    }
}

fn request_body(wav: &[u8], language: &LangCode) -> serde_json::Value {
    let lang = language_name(language);
    let prompt = format!(
        "Transcribe the speech in this audio clip verbatim, in {lang}.\n\
Rules:\n\
- Write exactly what is said. Do not translate, summarize, correct or add anything.\n\
- If there is no intelligible speech, return an empty segments list.\n\
- Split at sentence boundaries or pauses.\n\
- start and end are seconds from the beginning of this clip."
    );
    json!({
        "contents": [{
            "parts": [
                { "text": prompt },
                { "inline_data": {
                    "mime_type": "audio/wav",
                    "data": base64::engine::general_purpose::STANDARD.encode(wav),
                } },
            ],
        }],
        "generationConfig": {
            "temperature": 0,
            "responseMimeType": "application/json",
            "responseSchema": {
                "type": "OBJECT",
                "properties": {
                    "segments": {
                        "type": "ARRAY",
                        "items": {
                            "type": "OBJECT",
                            "properties": {
                                "start": { "type": "NUMBER" },
                                "end": { "type": "NUMBER" },
                                "text": { "type": "STRING" },
                            },
                            "required": ["start", "end", "text"],
                        },
                    },
                },
                "required": ["segments"],
            },
        },
    })
}

// ---- Response parsing -----------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GenerateResponse {
    #[serde(default)]
    candidates: Vec<Candidate>,
    prompt_feedback: Option<PromptFeedback>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Candidate {
    content: Option<Content>,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Content {
    #[serde(default)]
    parts: Vec<TextPart>,
}

#[derive(Debug, Deserialize)]
struct TextPart {
    text: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PromptFeedback {
    block_reason: Option<String>,
}

/// What the model said: structured segments, or plain text if it ignored
/// the schema.
#[derive(Debug, PartialEq)]
enum Transcript {
    Segments(Vec<GeminiSegment>),
    Text(String),
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
struct GeminiSegment {
    #[serde(default)]
    start: Option<f64>,
    #[serde(default)]
    end: Option<f64>,
    #[serde(default)]
    text: String,
}

#[derive(Debug, Deserialize)]
struct SegmentList {
    #[serde(default)]
    segments: Vec<GeminiSegment>,
}

fn parse_response(body: &str) -> Result<Transcript, ProviderError> {
    let res: GenerateResponse = serde_json::from_str(body).map_err(|e| {
        warn!(error = %e, "unexpected Gemini response");
        ProviderError::permanent(format!("unexpected Gemini response: {e}"))
    })?;
    if let Some(reason) = res.prompt_feedback.and_then(|f| f.block_reason) {
        return Err(ProviderError::permanent(format!(
            "Gemini refused this audio ({reason})"
        )));
    }
    let Some(candidate) = res.candidates.into_iter().next() else {
        return Ok(Transcript::Segments(Vec::new()));
    };
    let text: String = candidate
        .content
        .map(|c| c.parts.into_iter().filter_map(|p| p.text).collect())
        .unwrap_or_default();
    let text = strip_fences(&text);
    if text.is_empty() {
        return match candidate.finish_reason.as_deref() {
            None | Some("STOP") => Ok(Transcript::Segments(Vec::new())),
            Some(reason) => Err(ProviderError::permanent(format!(
                "Gemini returned no transcript ({reason})"
            ))),
        };
    }
    Ok(match serde_json::from_str::<SegmentList>(text) {
        Ok(list) => Transcript::Segments(list.segments),
        // Degrade gracefully: keep the words, lose the timing.
        Err(_) => Transcript::Text(text.to_owned()),
    })
}

/// Removes a ```json … ``` wrapper some models add despite the schema.
fn strip_fences(text: &str) -> &str {
    let t = text.trim();
    let Some(inner) = t.strip_prefix("```") else {
        return t;
    };
    let inner = inner.strip_prefix("json").unwrap_or(inner);
    inner.strip_suffix("```").unwrap_or(inner).trim()
}

/// Maps segments (seconds from the chunk start) onto the recording clock,
/// in time order, dropping empty ones and clamping to the chunk.
fn to_segments(transcript: &Transcript, chunk: &AudioChunk) -> Vec<RawSegment> {
    let len = (chunk.end_ms - chunk.start_ms).max(0);
    let whole = |text: &str| RawSegment {
        start_ms: chunk.start_ms,
        end_ms: chunk.end_ms,
        text: text.to_owned(),
        confidence: None,
    };
    let segments = match transcript {
        Transcript::Text(t) => return vec![whole(t)],
        Transcript::Segments(s) => s,
    };
    let texts: Vec<&GeminiSegment> = segments
        .iter()
        .filter(|s| !s.text.trim().is_empty())
        .collect();
    let timed = texts
        .iter()
        .all(|s| matches!((s.start, s.end), (Some(a), Some(b)) if a.is_finite() && b.is_finite()));
    if !timed {
        // Unusable timing: one segment for the whole chunk.
        let joined = texts
            .iter()
            .map(|s| s.text.trim())
            .collect::<Vec<_>>()
            .join(" ");
        return if joined.is_empty() {
            Vec::new()
        } else {
            vec![whole(&joined)]
        };
    }
    let mut out: Vec<RawSegment> = texts
        .iter()
        .map(|s| {
            let ms = |v: Option<f64>| ((v.unwrap_or(0.0) * 1000.0).round() as i64).clamp(0, len);
            let start = ms(s.start);
            let end = ms(s.end).max(start);
            RawSegment {
                start_ms: chunk.start_ms + start,
                end_ms: chunk.start_ms + end,
                text: s.text.trim().to_owned(),
                confidence: None,
            }
        })
        .collect();
    out.sort_by_key(|s| s.start_ms);
    out
}

// ---- Error classification (docs/providers/gemini.md) -----------------------

#[derive(Debug, Deserialize)]
struct ErrorEnvelope {
    error: Option<ErrorBody>,
}

#[derive(Debug, Deserialize)]
struct ErrorBody {
    message: Option<String>,
    status: Option<String>,
}

fn classify(status: StatusCode, body: &str, retry_after: Option<Duration>) -> ProviderError {
    let (api_status, msg) = match serde_json::from_str::<ErrorEnvelope>(body) {
        Ok(ErrorEnvelope { error: Some(e) }) => (e.status, e.message.unwrap_or_default()),
        _ => (None, body.chars().take(200).collect()),
    };
    let detail = match (&api_status, msg.is_empty()) {
        (Some(s), false) => format!("{s}: {msg}"),
        (Some(s), true) => s.clone(),
        (None, _) => msg.clone(),
    };
    let describe = |what: &str| {
        if detail.is_empty() {
            format!("{what} (HTTP {})", status.as_u16())
        } else {
            format!("{what} (HTTP {}, {detail})", status.as_u16())
        }
    };
    // Google reports a bad key as 400 INVALID_ARGUMENT, not 401.
    let bad_key = body.contains("API_KEY_INVALID") || body.contains("API key not valid");
    match status.as_u16() {
        400 if bad_key => ProviderError::ActionRequired {
            kind: ActionKind::Auth,
            message: describe("the Gemini API key was rejected"),
        },
        401 | 403 => ProviderError::ActionRequired {
            kind: ActionKind::Auth,
            message: describe("the Gemini API key was rejected"),
        },
        408 | 429 | 500..=599 => ProviderError::Retryable {
            message: describe("Gemini is busy or over its quota"),
            retry_after,
        },
        _ => ProviderError::permanent(describe("request rejected")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(start_ms: i64, end_ms: i64) -> AudioChunk {
        AudioChunk {
            request_id: "job-1".into(),
            path: "x.wav".into(),
            start_ms,
            end_ms,
        }
    }

    fn reply(inner: &str) -> String {
        json!({
            "candidates": [{
                "content": { "parts": [{ "text": inner }], "role": "model" },
                "finishReason": "STOP",
            }],
        })
        .to_string()
    }

    #[test]
    fn segments_map_onto_the_recording_clock_in_order() {
        let body = reply(
            r#"{"segments":[{"start":4.2,"end":6.0,"text":" second "},
                {"start":0.5,"end":3.9,"text":"Good morning everyone."},
                {"start":7.0,"end":99.0,"text":"past the end"},
                {"start":8.0,"end":9.0,"text":"  "}]}"#,
        );
        let segs = to_segments(&parse_response(&body).unwrap(), &chunk(10_000, 20_000));
        let got: Vec<_> = segs
            .iter()
            .map(|s| (s.start_ms, s.end_ms, s.text.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                (10_500, 13_900, "Good morning everyone."),
                (14_200, 16_000, "second"),
                (17_000, 20_000, "past the end"),
            ]
        );
    }

    #[test]
    fn unusable_timing_or_plain_text_falls_back_to_the_chunk_span() {
        let missing =
            reply(r#"{"segments":[{"text":"Hello"},{"start":1,"end":2,"text":"there"}]}"#);
        let segs = to_segments(&parse_response(&missing).unwrap(), &chunk(0, 5_000));
        assert_eq!(segs.len(), 1);
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (0, 5_000));
        assert_eq!(segs[0].text, "Hello there");

        let plain = reply("Just words, no JSON.");
        let segs = to_segments(&parse_response(&plain).unwrap(), &chunk(0, 5_000));
        assert_eq!(segs[0].text, "Just words, no JSON.");

        let fenced =
            reply("```json\n{\"segments\":[{\"start\":0,\"end\":1,\"text\":\"Hi\"}]}\n```");
        let segs = to_segments(&parse_response(&fenced).unwrap(), &chunk(0, 5_000));
        assert_eq!((segs[0].end_ms, segs[0].text.as_str()), (1_000, "Hi"));
    }

    #[test]
    fn silence_and_refusals() {
        let empty = reply(r#"{"segments":[]}"#);
        assert!(to_segments(&parse_response(&empty).unwrap(), &chunk(0, 1)).is_empty());
        assert_eq!(
            parse_response(r#"{"candidates":[]}"#).unwrap(),
            Transcript::Segments(vec![])
        );
        let blocked = r#"{"promptFeedback":{"blockReason":"SAFETY"}}"#;
        assert!(matches!(
            parse_response(blocked),
            Err(ProviderError::Permanent { .. })
        ));
        let cut = r#"{"candidates":[{"finishReason":"RECITATION"}]}"#;
        assert!(matches!(
            parse_response(cut),
            Err(ProviderError::Permanent { .. })
        ));
    }

    #[test]
    fn classifies_errors() {
        let bad_key = r#"{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT","details":[{"reason":"API_KEY_INVALID"}]}}"#;
        let c = |s: u16, b: &str| classify(StatusCode::from_u16(s).unwrap(), b, None);
        assert!(matches!(
            c(400, bad_key),
            ProviderError::ActionRequired {
                kind: ActionKind::Auth,
                ..
            }
        ));
        assert!(matches!(
            c(403, r#"{"error":{"status":"PERMISSION_DENIED"}}"#),
            ProviderError::ActionRequired {
                kind: ActionKind::Auth,
                ..
            }
        ));
        for s in [429, 500, 503] {
            assert!(c(s, "{}").is_retryable(), "{s}");
        }
        let ProviderError::Permanent { message } = c(
            400,
            r#"{"error":{"message":"Unsupported MIME type","status":"INVALID_ARGUMENT"}}"#,
        ) else {
            panic!()
        };
        assert!(message.contains("INVALID_ARGUMENT"), "{message}");
        assert!(matches!(c(404, "{}"), ProviderError::Permanent { .. }));
    }

    #[test]
    fn only_configured_languages_are_sent() {
        let body = request_body(b"RIFF", &LangCode::new("en").unwrap());
        let prompt = body["contents"][0]["parts"][0]["text"].as_str().unwrap();
        assert!(prompt.contains("English"), "{prompt}");
        assert_eq!(
            body["contents"][0]["parts"][1]["inline_data"]["data"],
            "UklGRg=="
        );
    }
}
