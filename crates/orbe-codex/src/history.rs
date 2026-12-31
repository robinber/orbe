use std::collections::HashSet;

use orbe_core::storage::PendingRequest;
use orbe_core::{ConversationError, TurnId};
use serde_json::{Value, json};

use crate::{Client, Error, History, Status, string};

const PAGE_SIZE: u32 = 8;
const MAX_PAGES: usize = 32;

// Turn IDs and states only.
const BARE: &str = "notLoaded";
// The first user message and the final answer, without command output.
const SUMMARY: &str = "summary";
const FULL: &str = "full";

fn items(turn: &Value) -> Result<&[Value], Error> {
    if turn
        .get("itemsView")
        .is_some_and(|view| view != FULL && view != SUMMARY)
    {
        return Err(Error::IncompleteHistory);
    }
    turn["items"]
        .as_array()
        .map(Vec::as_slice)
        .ok_or(Error::Protocol)
}

impl History {
    fn parse(turn: &Value) -> Result<Self, Error> {
        let reply = items(turn)?
            .iter()
            .rev()
            .find(|item| item["type"] == "agentMessage")
            .map(|item| string(&item["text"]).map(str::to_owned))
            .transpose()?;
        Ok(Self {
            id: TurnId::new(string(&turn["id"])?)?,
            status: Status::parse(turn)?,
            reply,
        })
    }
}

// An acknowledged turn ID is authoritative. Without it only an exact, unique
// client ID on a user message can link the request to a turn.
fn scan_page(
    found: &mut Option<History>,
    page: &Value,
    pending: &PendingRequest,
    active: Option<&TurnId>,
) -> Result<Option<String>, Error> {
    for turn in page["data"].as_array().ok_or(Error::Protocol)? {
        let matches = if let Some(id) = &pending.turn {
            usize::from(string(&turn["id"])? == id.as_str())
        } else {
            // A summary omits messages added to a turn that was already running.
            if turn["itemsView"] != FULL {
                return Err(Error::IncompleteHistory);
            }
            items(turn)?
                .iter()
                .filter(|item| {
                    item["type"] == "userMessage" && item["clientId"] == pending.id.as_str()
                })
                .count()
        };
        if matches == 0 && Status::parse(turn)? == Status::InProgress {
            // A rejoined turn can become visible before its user message.
            let observing =
                pending.turn.is_none() && active.is_some_and(|id| turn["id"] == id.as_str());
            if !observing {
                return Err(ConversationError::TurnInProgress.into());
            }
        }
        if matches > 1 || (matches == 1 && found.is_some()) {
            return Err(Error::AmbiguousHistory);
        }
        if matches == 1 {
            *found = Some(History::parse(turn)?);
        }
    }
    if pending.turn.is_some() && found.is_some() {
        return Ok(None);
    }
    next_cursor(page)
}

fn next_cursor(page: &Value) -> Result<Option<String>, Error> {
    match page.get("nextCursor") {
        Some(Value::Null) => Ok(None),
        Some(Value::String(cursor)) if !cursor.is_empty() => Ok(Some(cursor.clone())),
        _ => Err(Error::IncompleteHistory),
    }
}

impl Client {
    async fn page(&mut self, view: &str, limit: u32, cursor: Option<&str>) -> Result<Value, Error> {
        let mut params = json!({
            "threadId": self.conversation.thread_id().as_str(),
            "itemsView": view, "sortDirection": "desc", "limit": limit
        });
        if let Some(cursor) = cursor {
            params["cursor"] = json!(cursor);
        }
        self.rpc.request("thread/turns/list", params).await
    }

    /// Return the eight most recent turns in chronological order without
    /// changing the active turn or the displayed-history cursor.
    ///
    /// # Errors
    ///
    /// Returns runtime or protocol failures when the page cannot be verified.
    pub async fn history(&mut self) -> Result<Vec<History>, Error> {
        let page = self.page(SUMMARY, PAGE_SIZE, None).await?;
        let history = page["data"]
            .as_array()
            .ok_or(Error::Protocol)?
            .iter()
            .rev()
            .map(History::parse)
            .collect::<Result<Vec<_>, _>>()?;
        if history.iter().any(|entry| {
            self.conversation.active_turn() == Some(&entry.id) && entry.status != Status::InProgress
        }) {
            self.terminal_seen = true;
            self.approvals.clear_pending();
        }
        Ok(history)
    }

