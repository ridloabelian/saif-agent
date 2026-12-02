use crate::registry::{ToolContext, ToolError};
use base64::Engine;
use futures_util::StreamExt;
use reqwest::Client;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;

pub const TTS_RESPONSE_BODY_LIMIT_BYTES: usize = 16 * 1024 * 1024; // 16 MiB cap (`tts_tool_providers.py`)
pub const DEFAULT_XAI_SPEED_MIN: f64 = 0.7;
pub const DEFAULT_XAI_SPEED_MAX: f64 = 1.5;

/// Matches `tools/tts_tool_providers.py:_tts_response_format_from_path`.
pub fn tts_response_format_from_path(output_path: &str) -> &'static str {
    if output_path.ends_with(".ogg") {
        "opus"
    } else if output_path.ends_with(".wav") {
        "wav"
    } else if output_path.ends_with(".flac") {
        "flac"
    } else {
        "mp3"
    }
}

/// Wrap raw linear PCM samples in a 44-byte RIFF/WAVE header (`_wrap_pcm_as_wav`).
pub fn wrap_pcm_as_wav(
    pcm: &[u8],
    sample_rate: u32,
    channels: u16,
    bits_per_sample: u16,
) -> Vec<u8> {
    let data_len = u32::try_from(pcm.len()).unwrap_or(u32::MAX - 36);
    let byte_rate = sample_rate
        .saturating_mul(u32::from(channels))
        .saturating_mul(u32::from(bits_per_sample))
        / 8;
    let block_align = channels.saturating_mul(bits_per_sample) / 8;

    let mut wav = Vec::with_capacity(44 + pcm.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36u32.saturating_add(data_len)).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&channels.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&bits_per_sample.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(&pcm[..data_len as usize]);
    wav
}

pub fn enforce_byte_limit(bytes: &[u8], limit: usize, label: &str) -> Result<(), ToolError> {
    if bytes.len() > limit {
        return Err(ToolError::Execution(format!(
            "{label} response exceeded {limit} byte limit ({} bytes)",
            bytes.len()
        )));
    }
    Ok(())
}

