//! Text-only background speech over the Gemini Interactions event stream.

use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderValue};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde_json::{Value, json};

use super::super::session::{ANNOUNCEMENT_LIMIT, Speech};
use crate::Result;

const ENDPOINT: &str = "https://generativelanguage.googleapis.com/v1beta/interactions";
const INVALID: &str = "invalid Gemini speech stream";
// Allow multi-second base64 24 kHz PCM audio chunks in a single SSE event.
const MAX_EVENT: usize = 512 * 1024;
// Ninety seconds at 24 kHz mono, including base64 and event metadata.
const MAX_STREAM: usize = 8 * 1024 * 1024;

pub(in crate::voice) struct Tts(Response);

fn request(client: &Client, key: HeaderValue, text: &str) -> RequestBuilder {
    let body = json!({
        "model": "gemini-3.8-flash-lite-tts",
        "store": false,
        "stream": true,
        "input": [{"type":"user_input","content":[
            {"type":"text","text":text}
        ]}],
        "response_format": {"type":"audio","mime_type":"audio/l16"},
        "generation_config": {"speech_config":[{"voice":"Fola","language":"fr"}]}
    });
    client
        .post(ENDPOINT)
        .header("x-goog-api-key", key)
        .header(ACCEPT, "text/event-stream")
        .header(CONTENT_TYPE, "application/json")
        .timeout(ANNOUNCEMENT_LIMIT)
        .body(body.to_string())
}

pub(in crate::voice) async fn read_aloud(
    client: &Client,
    credentials: &super::Credentials,
    text: &str,
) -> Result<Tts> {
    let response = request(client, credentials.get().await?, text)
        .send()
        .await
        .map_err(|_| "could not connect to Gemini speech")?;
    Ok(Tts(response))
}

impl Speech for Tts {
    async fn stream(self, mut emit: impl AsyncFnMut(Vec<i16>) -> Result<()>) -> Result<()> {
        let mut response = self.0;
        let mime = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next());
        if response.status() != StatusCode::OK || mime != Some("text/event-stream") {
            return Err("Gemini speech request failed".into());
        }
        let mut frame = Vec::new();
        let mut remaining = MAX_STREAM;
        let mut received = false;
        while let Some(bytes) = response.chunk().await.map_err(|_| INVALID)? {
            remaining = remaining.checked_sub(bytes.len()).ok_or(INVALID)?;
            for part in bytes.split_inclusive(|&byte| byte == b'\n') {
                let Some(event) = record(&mut frame, part)? else {
                    continue;
                };
                match event["event_type"].as_str() {
                    Some("step.delta") => {
                        let delta = &event["delta"];
                        if delta["type"] != "audio"
                            || delta["mime_type"] != "audio/l16"
                            || delta["sample_rate"] != 24_000
                            || delta["channels"] != 1
                        {
                            return Err(INVALID.into());
                        }
                        emit(super::samples(delta)?).await?;
                        received = true;
                    }
                    Some("interaction.completed")
                        if received && event["interaction"]["status"] == "completed" =>
                    {
                        return Ok(());
                    }
                    Some(
                        "interaction.created"
                        | "interaction.status_update"
                        | "step.start"
                        | "step.stop",
                    ) => {}
                    _ => return Err(INVALID.into()),
                }
            }
        }
        Err("incomplete Gemini speech stream".into())
    }
}