    /// Read a specific reply from this thread without rejoining or finishing a turn.
    ///
    /// # Errors
    ///
    /// Rejects duplicate matches, invalid responses and incomplete searches
    /// after 32 pages. A missing reply is never replaced with a newer one.
    pub async fn result(&mut self, expected: &TurnId) -> Result<Option<History>, Error> {
        let mut cursor = None;
        for _ in 0..MAX_PAGES {
            let page = self.page(SUMMARY, PAGE_SIZE, cursor.as_deref()).await?;
            let mut found = None;
            for turn in page["data"].as_array().ok_or(Error::Protocol)? {
                if string(&turn["id"])? == expected.as_str() {
                    if found.is_some() {
                        return Err(Error::AmbiguousHistory);
                    }
                    found = Some(History::parse(turn)?);
                }
            }
            if found.is_some() {
                return Ok(found);
            }
            cursor = next_cursor(&page)?;
            if cursor.is_none() {
                return Ok(None);
            }
        }
        Err(Error::IncompleteHistory)
    }

    pub(super) async fn restore(&mut self) -> Result<Option<History>, Error> {
        let page = self.page(SUMMARY, 1, None).await?;
        let Some(turn) = page["data"].as_array().ok_or(Error::Protocol)?.first() else {
            return Ok(None);
        };
        let history = History::parse(turn)?;
        let thread = self.conversation.thread_id().clone();
        self.conversation.begin(&thread, history.id.clone())?;
        if history.status == Status::InProgress {
            self.rejoined = true;
        } else {
            self.finish(&thread, &history.id)?;
        }
        Ok(Some(history))
    }

    // IDs of the turns newer than a known one. None if it is out of reach.
    async fn newer_than(&mut self, known: &TurnId) -> Result<Option<HashSet<String>>, Error> {
        let mut newer = HashSet::new();
        let mut cursor = None;
        for _ in 0..MAX_PAGES {
            let page = self.page(BARE, PAGE_SIZE, cursor.as_deref()).await?;
            for turn in page["data"].as_array().ok_or(Error::Protocol)? {
                let id = string(&turn["id"])?;
                if id == known.as_str() {
                    return Ok(Some(newer));
                }
                newer.insert(id.to_owned());
            }
            cursor = next_cursor(&page)?;
            if cursor.is_none() {
                break;
            }
        }
        Ok(None)
    }

    /// Find a pending send without resubmitting it or guessing from the latest turn.
    /// Without a receipt, `known` is a turn that finished before the send. Only newer
    /// turns can match. If it is absent or out of reach, a missing match is reported
    /// only after reaching the end of the available history.
    ///
    /// # Errors
    ///
    /// Rejects ambiguous matches, conflicting active turns or history still
    /// incomplete after 32 pages of up to eight turns each.
    pub async fn recover(
        &mut self,
        pending: &PendingRequest,
        known: Option<&TurnId>,
    ) -> Result<Option<History>, Error> {
        let (view, mut unread) = match (&pending.turn, known) {
            (Some(_), _) => (SUMMARY, None),
            (None, Some(known)) => (FULL, self.newer_than(known).await?),
            (None, None) => (FULL, None),
        };
        if unread.as_ref().is_some_and(HashSet::is_empty) {
            return Ok(None);
        }
        let mut found = None;
        let mut cursor = None;
        for _ in 0..MAX_PAGES {
            let limit = unread.as_ref().map_or(PAGE_SIZE, |ids| {
                u32::try_from(ids.len()).map_or(PAGE_SIZE, |len| len.min(PAGE_SIZE))
            });
            let page = self.page(view, limit, cursor.as_deref()).await?;
            cursor = scan_page(&mut found, &page, pending, self.conversation.active_turn())?;
            // Another client can add turns between the two passes. Read on until
            // every turn seen in the first one has been checked.
            if let Some(ids) = &mut unread {
                for turn in page["data"].as_array().ok_or(Error::Protocol)? {
                    ids.remove(string(&turn["id"])?);
                }
                if ids.is_empty() {
                    cursor = None;
                }
            }
            if cursor.is_some() {
                continue;
            }

            // A turn can finish between the initial snapshot and the lookup.
            if let Some(history) = &found {
                let thread = self.conversation.thread_id().clone();
                if history.status == Status::InProgress {
                    self.conversation.begin(&thread, history.id.clone())?;
                    self.rejoined = true;
                } else if self.conversation.active_turn() == Some(&history.id) {
                    self.finish(&thread, &history.id)?;
                }
            }
            return Ok(found);
        }
        Err(Error::IncompleteHistory)
    }
}

#[cfg(test)]
mod tests {
    use orbe_core::storage::{PendingRequest, RequestId};
    use orbe_core::{ConversationError, TurnId};
    use serde_json::{Value, json};

    use super::{Error, scan_page};

