//! Runtime-independent state for a single Orbe conversation.

#![forbid(unsafe_code)]

use std::fmt;
use std::path::{Path, PathBuf};

/// An identifier or turn event that cannot be applied to this conversation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConversationError {
    /// An identifier is empty, oversized or contains a forbidden character.
    InvalidId,
    /// The event belongs to another thread.
    WrongThread,
    /// A different turn is already running.
    TurnInProgress,
    /// The event refers to a turn that is no longer active.
    StaleTurn,
}

impl fmt::Display for ConversationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidId => "invalid conversation identifier",
            Self::WrongThread => "event belongs to a different thread",
            Self::TurnInProgress => "another turn is active",
            Self::StaleTurn => "turn is no longer active",
        })
    }
}

impl std::error::Error for ConversationError {}

macro_rules! identifier {
    ($name:ident, $doc:literal $(, $valid:path)?) => {
        #[doc = $doc]
        #[derive(Clone, Debug, Eq, Hash, PartialEq)]
        pub struct $name(String);

        impl $name {
            /// Accept an opaque ID without changing its spelling.
            ///
            /// # Errors
            ///
            /// Rejects empty IDs, whitespace, control characters, IDs over 256 bytes
            /// and values outside the identifier type's alphabet.
            pub fn new(value: impl Into<String>) -> Result<Self, ConversationError> {
                let value = value.into();
                if value.is_empty()
                    || value.len() > 256
                    || value.chars().any(|c| c.is_whitespace() || c.is_control())
                    $(|| !$valid(&value))?
                {
                    return Err(ConversationError::InvalidId);
                }
                Ok(Self(value))
            }

            /// Borrow the ID without changing its spelling.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

identifier!(
    ThreadId,
    "A persistent conversation in the selected runtime."
);
identifier!(TurnId, "One turn within a runtime thread.");

/// References to work delegated from the active conversation.
pub mod delegation;
mod dispatch;
/// Durable session metadata and the async storage boundary.
pub mod storage;

pub use dispatch::{DispatchError, Runtime, dispatch};

#[derive(Debug)]
enum Turn {
    Idle,
    Active(TurnId),
    Finished(TurnId),
}

/// One runtime thread attached to a workspace. The runtime owns the transcript.
#[derive(Debug)]
pub struct Conversation {
    thread: ThreadId,
    workspace: PathBuf,
    turn: Turn,
}

impl Conversation {
    /// Attach to a verified workspace and thread. Use [`Self::begin`] to restore a running turn.
    #[must_use]
    pub fn new(thread: ThreadId, workspace: PathBuf) -> Self {
        Self {
            thread,
            workspace,
            turn: Turn::Idle,
        }
    }

    /// The runtime thread used for all follow-ups.
    #[must_use]
    pub fn thread_id(&self) -> &ThreadId {
        &self.thread
    }

    /// The project directory selected for this conversation.
    #[must_use]
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// The turn currently accepting output, steering or interruption.
    #[must_use]
    pub fn active_turn(&self) -> Option<&TurnId> {
        match &self.turn {
            Turn::Active(id) => Some(id),
            Turn::Idle | Turn::Finished(_) => None,
        }
    }

    /// Check the origin of a streamed event before displaying it.
    #[must_use]
    pub fn is_active(&self, thread: &ThreadId, turn: &TurnId) -> bool {
        &self.thread == thread && self.active_turn() == Some(turn)
    }

    /// Record a runtime start or acknowledgement. Both can arrive for the same turn.
    ///
    /// # Errors
    ///
    /// Rejects another thread, an overlapping turn or a late start for the last finished turn.
    pub fn begin(&mut self, thread: &ThreadId, turn: TurnId) -> Result<(), ConversationError> {
        if thread != &self.thread {
            return Err(ConversationError::WrongThread);
        }
        match &self.turn {
            Turn::Active(id) if *id != turn => return Err(ConversationError::TurnInProgress),
            Turn::Finished(id) if *id == turn => return Err(ConversationError::StaleTurn),
            _ => self.turn = Turn::Active(turn),
        }
        Ok(())
    }

    /// Close a turn on a terminal event. Delegated work has its own lifecycle.
    ///
    /// # Errors
    ///
    /// Rejects events from a different thread or a turn that is no longer active.
    pub fn finish(&mut self, thread: &ThreadId, turn: &TurnId) -> Result<(), ConversationError> {
        if thread != &self.thread {
            return Err(ConversationError::WrongThread);
        }
        if self.active_turn() != Some(turn) {
            return Err(ConversationError::StaleTurn);
        }
        self.turn = Turn::Finished(turn.clone());
        Ok(())
    }
}
