//! Finder accepts a single folder grant. Never echo a server-supplied profile.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use orbe_core::TurnId;
use serde_json::{Value, json};

use super::{Approval, Decision, Error, unsafe_character};
use crate::{OrcaAction, orca};

pub(super) struct Finder {
    protected: Vec<PathBuf>,
    local_turn: Option<TurnId>,
    requested: bool,
}

impl Finder {
    pub(super) fn new(home: &Path, workspace: &Path, socket: &Path) -> Result<Self, Error> {
        let mut protected = vec![
            workspace.parent().ok_or(Error::Mismatch)?.to_owned(),
            socket.parent().ok_or(Error::Mismatch)?.canonicalize()?,
            home.join(".orbe"),
            home.join(".codex"),
            home.join("Library/Application Support/Codex"),
        ];
        if let Some(path) = std::env::var_os("CODEX_HOME") {
            protected.push(workspace.join(path));
        }
        for root in &mut protected {
            if let Ok(path) = root.canonicalize() {
                *root = path;
            }
        }
        Ok(Self {
            protected,
            local_turn: None,
            requested: false,
        })
    }

    pub(super) fn started(&mut self, turn: &TurnId) {
        self.local_turn = Some(turn.clone());
        self.requested = false;
    }

    pub(super) fn review(&mut self, message: &Value, workspace: &Path, approval: &mut Approval) {
        approval.can_accept = false;
        match message["method"].as_str() {
            Some("item/permissions/requestApproval") => {
                if (!self.requested || approval.revised())
                    && self.local_turn.as_ref() == Some(&approval.turn)
                {
                    approval.write = self.write(&message["params"], workspace);
                }
                self.requested = true;
                if approval.write.is_some() {
                    approval.can_accept = true;
                    approval.can_decline = true;
                } else {
                    approval.refusal = Some(denied());
                }
            }
            Some("item/commandExecution/requestApproval" | "item/fileChange/requestApproval") => {
                approval.refusal = Some(json!({"decision":"decline"}));
            }
            _ if approval
                .orca
                .as_ref()
                .is_some_and(|p| p.action != OrcaAction::Status) =>
            {
                if self.requested && !approval.revised() {
                    approval.refusal = Some(orca::result(
                        false,
                        "A decision was already requested. Do not retry.",
                    ));
                }
                self.requested = true;
            }
            _ => {}
        }
    }

    fn write(&self, params: &Value, workspace: &Path) -> Option<Write> {
        if params["environmentId"] != "local"
            || params["cwd"].as_str() != workspace.to_str()
            || params["itemId"].as_str()?.trim().is_empty()
            || params.as_object()?.keys().any(|key| {
                !matches!(
                    key.as_str(),
                    "threadId"
                        | "turnId"
                        | "itemId"
                        | "environmentId"
                        | "startedAtMs"
                        | "cwd"
                        | "reason"
                        | "permissions"
                )
            })
        {
            return None;
        }
        let reason = params["reason"].as_str()?;
        let path = directory(&params["permissions"])?;
        if reason.trim().is_empty()
            || reason.len() > 4096
            || reason.chars().any(unsafe_character)
            || path.len() > 4096
            || path.chars().any(unsafe_character)
        {
            return None;
        }
        let path = Path::new(path);
        if !path.is_absolute()
            || self
                .protected
                .iter()
                .any(|root| root.starts_with(path) || path.starts_with(root))
        {
            return None;
        }
        Some(Write {
            identity: identity(path)?,
            path: path.to_owned(),
            reason: reason.to_owned(),
        })
    }
}

fn list(value: &Value) -> Option<&[Value]> {
    if value.is_null() {
        Some(&[])
    } else {
        value.as_array().map(Vec::as_slice)
    }
}

// Codex can send both the legacy list and its replacement. Both must
// describe exactly the same literal path when supplied together.
fn directory(profile: &Value) -> Option<&str> {
    let fs = &profile["fileSystem"];
    if profile
        .as_object()?
        .keys()
        .any(|key| !matches!(key.as_str(), "network" | "fileSystem"))
        || !profile["network"].is_null()
        || fs.as_object()?.keys().any(|key| {
            !matches!(
                key.as_str(),
                "write" | "entries" | "read" | "globScanMaxDepth"
            )
        })
        || !fs["globScanMaxDepth"].is_null()
        || !list(&fs["read"])?.is_empty()
    {
        return None;
    }
    let legacy = list(&fs["write"])?;
    let path = match (legacy, list(&fs["entries"])?) {
        ([path], []) => path.as_str()?,
        ([] | [_], [entry]) => {
            let path = entry["path"]["path"].as_str()?;
            if entry != &json!({"path":{"type":"path","path":path},"access":"write"}) {
                return None;
            }
            path
        }
        _ => return None,
    };
    legacy
        .first()
        .is_none_or(|other| other == path)
        .then_some(path)
}