pub async fn read_bounded_bytes(
    resp: reqwest::Response,
    limit: usize,
    label: &str,
) -> Result<Vec<u8>, ToolError> {
    let mut stream = resp.bytes_stream();
    let mut out = Vec::new();
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|e| ToolError::Execution(format!("{label} stream: {e}")))?;
        if out.len().saturating_add(chunk.len()) > limit {
            return Err(ToolError::Execution(format!(
                "{label} response exceeded {limit} byte cap"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn resolve_output_path(ctx: &ToolContext, raw: &str) -> PathBuf {
    let p = PathBuf::from(raw);
    if p.is_absolute() {
        p
    } else {
        ctx.cwd.join(p)
    }
}

pub async fn handle_text_to_speech(args: &Value, ctx: &ToolContext) -> Result<String, ToolError> {
    let text = args
        .get("text")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ToolError::InvalidArgs("missing 'text'".to_string()))?;
    let provider = args
        .get("provider")
        .and_then(|v| v.as_str())
        .unwrap_or("openai")
        .to_ascii_lowercase();
    let out_raw = args
        .get("output_path")
        .and_then(|v| v.as_str())
        .unwrap_or("speech.mp3");
    let format = tts_response_format_from_path(out_raw);
    let out_path = resolve_output_path(ctx, out_raw);
    let base_override = args.get("api_base_url").and_then(|v| v.as_str());

    let client = Client::new();
    let bytes: Vec<u8> = match provider.as_str() {
        "openai" | "xai" => {
            let env_var = if provider == "xai" {
                "XAI_API_KEY"
            } else {
                "OPENAI_API_KEY"
            };
            let key = ctx.profile.secrets.get_secret(env_var).ok_or_else(|| {
                ToolError::Execution(format!("{env_var} not set for TTS provider '{provider}'"))
            })?;
            let base = base_override.unwrap_or(if provider == "xai" {
                "https://api.x.ai/v1"
            } else {
                "https://api.openai.com/v1"
            });
            let speed = args
                .get("speed")
                .and_then(|v| v.as_f64())
                .map(|s| s.clamp(DEFAULT_XAI_SPEED_MIN, DEFAULT_XAI_SPEED_MAX));
            let mut body = json!({
                "model": args.get("model").and_then(|v| v.as_str()).unwrap_or("gpt-4o-mini-tts"),
                "input": text,
                "voice": args.get("voice").and_then(|v| v.as_str()).unwrap_or(if provider == "xai" { "eve" } else { "alloy" }),
                "response_format": format,
            });
            if let Some(sp) = speed {
                body["speed"] = json!(sp);
            }
            let resp = client
                .post(format!("{}/audio/speech", base.trim_end_matches('/')))
                .bearer_auth(key)
                .json(&body)
                .send()
                .await
                .map_err(|e| ToolError::Execution(e.to_string()))?;
            if !resp.status().is_success() {
                let code = resp.status();
                let err_txt = resp.text().await.unwrap_or_default();
                return Err(ToolError::Execution(format!(
                    "TTS {provider} HTTP {code}: {err_txt}"
                )));
            }
            read_bounded_bytes(resp, TTS_RESPONSE_BODY_LIMIT_BYTES, &provider).await?
        }
        "elevenlabs" => {
            let key = ctx
                .profile
                .secrets
                .get_secret("ELEVENLABS_API_KEY")
                .ok_or_else(|| ToolError::Execution("ELEVENLABS_API_KEY not set".to_string()))?;
            let voice = args
                .get("voice")
                .and_then(|v| v.as_str())
                .unwrap_or("pNInz6obpgDQGcFmaJgB");
            let base = base_override.unwrap_or("https://api.elevenlabs.io/v1");
            let resp = client
                .post(format!(
                    "{}/text-to-speech/{voice}",
                    base.trim_end_matches('/')
                ))
                .header("xi-api-key", key)
                .json(&json!({
                    "text": text,
                    "model_id": args.get("model").and_then(|v| v.as_str()).unwrap_or("eleven_multilingual_v2")
                }))
                .send()
                .await
                .map_err(|e| ToolError::Execution(e.to_string()))?;
            if !resp.status().is_success() {
                return Err(ToolError::Execution(format!(
                    "ElevenLabs HTTP {}",
                    resp.status()
                )));
            }
            read_bounded_bytes(resp, TTS_RESPONSE_BODY_LIMIT_BYTES, "elevenlabs").await?
        }
        "gemini" => {
            let key = ctx
                .profile
                .secrets
                .get_secret("GEMINI_API_KEY")
                .ok_or_else(|| ToolError::Execution("GEMINI_API_KEY not set".to_string()))?;
            let base = base_override.unwrap_or("https://generativelanguage.googleapis.com/v1beta");
            let model = args
                .get("model")
                .and_then(|v| v.as_str())
                .unwrap_or("gemini-2.5-flash-preview-tts");
            let resp = client
                .post(format!(
                    "{}/models/{model}:generateContent",
                    base.trim_end_matches('/')
                ))
                .header("x-goog-api-key", key)
                .json(&json!({
                    "contents": [{ "parts": [{ "text": text }] }],
                    "generationConfig": { "responseModalities": ["AUDIO"] }
                }))
                .send()
                .await
                .map_err(|e| ToolError::Execution(e.to_string()))?;
            if !resp.status().is_success() {
                return Err(ToolError::Execution(format!(
                    "Gemini TTS HTTP {}",
                    resp.status()
                )));
            }
            let raw = read_bounded_bytes(resp, TTS_RESPONSE_BODY_LIMIT_BYTES, "gemini").await?;
            let v: Value = serde_json::from_slice(&raw)
                .map_err(|e| ToolError::Execution(format!("gemini JSON: {e}")))?;
            let b64 = v
                .pointer("/candidates/0/content/parts/0/inlineData/data")
                .and_then(|x| x.as_str())
                .ok_or_else(|| {
                    ToolError::Execution("missing inlineData audio in Gemini response".to_string())
                })?;
            let pcm = base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|e| ToolError::Execution(format!("base64 decode: {e}")))?;
            wrap_pcm_as_wav(&pcm, 24_000, 1, 16)
        }
        "minimax" | "mistral" | "edge" => {
            return Err(ToolError::Execution(format!(
                "TTS provider '{provider}' requires configured endpoint credentials or sidecar"
            )));
        }
        other => {
            return Err(ToolError::InvalidArgs(format!(
                "unsupported TTS provider '{other}'"
            )))
        }
    };

    enforce_byte_limit(&bytes, TTS_RESPONSE_BODY_LIMIT_BYTES, "tts")?;
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent).map_err(|e| ToolError::Execution(e.to_string()))?;
    }
    fs::write(&out_path, &bytes).map_err(|e| ToolError::Execution(e.to_string()))?;

    Ok(json!({
        "success": true,
        "provider": provider,
        "path": out_path.display().to_string(),
        "format": format,
        "bytes": bytes.len()
    })
    .to_string())
}

