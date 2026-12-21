//! Gemini Live Interactions over a single WebSocket per physical press.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use security_framework::passwords::{PasswordOptions, generic_password};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;
use tokio_tungstenite::tungstenite::{
    Message, client::IntoClientRequest, handshake::client::Request, http::HeaderValue,
    protocol::WebSocketConfig,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async_with_config};

use super::{Incoming, Outgoing, Provider};
use crate::Result;

pub(super) const NOTICE: &str =
    "Voice test sends your held-key audio to Google. No work will be started.";

const ENDPOINT: &str = "wss://generativelanguage.googleapis.com/v1beta/interactions/live";
const TEST_TOOL: &str = "test_orbe";
const INVALID: &str = "invalid Gemini Live event";
const CLOSED: &str = "Gemini Live connection closed";
// Four seconds of base64-encoded 24 kHz mono PCM per frame, plus JSON overhead.
const MAX_FRAME: usize = 256 * 1024;
const MAX_TRANSCRIPT: usize = 64 * 1024;

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub(super) struct Gemini {
    socket: Socket,
    pending: std::vec::IntoIter<Value>,
    user: Option<Transcript>,
    responded: bool,
}

struct Transcript {
    id: String,
    text: String,
}

fn request(key: &[u8]) -> Result<Request> {
    if key.is_empty() || key.len() > 4096 || !key.iter().all(u8::is_ascii_graphic) {
        return Err("invalid Gemini API key in Keychain".into());
    }
    let mut header = HeaderValue::from_bytes(key)?;
    // This redacts HTTP Debug output. Keep tungstenite tracing disabled too,
    // since it can log the serialized handshake and raw audio frames.
    header.set_sensitive(true);
    let mut request = ENDPOINT.into_client_request()?;
    request.headers_mut().insert("x-goog-api-key", header);
    Ok(request)
}

async fn credentials() -> Result<Request> {
    // A native Keychain prompt can outlive a canceled connect. Keep the permit
    // inside the blocking operation so another press cannot stack prompts.
    static LOOKUP: Semaphore = Semaphore::const_new(1);
    let permit = LOOKUP.try_acquire().map_err(|_| "Keychain is still busy")?;
    let key = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        generic_password(PasswordOptions::new_generic_password("orbe", "gemini"))
    })
    .await
    .map_err(|_| "Keychain lookup failed")?
    .map_err(|_| "cannot read Gemini API key from Keychain (orbe / gemini)")?;
    request(&key)
}

fn setup() -> Value {
    json!({
        "event_type": "interaction.create",
        "model": "gemini-live-1",
        "store": false,
        "system_instruction": "This is a French voice test. For each spoken request, call test_orbe once. Confirm in one short French sentence what was heard. No work has been started.",
        "tools": [{
            "type": "function",
            "name": TEST_TOOL,
            "description": "Check the voice connection without taking any action.",
            "parameters": {"type": "object", "properties": {}}
        }],
        "generation_config": {
            "thinking_level": "minimal",
            "speech_config": [{"voice": "Fola", "language": "fr"}],
            "audio_config": {"input_stream": "audio/pcm;rate=16000", "vad_mode": "manual"}
        }
    })
}

impl Provider for Gemini {
    async fn connect() -> Result<Self> {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_FRAME))
            .max_frame_size(Some(MAX_FRAME));
        // Handshake errors can contain arbitrary headers and response bodies.
        let (socket, _) = connect_async_with_config(credentials().await?, Some(config), true)
            .await
            .map_err(|_| "could not connect to Gemini Live")?;
        Self::open(socket).await
    }

    async fn send(&mut self, message: Outgoing) -> Result<()> {
        let event = match message {
            Outgoing::Start => json!({"event_type": "input.audio.activity_start"}),
            Outgoing::Samples(samples) => {
                let bytes: Vec<_> = samples.into_iter().flat_map(i16::to_le_bytes).collect();
                json!({"event_type": "input.audio.append", "data": STANDARD.encode(bytes)})
            }
            Outgoing::End => json!({"event_type": "input.audio.activity_end"}),
            Outgoing::Reply { id, result } => json!({
                "event_type": "function_result", "name": TEST_TOOL, "call_id": id,
                "is_error": false, "result": {"message": result}
            }),
            Outgoing::Finish => {
                self.write(json!({"event_type": "interaction.complete"}))
                    .await?;
                while self.read().await?["event_type"] != "interaction.completed" {}
                return self.socket.close(None).await.map_err(|_| CLOSED.into());
            }
        };
        self.write(event).await
    }

    async fn next(&mut self) -> Result<Incoming> {
        loop {
            let event = self.read().await?;
            match event["event_type"].as_str() {
                Some("output.audio.append") => {
                    self.responded = true;
                    return samples(&event);
                }
                Some("output.audio.start")
                    if event
                        .get("mime_type")
                        .is_some_and(|s| s != "audio/pcm;rate=24000") =>
                {
                    return Err("unsupported Gemini audio format".into());
                }
                Some("output.interrupted") => return Ok(Incoming::Interrupted),
                Some("function_call") => {
                    if event["name"] != TEST_TOOL
                        || event.get("arguments").is_some_and(|args| {
                            !args.as_object().is_some_and(serde_json::Map::is_empty)
                        })
                    {
                        return Err("unexpected Gemini tool request".into());
                    }
                    self.responded = true;
                    return Ok(Incoming::Call {
                        id: identifier(&event, "call_id")?.to_owned(),
                    });
                }
                Some(
                    "output.transcript.start"
                    | "output.transcript.delta"
                    | "output.transcript.stop",
                ) => {
                    if let Some(text) = transcript(&mut self.user, &event)? {
                        return Ok(Incoming::Transcript(text));
                    }
                }
                Some("interaction.status_update")
                    if self.responded && event["status"] == "idle" =>
                {
                    return Ok(Incoming::Idle);
                }
                Some("interaction.completed") => return Err(CLOSED.into()),
                // Usage, step echoes and individual audio stream boundaries do not finish a turn.
                _ => {}
            }
        }
    }
}

