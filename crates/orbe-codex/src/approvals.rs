use std::collections::HashSet;
use std::fmt;
use std::hash::{BuildHasher, RandomState};
use std::path::{Path, PathBuf};

use orbe_core::TurnId;
use serde_json::{Value, json};

use crate::{Client, Error};

/// An explicit response to one command. No persistent grants are supported.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Decision {
    /// Allow this invocation only.
    AcceptOnce,
    /// Refuse this invocation.
    Decline,
}

/// A server callback bound to one turn. Display commands and paths escaped.
pub struct Approval {
    /// Opaque display token specific to this connection and callback.
    pub id: String,
    /// The turn waiting for this decision.
    pub turn: TurnId,
    /// Exact shell command, if this is a command request.
    pub command: Option<String>,
    /// Working directory supplied by the runtime.
    pub cwd: Option<PathBuf>,
    /// A one-time acceptance is available and supported.
    pub can_accept: bool,
    /// An explicit refusal is available.
    pub can_decline: bool,
    server_id: Value,
}

impl fmt::Debug for Approval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Approval")
            .field("id", &self.id)
            .field("turn", &self.turn)
            .finish_non_exhaustive()
    }
}

fn safe_command(text: &str) -> bool {
    !text.trim().is_empty() && !text.chars().any(|c| {
        c.is_control() || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    })
}

impl Approval {
    fn parse(message: &Value, id: String, turn: &TurnId, workspace: &Path) -> Self {
        let params = &message["params"];
        let command_request = message["method"] == "item/commandExecution/requestApproval"
            && params["kind"] == "command";
        let command = params["command"].as_str().filter(|_| command_request);
        let cwd = params["cwd"].as_str().filter(|_| command_request);
        let offered = |choice: &str| {
            params["availableDecisions"]
                .as_array()
                .is_some_and(|choices| choices.iter().any(|value| value == choice))
        };
        let supported = command.is_some_and(safe_command)
            && cwd.is_some_and(|cwd| Some(cwd) == workspace.to_str())
            && params["itemId"]
                .as_str()
                .is_some_and(|item| !item.is_empty())
            && params["environmentId"] == "local"
            && params["additionalPermissions"].is_null()
            && params["networkApprovalContext"].is_null()
            && params["proposedNetworkPolicyAmendments"].is_null();
        Self {
            id,
            turn: turn.clone(),
            command: command.map(str::to_owned),
            cwd: cwd.map(PathBuf::from),
            can_accept: supported && offered("accept"),
            can_decline: supported && offered("decline"),
            server_id: message["id"].clone(),
        }
    }

    fn result(&self, decision: Decision) -> Result<Value, Error> {
        match decision {
            Decision::AcceptOnce if self.can_accept => Ok(json!({"decision":"accept"})),
            Decision::Decline if self.can_decline => Ok(json!({"decision":"decline"})),
            _ => Err(Error::UnsupportedDecision),
        }
    }
}

#[derive(Default)]
pub(super) struct Approvals {
    tokens: RandomState,
    seen: HashSet<Value>,
    pending: Vec<Approval>,
}

impl Approvals {
    fn remember(&mut self, id: &Value) -> Result<bool, Error> {
        if !id.is_i64()
            && !id
                .as_str()
                .is_some_and(|id| !id.is_empty() && id.len() <= 256)
        {
            return Err(Error::Protocol);
        }
        if self.seen.len() >= 1024 && !self.seen.contains(id) {
            return Err(Error::Overflow);
        }
        Ok(self.seen.insert(id.clone()))
    }

    pub(super) fn register(
        &mut self,
        message: &Value,
        turn: &TurnId,
        workspace: &Path,
    ) -> Result<bool, Error> {
        if message["params"]["command"]
            .as_str()
            .is_some_and(|text| text.len() > 64 * 1024)
            || message["params"]["cwd"]
                .as_str()
                .is_some_and(|cwd| cwd.len() > 4096)
        {
            return Err(Error::Overflow);
        }
        // A fresh randomized token namespace on reconnect prevents an old
        // decision from being applied to the next callback with the same ID.
        let token = format!("{:016x}", self.tokens.hash_one(message));
        let server_id = &message["id"];
        if !self.remember(server_id)? {
            if self
                .pending
                .iter()
                .any(|a| a.server_id == *server_id && a.id != token)
            {
                self.resolve(server_id)?;
                return Err(Error::Protocol);
            }
            return Ok(false);
        }
        if self.pending.iter().any(|a| a.id == token) {
            return Err(Error::Protocol);
        }
        self.pending
            .push(Approval::parse(message, token, turn, workspace));
        Ok(true)
    }

    pub(super) fn clear_pending(&mut self) {
        self.pending.clear();
    }

    pub(super) fn resolve(&mut self, server_id: &Value) -> Result<bool, Error> {
        self.remember(server_id)?;
        let before = self.pending.len();
        self.pending.retain(|a| a.server_id != *server_id);
        Ok(before != self.pending.len())
    }
}