/// Strip characters that would break out of a quoted `Content-Disposition` parameter.
fn sanitize_form_filename(raw: &str) -> String {
    raw.chars()
        .map(|c| match c {
            '"' | '\\' | '\r' | '\n' | '\0' => '_',
            other => other,
        })
        .collect()
}

fn audio_content_type(filename: &str) -> &'static str {
    let lower = filename.to_ascii_lowercase();
    match lower.rsplit('.').next() {
        Some("mp3") | Some("mpga") | Some("mpeg") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("ogg") | Some("oga") | Some("opus") => "audio/ogg",
        Some("flac") => "audio/flac",
        Some("m4a") | Some("mp4") => "audio/mp4",
        Some("webm") => "audio/webm",
        _ => "application/octet-stream",
    }
}

/// Build a genuine RFC 7578 `multipart/form-data` body: text `fields` first, then one binary
/// file part. Every part is delimited by `--boundary` with CRLF line endings and the body is
/// terminated by `--boundary--`.
pub fn build_multipart_form(
    boundary: &str,
    fields: &[(&str, &str)],
    file_field: &str,
    filename: &str,
    file_content_type: &str,
    file_bytes: &[u8],
) -> Vec<u8> {
    let mut body: Vec<u8> = Vec::with_capacity(file_bytes.len() + 512);
    for (name, value) in fields {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"{}\"\r\n\r\n",
                sanitize_form_filename(name)
            )
            .as_bytes(),
        );
        body.extend_from_slice(value.as_bytes());
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\n",
            sanitize_form_filename(file_field),
            sanitize_form_filename(filename)
        )
        .as_bytes(),
    );
    body.extend_from_slice(format!("Content-Type: {file_content_type}\r\n\r\n").as_bytes());
    body.extend_from_slice(file_bytes);
    body.extend_from_slice(b"\r\n");
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}

