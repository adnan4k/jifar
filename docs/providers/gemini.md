# Google Gemini (English transcription)

Added 2026-12-06 (SPEC D5, FR-TRN-01b). Addis Scribe has no English, so
English meetings (`meeting.language = "en"`) are transcribed by Gemini.
Code: `crates/jifar-providers/src/gemini.rs`; routing in `router.rs`.

## API

- `POST https://generativelanguage.googleapis.com/v1beta/models/<model>:generateContent`
- Auth: `x-goog-api-key: <key>` (never in the URL). Keyring account `jifar/gemini`.
- Model: `gemini-3.8-flash` (`DEFAULT_MODEL`), then `FALLBACK_MODELS`
  (`gemini-3.6-flash`, `gemini-3.5-flash`, `gemini-3.5-flash-lite`). A model
  that answers 429/5xx (e.g. 503 "experiencing high demand", seen live on
  2026-12-06) or 404 (unknown ID) is skipped for that chunk and the next is
  tried; if all fail the chunk is `Retryable`. The fallback IDs come from
  Google's model list but were not checked against a live key. Change them
  in one place if Google renames or retires a model. `generateContent` is labelled "legacy" since
  the Interactions API went GA (June 2026) but remains fully supported.
- Body: a text prompt plus the chunk WAV as `inline_data` (`audio/wav`,
  base64). VAD chunks are seconds long, far below the inline size limit.
- `generationConfig`: `temperature: 0`, `responseMimeType: application/json`
  and a `responseSchema` of `{segments: [{start, end, text}]}`, seconds from
  the chunk start.
- Key check (Settings "Test"): `GET /v1beta/models/<model>`. Free. Gemini has
  no balance endpoint, so the test shows "Key works." without a balance.

## Output handling

Provider output is untrusted (SPEC §6.5):

- Timestamps are approximate. They are clamped to the chunk and sorted.
- Missing or non-numeric timestamps: the chunk's text becomes one segment
  spanning the chunk.
- Non-JSON text (or JSON in a code fence): fences are stripped; plain text
  becomes one segment for the chunk.
- `promptFeedback.blockReason`, or an empty answer with a finish reason other
  than `STOP`: `Permanent` for that chunk.
- No candidates, or `{"segments": []}`: no speech.

## Errors

| Response | Class |
| --- | --- |
| 400 with `API_KEY_INVALID` / "API key not valid" | `ActionRequired(Auth)` |
| 401, 403 (`PERMISSION_DENIED`, API not enabled) | `ActionRequired(Auth)` |
| 408, 429 (`RESOURCE_EXHAUSTED`, incl. free-tier quota), 5xx | `Retryable` (honours `Retry-After`) |
| other 4xx (bad request, unknown model) | `Permanent` |
| no key saved | `ActionRequired(Auth)`, the UI asks for a Gemini key |

## Caveats

- **No idempotency key.** A retried chunk may be billed twice. Chunks are
  short and cheap, so this is accepted.
- **Data leaves the machine** to Google for English meetings. Settings says
  so (FR-PRV-03). Retention depends on the user's Gemini plan (free-tier
  data may be used by Google to improve products); check before using it for
  sensitive meetings.
- One language per meeting. Code-switching (Oromo + English in one meeting)
  is not handled by either provider.

## Tests

`crates/jifar-providers/tests/gemini.rs`: contract tests against a mock
server, plus a live test (`JIFAR_LIVE_TESTS=1`, `GEMINI_API_KEY` or the
keyring entry, `JIFAR_LIVE_WAV_EN=<16 kHz English WAV>`).