fn identity(path: &Path) -> Option<(u64, u64)> {
    let meta = path.symlink_metadata().ok()?;
    (meta.is_dir() && path.canonicalize().ok()?.as_os_str() == path.as_os_str())
        .then_some((meta.dev(), meta.ino()))
}

fn denied() -> Value {
    json!({"permissions":{}, "scope":"turn"})
}

pub(super) struct Write {
    path: PathBuf,
    identity: (u64, u64),
    reason: String,
}

impl Write {
    pub(super) fn preview(&self) -> (&Path, &str) {
        (&self.path, &self.reason)
    }

    pub(super) fn refresh(&mut self) -> bool {
        if let Some(current) = identity(&self.path)
            && self.identity != current
        {
            self.identity = current;
            return true;
        }
        false
    }

    pub(super) fn reply(&self, decision: Decision) -> Value {
        if decision != Decision::AcceptOnce || identity(&self.path) != Some(self.identity) {
            return denied();
        }
        json!({"scope":"turn","permissions":{"fileSystem":{
            "write":[self.path],
            "entries":[{"path":{"type":"path","path":self.path},"access":"write"}]
        }}})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_permission_formats_require_one_identical_literal_write() {
        let entry = json!({"path":{"type":"path","path":"/project"},"access":"write"});
        for fs in [
            json!({"write":["/project"]}),
            json!({"entries":[entry]}),
            json!({"read":null,"write":["/project"],"entries":[entry]}),
        ] {
            assert_eq!(
                directory(&json!({"network":null,"fileSystem":fs})),
                Some("/project")
            );
        }
        for fs in [
            json!({}),
            json!({"write":["/project", "/second"]}),
            json!({"write":["/other"],"entries":[entry]}),
            json!({"entries":[entry,entry]}),
            json!({"entries":[entry],"read":["/"]}),
            json!({"write":["/project"],"entries":[{"path":entry["path"],"access":"read"}]}),
            json!({"write":["/project"],"entries":[{"path":{"type":"special","value":{"kind":"root"}},"access":"write"}]}),
            json!({"write":["/project"],"entries":[{"path":{"type":"glob_pattern","pattern":"*"},"access":"write"}]}),
            json!({"write":["/project"],"unknown":true}),
            json!({"write":["/project"],"globScanMaxDepth":1}),
        ] {
            assert!(directory(&json!({"fileSystem":fs})).is_none());
        }
        for extra in ["network", "unknown"] {
            let mut profile = json!({"fileSystem":{"write":["/project"]}});
            profile[extra] = json!({"enabled":true});
            assert!(directory(&profile).is_none());
        }
    }

    #[test]
    fn finder_rejects_protected_paths_and_ambiguous_requests() -> Result<(), Error> {
        let project = std::env::current_dir()?.canonicalize()?;
        let home = project.parent().unwrap();
        let workspace = home.join("Library/Application Support/Orbe/Assistant");
        let finder = Finder::new(home, &workspace, &home.join("orbe-cli/socket"))?;
        let params = json!({"itemId":"id","environmentId":"local","cwd":workspace,
            "reason":"Fix a test","permissions":{"fileSystem":{"write":[project]}}});
        assert!(finder.write(&params, &workspace).is_some());
        for path in [
            Path::new("/"),
            home,
            &workspace,
            &home.join(".codex"),
            &home.join(".orbe"),
            &home.join("orbe-cli"),
            &project.join(".."),
            &project.join("Cargo.toml"),
        ] {
            let mut request = params.clone();
            request["permissions"]["fileSystem"]["write"] = json!([path]);
            assert!(finder.write(&request, &workspace).is_none());
        }
        for (key, value) in [
            ("environmentId", json!("remote")),
            ("itemId", json!("")),
            ("reason", json!("hidden\nreason")),
            ("cwd", json!(project)),
            ("scope", json!("session")),
        ] {
            let mut request = params.clone();
            request[key] = value;
            assert!(finder.write(&request, &workspace).is_none(), "{key}");
        }
        Ok(())
    }
}
