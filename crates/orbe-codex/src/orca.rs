use std::fmt;

use orbe_core::delegation::CallId;
use serde_json::{Value, json};

use crate::approvals::unsafe_character;

pub(super) const INSTRUCTIONS: &str = concat!(
    "Always use the orbe_orca tool for Orca. Send one combined assignment for all requested reviewers. ",
    "Keep the main conversation available while workers run. Never invoke Orca in the shell or through other tools."
);

const NAME: &str = "orbe_orca";
const DESCRIPTION: &str = concat!(
    "A single local Orca coordinator handles ALL requested reviews and workers for a task. ",
    "Call start or follow_up at MOST ONCE per user turn. Combine every reviewer and subtask into ONE bounded assignment for that chat. ",
    "Instruct that coordinator to use Orca workers when independent reviews are requested. ",
    "Use this tool only when the user explicitly requests Orca work, checks on the latest delegation, or follows up with that same chat. ",
    "Never run Orca in the shell. New or follow-up work always needs approval. ",
    "Send one bounded assignment and return to the main conversation. ",
    "A receipt acknowledges a message only. Use status only on request."
);

pub(super) fn spec(assistant: bool) -> Value {
    let mut spec = json!({
        "type":"function", "name":NAME, "description":DESCRIPTION, "deferLoading":false,
        "inputSchema":{
            "type":"object", "required":["action","assignment"], "additionalProperties":false,
            "properties":{
                "action":{"type":"string","enum":["start","follow_up","status"]},
                "assignment":{"type":"string","description":"The requested work, or an empty string for status."}
            }
        }
    });
    // Codex persists this schema at thread creation. The main conversation
    // never has an implicit project and resume cannot replace dynamic tools.
    if assistant {
        let schema = &mut spec["inputSchema"];
        schema["required"] = json!(["action", "assignment", "project"]);
        schema["properties"]["project"] = json!({
            "type":"string",
            "description":"The requested local project name or absolute path. Never the assistant directory. Use an empty string only for the latest status."
        });
    }
    spec
}

/// The runtime can propose work but cannot choose a chat or authorize a send.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OrcaAction {
    /// Propose one new local coordinator chat.
    Start,
    /// Propose a message to the verified existing chat.
    FollowUp,
    /// Request the last verified delegation state.
    Status,
}

/// One validated tool call. A proposal alone grants no permission to act.
#[derive(Clone)]
pub struct OrcaCall {
    /// Stable tool ID across client restarts.
    pub call: CallId,
    /// Operation requested by the runtime.
    pub action: OrcaAction,
    /// Exact assignment to preview. Empty for a status check.
    pub assignment: String,
}

impl fmt::Debug for OrcaCall {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OrcaCall")
            .field("call", &self.call)
            .field("action", &self.action)
            .finish_non_exhaustive()
    }
}

impl OrcaCall {
    pub(super) fn parse(params: &Value) -> Option<Self> {
        if params["tool"] != NAME || params.get("namespace") != Some(&Value::Null) {
            return None;
        }
        let call = CallId::new(params["callId"].as_str()?).ok()?;
        let args = params["arguments"].as_object()?;
        let assignment = args.get("assignment")?.as_str()?;
        if args.len() != 2
            || assignment.len() > 8192
            || assignment
                .chars()
                .any(|c| !matches!(c, '\n' | '\t') && unsafe_character(c))
        {
            return None;
        }
        let action = match args.get("action")?.as_str()? {
            "start" if !assignment.trim().is_empty() => OrcaAction::Start,
            "follow_up" if !assignment.trim().is_empty() => OrcaAction::FollowUp,
            "status" if assignment.is_empty() => OrcaAction::Status,
            _ => return None,
        };
        Some(Self {
            call,
            action,
            assignment: assignment.to_owned(),
        })
    }
}

pub(super) fn result(success: bool, text: &str) -> Value {
    json!({"success":success, "contentItems":[{"type":"inputText","text":text}]})
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{OrcaAction, OrcaCall};

    #[test]
    fn only_a_bounded_assignment_or_a_status_check_can_cross_the_boundary() {
        for (name, action, assignment) in [
            ("start", OrcaAction::Start, "Review A\nReview B"),
            ("follow_up", OrcaAction::FollowUp, "Check one case"),
            ("status", OrcaAction::Status, ""),
        ] {
            let input = json!({"tool":"orbe_orca","namespace":null,"callId":"id",
                "arguments":{"action":name,"assignment":assignment}});
            let parsed = OrcaCall::parse(&input).unwrap();
            assert_eq!(parsed.action, action);
            assert_eq!(parsed.assignment, assignment);
            assert_eq!(parsed.call.as_str(), "id");
            if !assignment.is_empty() {
                assert!(!format!("{parsed:?}").contains(assignment));
            }
        }
        let base = json!({"tool":"orbe_orca","namespace":null,"callId":"id",
            "arguments":{"action":"start","assignment":"One review"}});
        let mut missing_namespace = base.clone();
        missing_namespace
            .as_object_mut()
            .unwrap()
            .remove("namespace");
        assert!(OrcaCall::parse(&missing_namespace).is_none());
        for (key, value) in [
            ("callId", json!("")),
            ("callId", Value::Null),
            ("tool", json!("other")),
            ("namespace", json!("foreign")),
            ("arguments", json!("invalid")),
            ("arguments", json!({"action":"status","assignment":"work"})),
            ("arguments", json!({"action":"start","assignment":"\t"})),
            (
                "arguments",
                json!({"action":"start","assignment":"x".repeat(8193)}),
            ),
            (
                "arguments",
                json!({"action":"follow_up","assignment":"\u{0}"}),
            ),
            (
                "arguments",
                json!({"action":"start","assignment":"work","chat":"override"}),
            ),
        ] {
            let mut input = base.clone();
            input[key] = value;
            assert!(OrcaCall::parse(&input).is_none(), "{key}");
        }
    }
}
