use super::*;
use crate::Result;
use crate::session::{DelegationStatus, Local, Observation, ReceiptObserver};
use orbe_core::delegation::{CallId, ChatId, ChatStatus, DelegationStore, ReceiptId, Target};
use orbe_core::storage::Storage;
use orbe_core::{Conversation, ThreadId, TurnId};
use orbe_storage::SqliteStore;

struct Registry(Vec<Project>);

impl Worktrees for Registry {
    type Error = &'static str;

    fn worktrees(&self) -> impl Future<Output = std::result::Result<Vec<Project>, Self::Error>> {
        std::future::ready(Ok(self.0.clone()))
    }
}

impl ReceiptObserver for Registry {
    type Error = &'static str;

    fn observe(
        &self,
        chat: &ChatId,
        receipt: &ReceiptId,
        _audit: Option<&orbe_core::storage::RequestId>,
    ) -> impl Future<Output = std::result::Result<Observation<Self::Error>, Self::Error>> {
        assert_eq!(chat.as_str(), "first");
        assert_eq!(receipt.as_str(), "first");
        std::future::ready(Ok(Observation::ChatReplied {
            latest_chat_report: Ok(Some("Private report".into())),
        }))
    }
}

#[tokio::test]
async fn discovery_ignores_stale_and_private_rows_before_counting_homonyms() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path().canonicalize()?;
    let mut rows = Vec::new();
    for (n, name) in [
        "", ASSISTANT, ".orbe", "deleted", "alias", "a/Atlas", "b/Atlas", "Orion",
    ]
    .iter()
    .enumerate()
    {
        let path = if name.is_empty() {
            home.clone()
        } else {
            home.join(name)
        };
        match *name {
            "deleted" => {}
            "alias" => fs::symlink(&home, &path).await?,
            _ => fs::create_dir_all(&path).await?,
        }
        rows.push(Project::new(
            path.to_str().unwrap(),
            &format!("instance-{n}"),
        )?);
    }
    let source = Registry(rows);
    let valid = registered(&source, &home).await?;
    assert_eq!(valid.len(), 3);
    assert_eq!(resolve(&source, &home, "oRiOn").await?.name(), "Orion");
    let first = home.join("a/Atlas");
    let name = first.to_str().unwrap();
    assert_eq!(resolve(&source, &home, name).await?.path(), name);
    let message = resolve(&source, &home, "ATLAS").await.unwrap_err();
    assert!(message.contains("a/Atlas") && message.contains("b/Atlas"));
    assert!(!message.contains("Orion"));
    for name in [
        "",
        "At",
        "a/Atlas",
        "alias",
        "deleted",
        "Assistant",
        home.to_str().unwrap(),
    ] {
        assert!(resolve(&source, &home, name).await.is_err());
    }
    assert_eq!(
        candidates(&vec![valid[0].clone(); 24])
            .matches("a/Atlas")
            .count(),
        16
    );
    Ok(())
}