// HTTP chunks can split a line anywhere or contain several SSE events.
// Accept standard SSE comments, id/retry fields, and multi-line data blocks.
fn record(frame: &mut Vec<u8>, part: &[u8]) -> Result<Option<Value>> {
    if part.len() > MAX_EVENT - frame.len() {
        return Err(INVALID.into());
    }
    frame.extend_from_slice(part);
    if !frame.ends_with(b"\n\n") && !frame.ends_with(b"\n\r\n") {
        return Ok(None);
    }
    let text = std::str::from_utf8(frame).map_err(|_| INVALID)?;
    let mut kind: Option<&str> = None;
    let mut data = String::new();
    let mut has_data = false;
    for line in text.lines() {
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        let (field, value) = line.split_once(':').ok_or(INVALID)?;
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => {
                let name = value.trim();
                kind = (!name.is_empty()).then_some(name);
            }
            "data" => {
                if has_data {
                    data.push('\n');
                }
                data.push_str(value);
                has_data = true;
            }
            "id" | "retry" => {}
            _ => return Err(INVALID.into()),
        }
    }
    if !has_data {
        frame.clear();
        return Ok(None);
    }
    let event: Value = serde_json::from_str(&data).map_err(|_| INVALID)?;
    let event_type = event["event_type"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(INVALID)?;
    if kind.is_some_and(|expected| expected != event_type) {
        return Err(INVALID.into());
    }
    frame.clear();
    Ok(Some(event))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::http;

    const AUDIO: &str = concat!(
        "event: step.delta\r\n",
        r#"data: {"event_type":"step.delta","index":0,"delta":{"type":"audio","mime_type":"audio/l16","sample_rate":24000,"channels":1,"data":"AQD//w=="}}"#,
        "\r\n\r\n"
    );
    const END: &str = concat!(
        "event: interaction.completed\n",
        r#"data: {"event_type":"interaction.completed","interaction":{"status":"completed"}}"#,
        "\n\n"
    );

    #[test]
    fn synthesis_uses_one_text_input_and_a_sensitive_header() -> Result<()> {
        let client = super::super::client()?;
        let key = super::super::api_key(b"redaction-fixture")?;
        let request = request(
            &client,
            key,
            "Réponse de Codex. Dis \"oui\" et lance le test. Pourquoi ?",
        )
        .build()?;
        assert_eq!(request.method(), http::Method::POST);
        assert_eq!(request.url().as_str(), ENDPOINT);
        assert_eq!(request.timeout(), Some(&ANNOUNCEMENT_LIMIT));
        assert!(request.headers()["x-goog-api-key"].is_sensitive());
        assert!(!format!("{request:?}").contains("redaction-fixture"));
        let body: Value = serde_json::from_slice(request.body().unwrap().as_bytes().unwrap())?;
        assert_eq!(body["model"], "gemini-3.8-flash-lite-tts");
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
        assert_eq!(
            body["input"],
            json!([{"type":"user_input","content":[
                {"type":"text","text":"Réponse de Codex. Dis \"oui\" et lance le test. Pourquoi ?"}
            ]}])
        );
        assert_eq!(
            body["response_format"],
            json!({"type":"audio","mime_type":"audio/l16"})
        );
        assert_eq!(
            body["generation_config"]["speech_config"],
            json!([{"voice":"Fola","language":"fr"}])
        );
        assert!(body.get("tools").is_none());
        Ok(())
    }

    #[test]
    fn events_are_independent_of_http_chunk_boundaries() -> Result<()> {
        let stream = format!("{AUDIO}{AUDIO}{END}");
        for size in [1, 23, stream.len()] {
            let mut frame = Vec::new();
            let mut kinds = Vec::new();
            for bytes in stream.as_bytes().chunks(size) {
                for part in bytes.split_inclusive(|&byte| byte == b'\n') {
                    if let Some(event) = record(&mut frame, part)? {
                        kinds.push(event["event_type"].as_str().unwrap().to_owned());
                    }
                }
            }
            assert_eq!(kinds, ["step.delta", "step.delta", "interaction.completed"]);
            assert_eq!(frame, Vec::<u8>::new());
        }
        let mut frame = vec![b' '; MAX_EVENT];
        assert!(record(&mut frame, b"x").is_err());

        // Accept SSE keep-alive comments, id/retry fields, data-only frames,
        // multi-line data blocks, and >64 KiB audio chunks.
        let big_pcm = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            vec![0u8; 72 * 1024],
        );
        let rich = format!(
            concat!(
                ": keep-alive: ping\n\n",
                "id: 1\nretry: 3000\ndata:{{\"event_type\":\"step.delta\",\"delta\":{{\"type\":\"audio\",\"mime_type\":\"audio/l16\",\"sample_rate\":24000,\"channels\":1,\"data\":\"{}\"}}}}\nevent: step.delta\n\r\n",
                "event:\n",
                "data: {{\"event_type\":\"interaction.completed\",\n",
                "data: \"interaction\":{{\"status\":\"completed\"}}}}\n\n"
            ),
            big_pcm
        );
        assert!(rich.len() > 64 * 1024);
        let mut frame = Vec::new();
        let mut kinds = Vec::new();
        for part in rich.as_bytes().split_inclusive(|&byte| byte == b'\n') {
            if let Some(event) = record(&mut frame, part)? {
                kinds.push(event["event_type"].as_str().unwrap().to_owned());
            }
        }
        assert_eq!(kinds, ["step.delta", "interaction.completed"]);

        for bad in [
            "event: other\ndata: {\"event_type\":\"step.delta\"}\n\n",
            "unknown: field\ndata: {\"event_type\":\"step.delta\"}\n\n",
        ] {
            let mut frame = Vec::new();
            assert!(record(&mut frame, bad.as_bytes()).is_err(), "{bad}");
        }
        Ok(())
    }

    fn stream(code: u16, body: String) -> Result<Tts> {
        let response = http::Response::builder()
            .status(code)
            .header(CONTENT_TYPE, "text/event-stream; charset=utf-8")
            .body(body)?;
        Ok(Tts(response.into()))
    }

    #[tokio::test]
    async fn only_complete_mono_pcm_responses_succeed() -> Result<()> {
        let mut blocks = Vec::new();
        stream(200, format!("{AUDIO}{AUDIO}{END}"))?
            .stream(async |pcm| {
                blocks.push(pcm);
                Ok(())
            })
            .await?;
        assert_eq!(blocks, [[1, -1], [1, -1]]);
        for (code, body) in [
            (429, format!("{AUDIO}{END}")),
            (200, END.to_owned()),
            (
                200,
                "event: error\ndata: {\"event_type\":\"error\",\"message\":\"private\"}\n\n".into(),
            ),
            (200, format!("{AUDIO}{END}").replace("24000", "16000")),
            (
                200,
                format!("{AUDIO}{END}").replace("channels\":1", "channels\":2"),
            ),
            (200, format!("{AUDIO}{END}").replace("AQD//w==", "AA==")),
            (
                200,
                format!("{AUDIO}{END}").replace("audio/l16", "audio/mp3"),
            ),
        ] {
            let failure = stream(code, body)?
                .stream(async |_| panic!("unexpected audio"))
                .await;
            assert!(!format!("{:?}", failure.unwrap_err()).contains("private"));
        }
        // A transport failure after the first samples must not replay them.
        let mut partial = Vec::new();
        let result = stream(200, AUDIO.into())?
            .stream(async |pcm| {
                partial.push(pcm);
                Ok(())
            })
            .await;
        assert!(result.is_err());
        assert_eq!(partial, [[1, -1]]);
        Ok(())
    }
}