    fn request() -> Result<PendingRequest, Error> {
        Ok(PendingRequest {
            id: RequestId::new("intent")?,
            turn: None,
        })
    }

    fn turn(id: &str, client: &str) -> Value {
        json!({"id":id,"status":"completed","itemsView":"full","items":[
            {"type":"userMessage","clientId":client},
            {"type":"agentMessage","text":id}
        ]})
    }

    #[test]
    fn exact_turn_receipt_outranks_other_message_ids() -> Result<(), Error> {
        let mut pending = request()?;
        pending.turn = Some(TurnId::new("receipt")?);
        let mut receipt = turn("receipt", "unused");
        receipt["items"][0]["clientId"] = Value::Null;
        let page = json!({"data":[turn("wrong", "intent"), receipt], "nextCursor":"older"});
        let mut found = None;
        assert_eq!(scan_page(&mut found, &page, &pending, None)?, None);
        assert_eq!(found.ok_or(Error::Protocol)?.id.as_str(), "receipt");
        Ok(())
    }

    #[test]
    fn unacknowledged_send_needs_one_exact_user_message_across_pages() -> Result<(), Error> {
        let pending = request()?;
        let mut found = None;
        let mut latest = turn("latest", "intent-2");
        latest["items"][1]["clientId"] = json!("intent");
        let page = json!({"data":[latest],"nextCursor":"opaque"});
        assert_eq!(
            scan_page(&mut found, &page, &pending, None)?.as_deref(),
            Some("opaque")
        );
        assert!(found.is_none());
        let older = json!({"data":[turn("older","intent")],"nextCursor":"more"});
        assert_eq!(
            scan_page(&mut found, &older, &pending, None)?.as_deref(),
            Some("more")
        );
        assert_eq!(
            found.as_ref().and_then(|history| history.reply.as_deref()),
            Some("older")
        );
        let last = json!({"data":[turn("duplicate","intent")],"nextCursor":null});
        assert!(matches!(
            scan_page(&mut found, &last, &pending, None),
            Err(Error::AmbiguousHistory)
        ));
        Ok(())
    }

    #[test]
    fn unique_user_message_recovers_but_repeated_ids_in_one_turn_do_not() -> Result<(), Error> {
        let pending = request()?;
        let mut found = None;
        let mut page = json!({"data":[turn("recovered", "intent")],"nextCursor":null});
        assert_eq!(scan_page(&mut found, &page, &pending, None)?, None);
        assert_eq!(found.ok_or(Error::Protocol)?.id.as_str(), "recovered");
        page["data"][0]["items"][1] = json!({"type":"userMessage","clientId":"intent"});
        assert!(matches!(
            scan_page(&mut None, &page, &pending, None),
            Err(Error::AmbiguousHistory)
        ));
        Ok(())
    }

    #[test]
    fn newly_active_turn_blocks_recovery_and_release() -> Result<(), Error> {
        let mut pending = request()?;
        let mut other = turn("other", "unrelated");
        other["status"] = json!("inProgress");
        let page = json!({"data":[other, turn("old", "intent")],"nextCursor":null});
        for receipt in [None, Some(TurnId::new("old")?)] {
            pending.turn = receipt;
            assert!(matches!(
                scan_page(&mut None, &page, &pending, None),
                Err(Error::Conversation(ConversationError::TurnInProgress))
            ));
        }
        let no_match = json!({"data":[other], "nextCursor":null});
        assert!(scan_page(&mut None, &no_match, &request()?, None).is_err());
        Ok(())
    }

    #[test]
    fn existing_active_turn_can_wait_for_client_id() -> Result<(), Error> {
        let pending = request()?;
        let active = TurnId::new("observed")?;
        let mut found = None;
        let page = json!({"data":[{"id":"observed","status":"inProgress",
            "itemsView":"full","items":[]}],"nextCursor":null});
        assert_eq!(scan_page(&mut found, &page, &pending, Some(&active))?, None);
        assert!(found.is_none());
        Ok(())
    }

    #[test]
    fn missing_history_evidence_stays_uncertain() -> Result<(), Error> {
        let pending = request()?;
        let mut found = None;
        let empty = json!({"data":[], "nextCursor":null});
        assert_eq!(scan_page(&mut found, &empty, &pending, None)?, None);
        assert!(found.is_none());
        for page in [
            json!({"data":[]}),
            json!({"data":[{"itemsView":"summary","items":[]}],"nextCursor":null}),
        ] {
            assert!(matches!(
                scan_page(&mut found, &page, &pending, None),
                Err(Error::IncompleteHistory)
            ));
        }
        Ok(())
    }
}