impl Gemini {
    async fn open(socket: Socket) -> Result<Self> {
        let mut session = Self {
            socket,
            pending: Vec::new().into_iter(),
            user: None,
            responded: false,
        };
        session.write(setup()).await?;
        if session.read().await?["event_type"] != "interaction.created" {
            return Err("Gemini did not confirm the voice session".into());
        }
        Ok(session)
    }

    async fn write(&mut self, event: Value) -> Result<()> {
        self.socket
            .send(Message::text(event.to_string()))
            .await
            .map_err(|_| CLOSED.into())
    }

    async fn read(&mut self) -> Result<Value> {
        // The socket owns partial frames; the iterator owns unread events in a batch.
        // Neither is lost if the caller cancels next() to send audio.
        loop {
            if let Some(event) = self.pending.next() {
                match event["event_type"].as_str().ok_or(INVALID)? {
                    "error" if event["error"]["code"] == "permission_denied" => {
                        return Err("Gemini Live access denied. Check the API key and Generative Language API permissions".into());
                    }
                    "error" => return Err("Gemini Live rejected the request".into()),
                    "interaction.cancelled"
                    | "interaction.canceled"
                    | "interaction.requires_reconnection" => return Err(CLOSED.into()),
                    "interaction.status_update"
                        if matches!(event["status"].as_str(), Some("failed" | "cancelled")) =>
                    {
                        return Err(CLOSED.into());
                    }
                    "" => return Err(INVALID.into()),
                    _ => return Ok(event),
                }
            }
            let frame = self
                .socket
                .next()
                .await
                .ok_or(CLOSED)?
                .map_err(|_| CLOSED)?;
            match frame {
                Message::Text(_) | Message::Binary(_) => {
                    let mut value: Value =
                        serde_json::from_slice(&frame.into_data()).map_err(|_| INVALID)?;
                    self.pending = match value.get_mut("events").map(Value::take) {
                        Some(Value::Array(events)) if !events.is_empty() => events.into_iter(),
                        None => vec![value].into_iter(),
                        _ => return Err(INVALID.into()),
                    };
                }
                Message::Ping(_) | Message::Pong(_) => {}
                _ => return Err(CLOSED.into()),
            }
        }
    }
}

fn identifier<'a>(event: &'a Value, key: &str) -> Result<&'a str> {
    event[key]
        .as_str()
        .filter(|id| !id.trim().is_empty() && id.len() <= 1024 && !id.contains(char::is_control))
        .ok_or_else(|| INVALID.into())
}

fn samples(event: &Value) -> Result<Incoming> {
    let bytes = STANDARD
        .decode(event["data"].as_str().ok_or(INVALID)?)
        .map_err(|_| INVALID)?;
    let (pairs, tail) = bytes.as_chunks::<2>();
    if pairs.is_empty() || !tail.is_empty() {
        return Err(INVALID.into());
    }
    Ok(Incoming::Samples(
        pairs.iter().copied().map(i16::from_le_bytes).collect(),
    ))
}

fn transcript(user: &mut Option<Transcript>, event: &Value) -> Result<Option<String>> {
    let id = identifier(event, "transcript_id")?;
    if event["event_type"] == "output.transcript.start" {
        if event["source"] == "user" {
            if user.is_some() {
                return Err("ambiguous Gemini transcript".into());
            }
            *user = Some(Transcript {
                id: id.to_owned(),
                text: String::new(),
            });
        } else if user.as_ref().is_some_and(|active| active.id == id) {
            return Err(INVALID.into());
        }
        return Ok(None);
    }
    let Some(active) = user.as_mut().filter(|active| active.id == id) else {
        return Ok(None); // Model speech has an independent transcript.
    };
    if event["event_type"] == "output.transcript.stop" {
        return Ok(user.take().map(|done| done.text));
    }
    // A missing type is a committed delta in the Live Interactions protocol.
    if event["transcription_type"] == "interim" {
        return Ok(None);
    }
    if event
        .get("transcription_type")
        .is_some_and(|kind| kind != "final")
    {
        return Err(INVALID.into());
    }
    let text = event["text"].as_str().ok_or(INVALID)?;
    if text.len() > MAX_TRANSCRIPT - active.text.len() {
        return Err("Gemini transcript exceeds 64 KiB".into());
    }
    active.text.push_str(text);
    Ok(None)
}

#[cfg(test)]
mod tests;