impl Client {
    /// All unanswered callbacks for the active turn, in arrival order.
    #[must_use]
    pub fn approvals(&self) -> &[Approval] {
        &self.approvals.pending
    }

    /// Reply once to the exact callback shown to the user.
    ///
    /// # Errors
    ///
    /// Refuses stale IDs and decisions outside the offered scope. If a write
    /// fails, reconnect to check the outcome before making another decision.
    pub async fn decide(&mut self, id: &str, decision: Decision) -> Result<(), Error> {
        let approval = self
            .approvals()
            .iter()
            .find(|a| a.id == id)
            .ok_or(Error::StaleApproval)?;
        self.check_turn(&approval.turn)?;
        if self.rpc.queued().any(|message| {
            message["id"] == approval.server_id
                || (message["method"] == "serverRequest/resolved"
                    && message["params"]["threadId"] == self.conversation.thread_id().as_str()
                    && message["params"]["requestId"] == approval.server_id)
        }) {
            return Err(Error::StaleApproval);
        }
        let result = approval.result(decision)?;
        let server_id = approval.server_id.clone();
        self.approvals.resolve(&server_id)?;
        self.rpc.reply(server_id, result).await
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use orbe_core::TurnId;
    use serde_json::{Value, json};

    use super::{Approval, Approvals, Decision, Error};

    fn request() -> Value {
        json!({
            "method": "item/commandExecution/requestApproval", "id": 7,
            "params": {
                "kind":"command", "threadId":"thread", "turnId":"turn", "itemId":"command",
                "environmentId":"local", "cwd":"/project", "command":"cat example",
                "proposedExecpolicyAmendment":["cat","example"],
                "availableDecisions":["accept", {"acceptWithExecpolicyAmendment":{
                    "execpolicy_amendment":["cat","example"]
                }}, "cancel"]
            }
        })
    }

    fn parse(message: &Value) -> Result<Approval, Error> {
        Ok(Approval::parse(
            message,
            "token".to_owned(),
            &TurnId::new("turn")?,
            Path::new("/project"),
        ))
    }

    #[test]
    fn only_explicit_plain_decisions_are_sent() -> Result<(), Error> {
        let mut message = request();
        let prompt = parse(&message)?;
        assert_eq!(
            prompt.result(Decision::AcceptOnce)?,
            json!({"decision":"accept"})
        );
        assert!(prompt.result(Decision::Decline).is_err());
        assert!(!format!("{prompt:?}").contains("cat example"));

        message["params"]["availableDecisions"] = json!(["acceptForSession", "decline"]);
        let prompt = parse(&message)?;
        assert!(!prompt.can_accept);
        assert_eq!(
            prompt.result(Decision::Decline)?,
            json!({"decision":"decline"})
        );
        Ok(())
    }

    #[test]
    fn unverifiable_or_broader_requests_never_get_an_accept() -> Result<(), Error> {
        for (field, value) in [
            ("command", Value::Null),
            ("command", json!("ok\u{202e}hidden")),
            ("itemId", json!("")),
            ("kind", json!("writeStdin")),
            ("environmentId", json!("remote")),
            ("cwd", json!("/elsewhere")),
            ("networkApprovalContext", json!({"host":"example.test"})),
            ("proposedNetworkPolicyAmendments", json!([{}])),
            ("additionalPermissions", json!({"fileSystem":{}})),
            ("availableDecisions", Value::Null),
        ] {
            let mut message = request();
            message["params"][field] = value;
            assert!(
                parse(&message)?.result(Decision::AcceptOnce).is_err(),
                "{field}"
            );
        }
        let mut other = request();
        other["method"] = json!("item/permissions/requestApproval");
        assert!(!parse(&other)?.can_accept);
        Ok(())
    }

    #[test]
    fn callbacks_keep_identity_on_replay_and_clear_independently() -> Result<(), Error> {
        let mut approvals = Approvals::default();
        let first = request();
        let turn = TurnId::new("turn")?;
        let workspace = Path::new("/project");
        assert!(approvals.register(&first, &turn, workspace)?);
        assert!(!approvals.register(&first, &turn, workspace)?);
        let token = approvals.pending.first().ok_or(Error::Protocol)?.id.clone();

        let mut second = first.clone();
        second["id"] = json!("7");
        assert!(approvals.register(&second, &turn, workspace)?);
        assert!(approvals.resolve(&json!(7))?);
        assert!(!approvals.register(&first, &turn, workspace)?);
        assert_eq!(approvals.pending.len(), 1);
        assert_eq!(
            approvals.pending.first().ok_or(Error::Protocol)?.server_id,
            json!("7")
        );

        let mut reconnected = Approvals::default();
        assert!(reconnected.register(&first, &turn, workspace)?);
        assert_ne!(
            reconnected.pending.first().ok_or(Error::Protocol)?.id,
            token
        );
        let mut changed = first;
        changed["params"]["command"] = json!("different");
        assert!(reconnected.register(&changed, &turn, workspace).is_err());
        assert!(reconnected.pending.is_empty());
        Ok(())
    }
}