#[tokio::test]
async fn spoken_project_checks_never_fall_back_to_the_latest_other_chat() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let home = dir.path().canonicalize()?;
    let data = home.join(".orbe");
    let main = Conversation::new(ThreadId::new("thread")?, home.join(ASSISTANT));
    fs::create_dir_all(main.workspace()).await?;
    let store = SqliteStore::open(&data).await?;
    let mut registry = Registry(Vec::new());
    for (name, id) in [("Atlas", "first"), ("Orion", "second")] {
        let path = home.join(name);
        fs::create_dir(&path).await?;
        let project = Project::new(path.to_str().unwrap(), id)?;
        let (session, parent) = store.record_intent(&main).await?;
        let turn = TurnId::new(id)?;
        let call = CallId::new(id)?;
        let chat = ChatId::new(id)?;
        store.acknowledge(&session, &parent, &turn).await?;
        store
            .begin_for_project(&session, &parent, &turn, &call, Target::New, Some(&project))
            .await?;
        if id == "first" {
            let reopened = SqliteStore::open(&data).await?;
            let local = Local {
                assistant_home: Some(home.clone()),
                session: reopened.load(main.workspace()).await?,
                store: reopened,
                preview: None,
                incomplete: false,
                #[cfg(target_os = "macos")]
                verification: None,
            }
            .inspection();
            assert!(
                local
                    .spoken_status("What about Boreal?", None, false, &registry)
                    .await
                    .is_err()
            );
            assert_eq!(
                local
                    .spoken_status("Repeat the last answer", None, true, &registry)
                    .await?,
                None
            );
        }
        store.record_chat(&session, &call, &chat).await?;
        store
            .record_receipt(&session, &call, &chat, &ReceiptId::new(id)?)
            .await?;
        store.finish_displayed(&session, &parent, &turn).await?;
        registry.0.push(project);
    }
    drop(store);
    let store = SqliteStore::open(&data).await?;
    let local = Local {
        assistant_home: Some(home),
        session: store.load(main.workspace()).await?,
        store,
        preview: None,
        incomplete: false,
        #[cfg(target_os = "macos")]
        verification: None,
    }
    .inspection();
    for (utterance, selector, progress) in [
        ("Results for Atlas?", Some("atlas"), false),
        ("And ATLAS?", None, false),
    ] {
        let replied = DelegationStatus::Current {
            status: ChatStatus::Replied,
            report_available: true,
        };
        assert_eq!(
            local
                .spoken_status(utterance, selector, progress, &registry)
                .await?,
            Some((Some("Atlas".into()), replied))
        );
    }
    for (utterance, selector) in [
        ("And Atlas?", Some("Orion")),
        ("What progress?", None),
        ("Atlas and Orion?", None),
        ("AtlasTwo?", Some("Atlas")),
        ("Atlas.docs?", None),
    ] {
        assert!(
            local
                .spoken_status(utterance, selector, false, &registry)
                .await
                .is_err()
        );
    }
    registry.0[0] = Project::new(registry.0[0].path(), "replacement")?;
    assert_eq!(
        local.spoken_status("Atlas", None, true, &registry).await?,
        Some((Some("Atlas".into()), DelegationStatus::Unavailable))
    );
    Ok(())
}

#[test]
fn a_longer_spoken_name_never_selects_the_shorter_one_inside_it() {
    let projects: Vec<String> = [
        "/work/lexis",
        "/work/lexis-training",
        "/work/lexis_research",
        "/work/a/Atlas",
        "/work/b/Atlas",
    ]
    .map(String::from)
    .into();
    for (transcript, selector, expected) in [
        ("Où en est lexis ?", None, "lexis"),
        ("Où en est Lexis training ?", None, "lexis-training"),
        ("Où en est lexis-training ?", None, "lexis-training"),
        ("Et LEXIS RESEARCH.", None, "lexis_research"),
        ("Lexis training ?", Some("lexis training"), "lexis-training"),
        ("Lexis training ?", Some("Lexis-Training"), "lexis-training"),
        ("Lexis, oui, lexis ?", Some("lexis"), "lexis"),
        ("Le projet Lexis ?", Some("projet lexis"), "lexis"),
        (
            "Le projet lexis training ?",
            Some("projet Lexis-training"),
            "lexis-training",
        ),
        ("Et /work/b/Atlas ?", None, "/work/b/Atlas"),
    ] {
        assert_eq!(
            spoken(&projects, transcript, selector),
            Ok(Some(expected)),
            "{transcript}"
        );
    }
    for (transcript, selector) in [
        ("Lexis training ?", Some("lexis")),
        ("Le projet lexis training ?", Some("projet lexis")),
        ("Lexis ?", Some("projet lexis")),
        ("Lexis ?", Some("lexis-training")),
        ("Lexis et lexis training ?", None),
        ("Et Atlas ?", None),
        ("Et la formation ?", Some("lexis-training")),
    ] {
        assert_eq!(spoken(&projects, transcript, selector), Err(CLARIFY));
    }
    for transcript in ["Lexistraining ?", "lexis.training ?", "lexis-training-v2 ?"] {
        assert_eq!(spoken(&projects, transcript, None), Ok(None));
    }
}