pub async fn handle_speech_to_text(args: &Value, ctx: &ToolContext) -> Result<String, ToolError> {
    let audio_path = args
        .get("audio_path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ToolError::InvalidArgs("missing 'audio_path'".to_string()))?;
    let resolved = resolve_output_path(ctx, audio_path);
    let raw_bytes = fs::read(&resolved).map_err(|e| {
        ToolError::Execution(format!("cannot read audio '{}': {e}", resolved.display()))
    })?;
    let key = ctx
        .profile
        .secrets
        .get_secret("OPENAI_API_KEY")
        .ok_or_else(|| ToolError::Execution("OPENAI_API_KEY not set for STT".to_string()))?;
    let base = args
        .get("api_base_url")
        .and_then(|v| v.as_str())
        .unwrap_or("https://api.openai.com/v1");
    let filename = resolved
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("audio.wav");
    let model = args
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("whisper-1");
    let mut fields: Vec<(&str, &str)> = vec![("model", model)];
    if let Some(lang) = args.get("language").and_then(|v| v.as_str()) {
        fields.push(("language", lang));
    }
    let boundary = format!("saif-stt-{}", uuid::Uuid::new_v4().simple());
    let form = build_multipart_form(
        &boundary,
        &fields,
        "file",
        filename,
        audio_content_type(filename),
        &raw_bytes,
    );
    let resp = Client::new()
        .post(format!(
            "{}/audio/transcriptions",
            base.trim_end_matches('/')
        ))
        .bearer_auth(key)
        .header(
            reqwest::header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(form)
        .send()
        .await
        .map_err(|e| ToolError::Execution(e.to_string()))?;
    let status = resp.status();
    let v: Value = resp
        .json()
        .await
        .map_err(|e| ToolError::Execution(format!("STT JSON: {e}")))?;
    if !status.is_success() {
        return Err(ToolError::Execution(format!("STT HTTP {status}: {v}")));
    }
    Ok(json!({
        "success": true,
        "text": v.get("text").and_then(|t| t.as_str()).unwrap_or("")
    })
    .to_string())
}

pub async fn handle_image_generate(args: &Value, ctx: &ToolContext) -> Result<String, ToolError> {
    let prompt = args
        .get("prompt")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ToolError::InvalidArgs("missing 'prompt'".to_string()))?;
    let key = ctx
        .profile
        .secrets
        .get_secret("OPENAI_API_KEY")
        .or_else(|| ctx.profile.secrets.get_secret("OPENROUTER_API_KEY"))
        .ok_or_else(|| ToolError::Execution("missing image generation API key".to_string()))?;
    let base = args
        .get("api_base_url")
        .and_then(|v| v.as_str())
        .unwrap_or("https://api.openai.com/v1");
    let resp = Client::new()
        .post(format!("{}/images/generations", base.trim_end_matches('/')))
        .bearer_auth(key)
        .json(&json!({
            "model": args.get("model").and_then(|v| v.as_str()).unwrap_or("gpt-image-1"),
            "prompt": prompt,
            "size": args.get("size").and_then(|v| v.as_str()).unwrap_or("1024x1024")
        }))
        .send()
        .await
        .map_err(|e| ToolError::Execution(e.to_string()))?;
    let status = resp.status();
    let v: Value = resp
        .json()
        .await
        .map_err(|e| ToolError::Execution(format!("image_generate JSON: {e}")))?;
    if !status.is_success() {
        return Err(ToolError::Execution(format!(
            "image_generate HTTP {status}: {v}"
        )));
    }
    if let (Some(out_raw), Some(b64)) = (
        args.get("output_path").and_then(|x| x.as_str()),
        v.pointer("/data/0/b64_json").and_then(|x| x.as_str()),
    ) {
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| ToolError::Execution(format!("image base64: {e}")))?;
        let out_path = resolve_output_path(ctx, out_raw);
        if let Some(parent) = out_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(&out_path, &decoded).map_err(|e| ToolError::Execution(e.to_string()))?;
        return Ok(json!({
            "success": true,
            "path": out_path.display().to_string(),
            "bytes": decoded.len()
        })
        .to_string());
    }
    Ok(
        json!({ "success": true, "data": v.get("data").cloned().unwrap_or(Value::Null) })
            .to_string(),
    )
}

