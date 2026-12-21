use super::*;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::protocol::Role;

type Server = WebSocketStream<TcpStream>;

async fn pair() -> Result<(Socket, Server)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let client = TcpStream::connect(listener.local_addr()?).await?;
    let (server, _) = listener.accept().await?;
    Ok((
        WebSocketStream::from_raw_socket(MaybeTlsStream::Plain(client), Role::Client, None).await,
        WebSocketStream::from_raw_socket(server, Role::Server, None).await,
    ))
}

async fn read(server: &mut Server) -> Result<Value> {
    let event = server.next().await.ok_or("client disconnected")??;
    Ok(serde_json::from_str(event.to_text()?)?)
}

#[test]
fn credential_is_a_sensitive_header_only() -> Result<()> {
    let req = request(b"redaction-fixture")?;
    let header = &req.headers()["x-goog-api-key"];
    assert_eq!(header, "redaction-fixture");
    assert!(header.is_sensitive());
    assert_eq!(req.uri().scheme_str(), Some("wss"));
    assert!(req.uri().query().is_none());
    assert!(!format!("{req:?}").contains("redaction-fixture"));
    assert!(request(b"").is_err());
    assert!(request(b"redaction-fixture\n").is_err());
    assert!(request(&[b'a'; 4097]).is_err());
    Ok(())
}

