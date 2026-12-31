mod permissions;

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::hash::{BuildHasher, Hash, RandomState};
use std::path::{Path, PathBuf};

use orbe_core::TurnId;
use orbe_core::delegation::CallId;
use serde_json::{Value, json};

use crate::{Client, Error, Event, OrcaCall, orca};

/// An explicit response to one request. No persistent grants are supported.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Decision {
    /// Allow this invocation only.
    AcceptOnce,
    /// Refuse this invocation.
    Decline,
}

/// A server callback bound to one turn. Display commands and paths escaped.
#[derive(Clone)]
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
    /// A valid Orca proposal must go through the separate delegation flow.
    pub orca: Option<OrcaCall>,
    write: Option<permissions::Write>,
    refusal: Option<Value>,
    server_id: Value,
    callback: String,
    committed: bool,
}

impl fmt::Debug for Approval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Approval")
            .field("id", &self.id)
            .field("turn", &self.turn)
            .finish_non_exhaustive()
    }
}

pub(super) fn unsafe_character(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

impl Approval {
    /// Exact project and reason for a write grant lasting only through this turn.
    #[must_use]
    pub fn project_write(&self) -> Option<(&Path, &str)> {
        self.write.as_ref().map(permissions::Write::preview)
    }

    fn parse(message: &Value, id: String, turn: &TurnId, workspace: &Path) -> Self {
        let params = &message["params"];
        let tool = message["method"] == "item/tool/call";
        let orca = if tool { OrcaCall::parse(params) } else { None };
        let command_request = message["method"] == "item/commandExecution/requestApproval"
            && params["kind"] == "command";
        let command = params["command"].as_str().filter(|_| command_request);
        let cwd = params["cwd"].as_str().filter(|_| command_request);
        let offered = |choice: &str| {
            params["availableDecisions"]
                .as_array()
                .is_some_and(|choices| choices.iter().any(|value| value == choice))
        };
        let supported = command
            .is_some_and(|text| !text.trim().is_empty() && !text.chars().any(unsafe_character))
            && cwd.is_some_and(|cwd| Some(cwd) == workspace.to_str())
            && params["itemId"]
                .as_str()
                .is_some_and(|item| !item.is_empty())
            && params["environmentId"] == "local"
            && params["additionalPermissions"].is_null()
            && params["networkApprovalContext"].is_null()
            && params["proposedNetworkPolicyAmendments"].is_null();
        Self {
            callback: id.clone(),
            committed: false,
            id,
            turn: turn.clone(),
            command: command.map(str::to_owned),
            cwd: cwd.map(PathBuf::from),
            can_accept: supported && offered("accept"),
            can_decline: supported && offered("decline"),
            write: None,
            refusal: (tool && orca.is_none()).then(|| {
                orca::result(
                    false,
                    "Unsupported tool or invalid arguments. No action was taken.",
                )
            }),
            orca,
            server_id: message["id"].clone(),
        }
    }

    /// True if the pending callback or its verified local target has changed.
    #[must_use]
    pub fn revised(&self) -> bool {
        self.callback != self.id
    }

    fn result(&self, decision: Decision) -> Result<Value, Error> {
        if let Some(write) = &self.write {
            return Ok(write.reply(decision));
        }
        match decision {
            Decision::AcceptOnce if self.can_accept => Ok(json!({"decision":"accept"})),
            Decision::Decline if self.can_decline => Ok(json!({"decision":"decline"})),
            _ => Err(Error::UnsupportedDecision),
        }
    }
}

const MAX_SEEN: usize = 1024;

struct BoundedSet<T> {
    set: HashSet<T>,
    order: VecDeque<T>,
}

impl<T> Default for BoundedSet<T> {
    fn default() -> Self {
        Self {
            set: HashSet::new(),
            order: VecDeque::new(),
        }
    }
}

impl<T: Eq + Hash + Clone> BoundedSet<T> {
    fn insert(&mut self, value: &T, is_active: impl Fn(&T) -> bool) -> Result<bool, Error> {
        if self.set.contains(value) {
            return Ok(false);
        }
        if self.set.len() >= MAX_SEEN {
            // Evict the oldest inactive entry so long-lived connections never
            // overflow; still reject a flood of open approvals.
            let Some(pos) = self.order.iter().position(|old| !is_active(old)) else {
                return Err(Error::Overflow);
            };
            if let Some(evicted) = self.order.remove(pos) {
                self.set.remove(&evicted);
            }
        }
        self.set.insert(value.clone());
        self.order.push_back(value.clone());
        Ok(true)
    }

    fn remove(&mut self, value: &T) {
        if self.set.remove(value) {
            self.order.retain(|item| item != value);
        }
    }
}

#[derive(Default)]
pub(super) struct Approvals {
    grants: Option<permissions::Grants>,
    tokens: RandomState,
    seen: BoundedSet<Value>,
    calls: BoundedSet<CallId>,
    pending: Vec<Approval>,
}

impl Approvals {
    /// Accept one folder grant per turn and refuse everything else.
    /// `private` is a directory of Orbe's own that must stay out of reach.
    pub(super) fn reviewed(
        home: &Path,
        workspace: &Path,
        socket: &Path,
        private: Option<&Path>,
    ) -> Result<Self, Error> {
        Ok(Self {
            grants: Some(permissions::Grants::new(home, workspace, socket, private)?),
            ..Self::default()
        })
    }

    fn remember(&mut self, id: &Value) -> Result<bool, Error> {
        if !id.is_i64()
            && !id.as_str().is_some_and(|id| {
                !id.trim().is_empty() && id.len() <= 256 && !id.chars().any(unsafe_character)
            })
        {
            return Err(Error::Protocol);
        }
        self.seen
            .insert(id, |old| self.pending.iter().any(|a| a.server_id == *old))
    }

    fn remember_call(&mut self, call: &CallId) -> Result<bool, Error> {
        self.calls.insert(call, |old| {
            self.pending
                .iter()
                .any(|a| a.orca.as_ref().is_some_and(|p| p.call == *old))
        })
    }

    fn token(&self, message: &Value) -> String {
        // A new connection gets a fresh token for a replayed callback.
        format!("{:016x}", self.tokens.hash_one(message))
    }

    pub(super) fn register(
        &mut self,
        message: &Value,
        turn: &TurnId,
        workspace: &Path,
    ) -> Result<Option<Event>, Error> {
        if message["params"]["command"]
            .as_str()
            .is_some_and(|text| text.len() > 64 * 1024)
            || message["params"]["cwd"]
                .as_str()
                .is_some_and(|cwd| cwd.len() > 4096)
        {
            return Err(Error::Overflow);
        }
        let token = self.token(message);
        let server_id = &message["id"];
        let mut approval = Approval::parse(message, token, turn, workspace);
        if !self.remember(server_id)? {
            let Some(index) = self.pending.iter().position(|a| a.server_id == *server_id) else {
                return Ok(None);
            };
            if self.pending[index].callback == approval.callback {
                return Ok(None);
            }
            // Only a still-open proposal can be amended. Never reopen a decision.
            let prior = self.pending.remove(index);
            if prior.committed || prior.refusal.is_some() {
                return Err(Error::Protocol);
            }
            match (&prior.orca, &approval.orca) {
                (Some(old), Some(new))
                    if old.call == new.call
                        && old.action != crate::OrcaAction::Status
                        && new.action != crate::OrcaAction::Status =>
                {
                    self.calls.remove(&old.call);
                }
                (None, None)
                    if prior.write.is_some()
                        && message["method"] == "item/permissions/requestApproval" => {}
                (None, None) if prior.command.is_some() && approval.command.is_some() => {}
                _ => return Err(Error::Protocol),
            }
            // A -> B -> A still requires a third decision.
            approval.id = format!(
                "{:016x}",
                self.tokens.hash_one((&prior.id, &approval.callback))
            );
        }
        if self.pending.iter().any(|a| a.id == approval.id) {
            return Err(Error::Protocol);
        }
        if let Some(grants) = &mut self.grants {
            grants.review(message, workspace, &mut approval);
        }
        if let Some(proposal) = &approval.orca
            && !self.remember_call(&proposal.call)?
        {
            self.pending
                .retain(|a| a.orca.as_ref().is_none_or(|p| p.call != proposal.call));
            return Err(Error::Protocol);
        }
        let event = if approval.refusal.is_some() {
            Event::UnsupportedTool(approval.id.clone())
        } else {
            Event::ApprovalPending
        };
        self.pending.push(approval);
        Ok(Some(event))
    }

    pub(super) fn started(&mut self, turn: &TurnId) {
        if let Some(grants) = &mut self.grants {
            grants.started(turn);
        }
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

    /// A callback may already be invalidated by a queued resolution or terminal event.
    #[must_use]
    pub fn has_current_approval(&self) -> bool {
        self.current_approval().is_some()
    }

    /// Oldest unanswered request still valid after queued server updates.
    #[must_use]
    pub fn current_approval(&self) -> Option<&Approval> {
        self.approvals()
            .iter()
            .find(|approval| self.checked_approval(&approval.id).is_ok())
    }

    fn checked_approval(&self, id: &str) -> Result<&Approval, Error> {
        let approval = self
            .approvals()
            .iter()
            .find(|a| a.id == id)
            .ok_or(Error::StaleApproval)?;
        self.check_turn(&approval.turn)?;
        if self.rpc.queued().any(|message| {
            if message["id"] == approval.server_id {
                return self.approvals.token(message) != approval.callback;
            }
            approval.orca.as_ref().is_some_and(|proposal| {
                message["method"] == "item/tool/call"
                    && message["params"]["callId"] == proposal.call.as_str()
            }) || (message["method"] == "serverRequest/resolved"
                && message["params"]["threadId"] == self.conversation.thread_id().as_str()
                && message["params"]["requestId"] == approval.server_id)
        }) {
            return Err(Error::StaleApproval);
        }
        Ok(approval)
    }

    async fn answer(&mut self, server_id: Value, result: Value) -> Result<(), Error> {
        self.approvals.resolve(&server_id)?;
        self.rpc.reply(server_id, result).await
    }

    fn renew(&mut self, id: &str) -> Result<String, Error> {
        let fresh = format!("{:016x}", self.approvals.tokens.hash_one(id));
        if self.approvals.pending.iter().any(|a| a.id == fresh) {
            return Err(Error::Protocol);
        }
        let approval = self
            .approvals
            .pending
            .iter_mut()
            .find(|a| a.id == id)
            .ok_or(Error::StaleApproval)?;
        approval.id.clone_from(&fresh);
        Ok(fresh)
    }

    /// Require a fresh decision after the registered local destination changed.
    ///
    /// # Errors
    ///
    /// Rejects stale callbacks and mismatched tool calls.
    pub async fn revise_orca(&mut self, id: &str, call: &CallId) -> Result<String, Error> {
        self.pending_orca(id, call).await?;
        self.renew(id)
    }

    /// Reply once to the exact callback shown to the user.
    ///
    /// # Errors
    ///
    /// Refuses stale IDs and decisions outside the offered scope. If a write
    /// fails, reconnect to check the outcome before making another decision.
    pub async fn decide(&mut self, id: &str, decision: Decision) -> Result<(), Error> {
        self.rpc.drain_ready().await?;
        self.checked_approval(id)?;
        if decision == Decision::AcceptOnce
            && let Some(write) = self
                .approvals
                .pending
                .iter_mut()
                .find(|a| a.id == id)
                .and_then(|a| a.write.as_mut())
            && write.refresh()
        {
            self.renew(id)?;
            return Err(Error::StaleApproval);
        }
        let approval = self.checked_approval(id)?;
        self.answer(approval.server_id.clone(), approval.result(decision)?)
            .await
    }

    /// Interrupt only the turn still waiting for this exact approval.
    ///
    /// # Errors
    ///
    /// Refuses a stale request and propagates interruption failures.
    pub async fn interrupt_pending(&mut self, id: &str) -> Result<(), Error> {
        self.rpc.drain_ready().await?;
        let turn = self.checked_approval(id)?.turn.clone();
        self.interrupt(&turn).await
    }

    /// Verify that the exact proposal is still pending before acting on it.
    ///
    /// # Errors
    ///
    /// Rejects stale callbacks, shell approvals and malformed tool calls.
    pub fn orca_call(&self, id: &str) -> Result<&OrcaCall, Error> {
        self.checked_approval(id)?
            .orca
            .as_ref()
            .ok_or(Error::UnsupportedDecision)
    }

    async fn pending_orca(&mut self, id: &str, call: &CallId) -> Result<Value, Error> {
        self.rpc.drain_ready().await?;
        let approval = self.checked_approval(id)?;
        if approval
            .orca
            .as_ref()
            .is_none_or(|proposal| &proposal.call != call)
        {
            return Err(Error::StaleApproval);
        }
        Ok(approval.server_id.clone())
    }

    /// Commit to this proposal immediately before an external side effect.
    /// Later changes cannot reopen the callback for another approval.
    ///
    /// # Errors
    ///
    /// Fails if the connection, request, call or turn is no longer valid.
    pub async fn check_orca(&mut self, id: &str, call: &CallId) -> Result<(), Error> {
        self.pending_orca(id, call).await?;
        let approval = self
            .approvals
            .pending
            .iter_mut()
            .find(|a| a.id == id)
            .ok_or(Error::StaleApproval)?;
        approval.committed = true;
        Ok(())
    }

    /// Return the outcome for this exact proposal once. No external work runs here.
    ///
    /// # Errors
    ///
    /// Refuses a stale or mismatched call. A failed write is never retried.
    pub async fn reply_orca(
        &mut self,
        id: &str,
        call: &CallId,
        success: bool,
        text: &str,
    ) -> Result<(), Error> {
        let server_id = self.pending_orca(id, call).await?;
        self.answer(server_id, orca::result(success, text)).await
    }

    /// Decline an unsupported tool or permission request without executing anything.
    ///
    /// # Errors
    ///
    /// Refuses stale IDs and callbacks that are not unsupported tools.
    pub async fn reject_tool(&mut self, id: &str) -> Result<(), Error> {
        let approval = self.checked_approval(id)?;
        let refusal = approval.refusal.clone().ok_or(Error::UnsupportedDecision)?;
        self.answer(approval.server_id.clone(), refusal).await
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
        assert!(approvals.register(&first, &turn, workspace)?.is_some());
        assert!(approvals.register(&first, &turn, workspace)?.is_none());
        let token = approvals.pending.first().ok_or(Error::Protocol)?.id.clone();

        let mut second = first.clone();
        second["id"] = json!("7");
        assert!(approvals.register(&second, &turn, workspace)?.is_some());
        assert!(approvals.resolve(&json!(7))?);
        assert!(approvals.register(&first, &turn, workspace)?.is_none());
        assert_eq!(approvals.pending.len(), 1);
        assert_eq!(
            approvals.pending.first().ok_or(Error::Protocol)?.server_id,
            json!("7")
        );

        let mut reconnected = Approvals::default();
        assert!(reconnected.register(&first, &turn, workspace)?.is_some());
        assert_ne!(
            reconnected.pending.first().ok_or(Error::Protocol)?.id,
            token
        );
        let initial = reconnected.pending[0].id.clone();
        let mut changed = first.clone();
        changed["params"]["command"] = json!("different");
        assert!(reconnected.register(&changed, &turn, workspace)?.is_some());
        assert_eq!(reconnected.pending.len(), 1);
        assert!(reconnected.pending[0].revised());
        assert_ne!(reconnected.pending[0].id, initial);
        assert!(reconnected.register(&first, &turn, workspace)?.is_some());
        assert_ne!(reconnected.pending[0].id, initial);
        Ok(())
    }
}