pub async fn handle_video_generate(args: &Value, ctx: &ToolContext) -> Result<String, ToolError> {
    let prompt = args
        .get("prompt")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ToolError::InvalidArgs("missing 'prompt'".to_string()))?;
    let key = ctx
        .profile
        .secrets
        .get_secret("XAI_API_KEY")
        .or_else(|| ctx.profile.secrets.get_secret("OPENAI_API_KEY"))
        .ok_or_else(|| ToolError::Execution("missing XAI_API_KEY/OPENAI_API_KEY".to_string()))?;
    let base = args
        .get("api_base_url")
        .and_then(|v| v.as_str())
        .unwrap_or("https://api.x.ai/v1");
    let resp = Client::new()
        .post(format!("{}/videos/generations", base.trim_end_matches('/')))
        .bearer_auth(key)
        .json(&json!({
            "model": args.get("model").and_then(|v| v.as_str()).unwrap_or("grok-imagine-video"),
            "prompt": prompt
        }))
        .send()
        .await
        .map_err(|e| ToolError::Execution(e.to_string()))?;
    let status = resp.status();
    let v: Value = resp
        .json()
        .await
        .map_err(|e| ToolError::Execution(format!("video_generate JSON: {e}")))?;
    if !status.is_success() {
        return Err(ToolError::Execution(format!(
            "video_generate HTTP {status}: {v}"
        )));
    }
    Ok(json!({ "success": true, "result": v }).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::test_ctx_with_env;
    use saif_config::SaifConfig;
    use std::sync::{Arc, Mutex};
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
        hay.windows(needle.len()).position(|w| w == needle)
    }

    #[test]
    fn multipart_form_matches_rfc7578_wire_format() {
        let audio = [0u8, 1, 2, 255, b'\r', b'\n', 7];
        let body = build_multipart_form(
            "BOUNDARY123",
            &[("model", "whisper-1"), ("language", "id")],
            "file",
            "clip \"x\".wav",
            "audio/wav",
            &audio,
        );
        let mut expected: Vec<u8> = Vec::new();
        expected.extend_from_slice(
            b"--BOUNDARY123\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nwhisper-1\r\n",
        );
        expected.extend_from_slice(
            b"--BOUNDARY123\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\nid\r\n",
        );
        expected.extend_from_slice(
            b"--BOUNDARY123\r\nContent-Disposition: form-data; name=\"file\"; filename=\"clip _x_.wav\"\r\nContent-Type: audio/wav\r\n\r\n",
        );
        expected.extend_from_slice(&audio);
        expected.extend_from_slice(b"\r\n--BOUNDARY123--\r\n");
        assert_eq!(body, expected);
        assert!(find(&body, b"audio_base64").is_none());
    }

    #[test]
    fn audio_content_types_cover_common_extensions() {
        assert_eq!(audio_content_type("a.MP3"), "audio/mpeg");
        assert_eq!(audio_content_type("a.wav"), "audio/wav");
        assert_eq!(audio_content_type("a.bin"), "application/octet-stream");
    }

    #[tokio::test]
    async fn speech_to_text_posts_real_multipart_to_transcriptions_endpoint() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let cap = Arc::clone(&captured);
        tokio::spawn(async move {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                let n = sock.read(&mut tmp).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
                if let Some(h) = find(&buf, b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..h]).to_ascii_lowercase();
                    let len = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if buf.len() >= h + 4 + len {
                        break;
                    }
                }
            }
            *cap.lock().unwrap() = buf;
            let body = r#"{"text":"hello transcript"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        });

        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx_with_env(
            tmp.path(),
            false,
            SaifConfig::default(),
            "OPENAI_API_KEY=sk-test-stt-key-0000\n",
        );
        fs::write(ctx.cwd.join("clip.wav"), b"RIFFfakewavdata").unwrap();
        let out = handle_speech_to_text(
            &json!({ "audio_path": "clip.wav", "api_base_url": format!("http://{addr}/v1") }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(out.contains("hello transcript"), "{out}");

        let raw = captured.lock().unwrap().clone();
        let text = String::from_utf8_lossy(&raw).to_string();
        let lower = text.to_ascii_lowercase();
        assert!(text.starts_with("POST /v1/audio/transcriptions"), "{text}");
        assert!(lower.contains("content-type: multipart/form-data; boundary=saif-stt-"));
        assert!(lower.contains("authorization: bearer sk-test-stt-key-0000"));
        assert!(text.contains("Content-Disposition: form-data; name=\"model\"\r\n\r\nwhisper-1"));
        assert!(text.contains("name=\"file\"; filename=\"clip.wav\""));
        assert!(text.contains("RIFFfakewavdata"));
        assert!(!text.contains("audio_base64"));
    }
}
