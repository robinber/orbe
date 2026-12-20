//! Exercise the conversation with scripted runtime events and no external processes.

#![cfg(test)]

use orbe_core::{Conversation, ConversationError, ThreadId, TurnId};
use std::path::Path;

enum Event {
    Start(TurnId),
    Text(TurnId, &'static str),
    Finish(TurnId),
}

fn play(
    client: &mut Conversation,
    thread: &ThreadId,
    events: impl IntoIterator<Item = Event>,
) -> Result<String, ConversationError> {
    let mut displayed = String::new();
    for event in events {
        match event {
            Event::Start(id) => client.begin(thread, id)?,
            Event::Text(id, text) => {
                if client.is_active(thread, &id) {
                    displayed.push_str(text);
                }
            }
            Event::Finish(id) => client.finish(thread, &id)?,
        }
    }
    Ok(displayed)
}

#[test]
fn reattach_mid_turn_and_continue_in_the_same_thread() -> Result<(), ConversationError> {
    use Event::{Finish, Start, Text};

    let thread = ThreadId::new("thread-A")?;
    let first = TurnId::new("turn-1")?;
    let next = TurnId::new("turn-2")?;
    let workspace = Path::new("/project");
    let mut client = Conversation::new(thread.clone(), workspace.to_owned());
    let partial = play(
        &mut client,
        &thread,
        [
            Start(first.clone()),
            Start(first.clone()),
            Text(first.clone(), "Review "),
        ],
    )?;
    assert_eq!(partial, "Review ");
    let mut resumed = Conversation::new(client.thread_id().clone(), client.workspace().to_owned());
    drop(client);

    let rest = play(
        &mut resumed,
        &thread,
        [
            Start(first.clone()),
            Text(first.clone(), "started.\n"),
            Finish(first.clone()),
            Start(next.clone()),
            Text(first, "old output"),
            Text(next.clone(), "Review in progress."),
            Finish(next),
        ],
    )?;
    assert_eq!(rest, "started.\nReview in progress.");
    assert_eq!(resumed.workspace(), workspace);
    assert_eq!(resumed.thread_id(), &thread);
    assert!(resumed.active_turn().is_none());
    Ok(())
}

#[test]
fn unrelated_events_cannot_replace_or_end_the_active_turn() -> Result<(), ConversationError> {
    let thread = ThreadId::new("A")?;
    let other = ThreadId::new("B")?;
    let turn = TurnId::new("first")?;
    let second = TurnId::new("second")?;
    let mut client = Conversation::new(thread.clone(), "/project".into());
    client.begin(&thread, turn.clone())?;
    assert_eq!(
        client.begin(&other, turn.clone()),
        Err(ConversationError::WrongThread)
    );
    assert_eq!(
        client.finish(&other, &turn),
        Err(ConversationError::WrongThread)
    );
    assert!(!client.is_active(&other, &turn));
    assert_eq!(
        client.begin(&thread, second.clone()),
        Err(ConversationError::TurnInProgress)
    );
    client.finish(&thread, &turn)?;
    assert_eq!(
        client.begin(&thread, turn.clone()),
        Err(ConversationError::StaleTurn)
    );
    assert!(client.active_turn().is_none());
    client.begin(&thread, second.clone())?;
    assert_eq!(
        client.finish(&thread, &turn),
        Err(ConversationError::StaleTurn)
    );
    assert_eq!(client.active_turn(), Some(&second));
    Ok(())
}

#[test]
fn identifiers_are_opaque_bounded_and_never_trimmed() {
    for invalid in ["", " turn", "turn\n", "\u{1b}[2J", &"a".repeat(257)] {
        assert_eq!(ThreadId::new(invalid), Err(ConversationError::InvalidId));
        assert_eq!(TurnId::new(invalid), Err(ConversationError::InvalidId));
    }
    let valid = "é".repeat(128);
    assert_eq!(ThreadId::new(&valid).unwrap().as_str(), valid);
    assert_eq!(TurnId::new(&valid).unwrap().to_string(), valid);
}