async fn scripted_turn(mut server: Server) -> Result<()> {
    let start = read(&mut server).await?;
    assert_eq!(start["event_type"], "interaction.create");
    assert_eq!(start["model"], "gemini-live-1");
    assert_eq!(start["store"], false);
    assert_eq!(start["tools"].as_array().unwrap().len(), 1);
    assert_eq!(start["tools"][0]["name"], "test_orbe");
    let config = &start["generation_config"];
    assert_eq!(config["speech_config"][0]["language"], "fr");
    assert_eq!(
        config["audio_config"]["input_stream"],
        "audio/pcm;rate=16000"
    );
    assert_eq!(config["audio_config"]["vad_mode"], "manual");
    assert_eq!(config["thinking_level"], "minimal");
    server
        .send(Message::text(
            r#"{"event_type":"interaction.created","interaction_id":"fixture"}"#,
        ))
        .await?;
    assert_eq!(
        read(&mut server).await?["event_type"],
        "input.audio.activity_start"
    );
    assert_eq!(
        read(&mut server).await?,
        json!({"event_type":"input.audio.append","data":"AQD//w=="})
    );
    assert_eq!(
        read(&mut server).await?["event_type"],
        "input.audio.activity_end"
    );

    let events = json!({"events": [
        {"event_type":"interaction.status_update","status":"idle"},
        {"event_type":"output.transcript.start","source":"user","transcript_id":"u"},
        {"event_type":"output.transcript.delta","transcript_id":"u","transcription_type":"interim","text":"old"},
        {"event_type":"output.transcript.delta","transcript_id":"u","transcription_type":"final","text":"caf"},
        {"event_type":"function_call","name":"test_orbe","call_id":"c","arguments":{}},
        {"event_type":"output.transcript.start","source":"model","transcript_id":"m"},
        {"event_type":"output.transcript.delta","transcript_id":"m","text":"model"},
        {"event_type":"output.transcript.stop","transcript_id":"m"},
        {"event_type":"output.transcript.delta","transcript_id":"u","text":"é"},
        {"event_type":"output.transcript.stop","transcript_id":"u"}
    ]});
    server
        .send(Message::binary(serde_json::to_vec(&events)?))
        .await?;
    assert_eq!(
        read(&mut server).await?,
        json!({
            "event_type":"function_result","call_id":"c","name":"test_orbe",
            "is_error":false,"result":{"message":"ok"}
        })
    );
    let output = json!({"events": [
        {"event_type":"output.audio.start","mime_type":"audio/pcm;rate=24000"},
        {"event_type":"output.audio.append","data":"AID/fw=="},
        {"event_type":"output.audio.stop"},
        {"event_type":"output.interrupted"},
        {"event_type":"interaction.status_update","status":"idle"}
    ]});
    server.send(Message::text(output.to_string())).await?;
    assert_eq!(
        read(&mut server).await?["event_type"],
        "interaction.complete"
    );
    server
        .send(Message::text(r#"{"event_type":"interaction.completed"}"#))
        .await?;
    assert!(server.next().await.unwrap()?.is_close());
    Ok(())
}

#[tokio::test]
async fn french_manual_turn_round_trips_on_a_local_socket() -> Result<()> {
    let (socket, server) = pair().await?;
    let application = async {
        let mut client = Gemini::open(socket).await?;
        client.send(Outgoing::Start).await?;
        client.send(Outgoing::Samples(vec![1, -1])).await?;
        client.send(Outgoing::End).await?;
        assert!(matches!(client.next().await?, Incoming::Call { id } if id == "c"));
        assert!(matches!(client.next().await?, Incoming::Transcript(text) if text == "café"));
        client
            .send(Outgoing::Reply {
                id: "c".into(),
                result: "ok".into(),
            })
            .await?;
        assert!(
            matches!(client.next().await?, Incoming::Samples(data) if data == [i16::MIN, i16::MAX])
        );
        assert!(matches!(client.next().await?, Incoming::Interrupted));
        assert!(matches!(client.next().await?, Incoming::Idle));
        client.send(Outgoing::Finish).await
    };
    timeout(Duration::from_secs(3), async {
        tokio::try_join!(scripted_turn(server), application)
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn rejected_setup_only_exposes_safe_permission_guidance() -> Result<()> {
    for (code, expected) in [
        ("secret-code", "Gemini Live rejected the request"),
        (
            "permission_denied",
            "Gemini Live access denied. Check the API key and Generative Language API permissions",
        ),
    ] {
        let (socket, mut server) = pair().await?;
        let failure = json!({
            "event_type": "error",
            "error": {"code": code, "message": "secret API key redaction-fixture"}
        });
        server.send(Message::text(failure.to_string())).await?;
        let Err(error) = timeout(Duration::from_secs(1), Gemini::open(socket)).await? else {
            panic!("accepted a rejected voice session")
        };
        assert_eq!(error.to_string(), expected);
        assert!(!format!("{error:?}").contains("secret"));
    }
    Ok(())
}

#[tokio::test]
async fn rejects_unexpected_actions_and_redacts_provider_failures() -> Result<()> {
    for bad in [
        json!({"event_type":"function_call","name":"unknown","call_id":"c"}),
        json!({"event_type":"function_call","name":"test_orbe","call_id":""}),
        json!({"event_type":"function_call","name":"test_orbe","call_id":"c","arguments":{"text":"secret"}}),
        json!({"event_type":"error","error":{"message":"secret"}}),
        json!({"event_type":"interaction.requires_reconnection"}),
        json!({"event_type":"output.audio.append","data":"secret"}),
        json!({"event_type":"output.audio.append","data":"AA=="}),
        json!({"event_type":"output.audio.start","mime_type":"audio/mpeg"}),
    ] {
        let (socket, mut server) = pair().await?;
        let messages =
            json!({"events":[{"event_type":"interaction.created","interaction_id":"test"},bad]});
        server.send(Message::text(messages.to_string())).await?;
        let mut client = Gemini::open(socket).await?;
        let Err(error) = timeout(Duration::from_secs(1), client.next()).await? else {
            panic!("accepted an invalid event")
        };
        assert!(!format!("{error:?}").contains("secret"));
    }
    Ok(())
}

#[test]
fn rejects_ambiguous_and_oversized_transcripts() -> Result<()> {
    let mut active = None;
    let start = json!({"event_type":"output.transcript.start","transcript_id":"t","source":"user"});
    transcript(&mut active, &start)?;
    assert!(transcript(&mut active, &start).is_err());
    let mut delta = json!({"event_type":"output.transcript.delta","transcript_id":"t","text":"é".repeat(MAX_TRANSCRIPT / 2)});
    transcript(&mut active, &delta)?;
    delta["text"] = json!("!");
    assert!(transcript(&mut active, &delta).is_err());
    Ok(())
}
