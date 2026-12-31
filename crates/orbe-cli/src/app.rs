//! Finder launch. One main conversation, one private Codex child, no terminal.

use std::env;
use std::ffi::{OsStr, OsString};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use objc2::{MainThreadMarker, rc::autoreleasepool};
use objc2_app_kit::{NSAlert, NSAlertFirstButtonReturn};
use objc2_foundation::{NSString, ns_string};
use orbe_codex::{Error, Server};
use rustix::fs::{FileType, FlockOperation, Mode, OFlags, flock, fstat, mkdirat, open, openat};
use rustix::process::geteuid;
use tokio::sync::watch;
use tokio::time::{Instant, sleep};

use crate::{Options, Result, attach, capsule, input, run_session, session, voice, with_runtime};

const RETRY: Duration = Duration::from_millis(500);
const RETRY_LIMIT: Duration = Duration::from_secs(8);
const STABLE: Duration = Duration::from_secs(60);
const BINARIES: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
const USER_BINARIES: [&str; 5] = [
    ".local/bin",
    ".cargo/bin",
    ".volta/bin",
    ".local/share/mise/shims",
    ".asdf/shims",
];
static CHILD_PATH: OnceLock<OsString> = OnceLock::new();

pub(crate) fn child_path() -> Option<&'static OsStr> {
    CHILD_PATH.get().map(OsString::as_os_str)
}

pub(crate) fn resolve_binary(name: &str, path: &OsStr) -> PathBuf {
    env::split_paths(path)
        .map(|dir| dir.join(name))
        .find(|candidate| {
            candidate
                .metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
        .unwrap_or_else(|| PathBuf::from(name))
}

fn silence_stdio() -> Result<()> {
    // Redirect standard streams in-place instead of calling exec(). Replacing
    // the process image increments XNU's pidversion, which causes RunningBoard
    // and MenuBarAgent on macOS to reject the app's NSStatusItem XPC scenes.
    let null = open("/dev/null", OFlags::RDWR | OFlags::CLOEXEC, Mode::empty())?;
    rustix::stdio::dup2_stdin(&null)?;
    rustix::stdio::dup2_stdout(&null)?;
    rustix::stdio::dup2_stderr(&null)?;
    Ok(())
}

fn finder_path(home: Option<&Path>) -> OsString {
    let mut entries: Vec<PathBuf> = Vec::new();
    if let Some(home) = home.filter(|path| path.is_absolute()) {
        for relative in USER_BINARIES {
            let candidate = home.join(relative);
            let bytes = candidate.as_os_str().as_bytes();
            if !bytes.contains(&b':') && !bytes.contains(&0) && candidate.is_dir() {
                entries.push(candidate);
            }
        }
    }
    entries.extend(env::split_paths(BINARIES));
    env::join_paths(entries).unwrap_or_else(|_| OsString::from(BINARIES))
}

#[must_use = "dropping InstanceLock releases the single-instance file lock"]
struct InstanceLock {
    fd: OwnedFd,
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        // A child being spawned can briefly inherit the descriptor, and closing
        // ours would leave the lock held. Closing still releases it on failure.
        let _ = flock(&self.fd, FlockOperation::Unlock);
    }
}

fn acquire_instance_lock(assistant_cwd: &Path) -> Result<InstanceLock> {
    let orbe_dir = assistant_cwd
        .parent()
        .ok_or("missing Orbe application support directory")?;
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dir = open(orbe_dir, flags, Mode::empty())?;
    let fd = openat(
        &dir,
        "app.lock",
        OFlags::CREATE | OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?;
    let meta = fstat(&fd)?;
    if meta.st_uid != geteuid().as_raw()
        || FileType::from_raw_mode(meta.st_mode) != FileType::RegularFile
        || meta.st_mode & 0o077 != 0
    {
        return Err("invalid Orbe instance lock file".into());
    }
    match flock(&fd, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(InstanceLock { fd }),
        Err(rustix::io::Errno::WOULDBLOCK) => {
            Err("Orbe is already running. Check the menu bar or capsule.".into())
        }
        Err(error) => Err(error.into()),
    }
}

pub(super) fn run() -> Result<()> {
    let mtm = MainThreadMarker::new().ok_or("launch Orbe on the macOS main thread")?;
    loop {
        let Err(error) = launch(mtm) else {
            return Ok(());
        };
        let retry = autoreleasepool(|_| {
            let _ = capsule::application(mtm);
            let alert = NSAlert::new(mtm);
            alert.setMessageText(ns_string!("Orbe could not continue"));
            alert.setInformativeText(&NSString::from_str(&error.to_string()));
            alert.addButtonWithTitle(ns_string!("Try Again"));
            alert.addButtonWithTitle(ns_string!("Quit"));
            alert.window().orderFrontRegardless();
            alert.runModal() == NSAlertFirstButtonReturn
        });
        if !retry {
            return Err(error);
        }
    }
}

fn launch(mtm: MainThreadMarker) -> Result<()> {
    // Finder has no shell profile. Keep prompts, transcripts and answers out of
    // Console without exec(), so RunningBoard keeps the bundle's pidversion.
    silence_stdio()?;
    autoreleasepool(|_| capsule::application(mtm))?;
    let home = session::home()?;
    let path = CHILD_PATH.get_or_init(|| finder_path(Some(&home)));
    let cwd = workspace(&home).map_err(|error| {
        format!("Cannot open Orbe’s private assistant folder. Check permissions and symbolic links. {error}")
    })?;
    let _instance = acquire_instance_lock(&cwd)?;
    let directory = session::data_directory(&home, &cwd)?;
    let program = resolve_binary("codex", path);
    with_runtime(|runtime| {
        runtime.block_on(async {
            let mut server = None;
            let result = run_session(true, &cwd, None, async |lines, switch, port| {
                recover(&mut server, &program, &cwd, &directory, lines, switch, port).await
            })
            .await;
            // Closing Orbe never stops a server supplied to the CLI.
            let stopped = match server {
                Some(server) => server.stop().await,
                None => Ok(()),
            };
            result?;
            Ok(stopped?)
        })
    })
}

fn transient(error: &(dyn std::error::Error + 'static)) -> bool {
    // A failed send wraps the connection error that interrupted it.
    std::iter::successors(Some(error), |error| error.source())
        .find_map(|error| error.downcast_ref())
        .is_some_and(|error| {
            matches!(
                error,
                Error::Socket(_)
                    | Error::Disconnected
                    | Error::Timeout
                    | Error::Startup
                    | Error::Exited(_)
            )
        })
}

// Growing delays, then none. A conversation that lasted earns a full set again.
fn next_delay(previous: Option<Duration>, lasted: Duration) -> Option<Duration> {
    match previous {
        Some(delay) if lasted < STABLE => (delay < RETRY_LIMIT).then_some(delay * 2),
        _ => Some(RETRY),
    }
}

// The capsule and voice outlive each connection. Only the saved references
// cross over, so an interrupted request is looked up and never sent again.
async fn recover(
    server: &mut Option<Server>,
    program: &Path,
    cwd: &Path,
    directory: &Path,
    mut lines: input::Lines,
    switch: watch::Sender<bool>,
    port: &voice::Port,
) -> Result<()> {
    // Waiting cannot fix an installation that never started.
    *server = Some(Server::start(program, child_path(), cwd).await?);
    let mut delay = None;
    loop {
        let started = Instant::now();
        let connection = connect(server, program, cwd, directory, &mut lines, &switch, port);
        let Err(error) = connection.await else {
            return Ok(());
        };
        let lasted = if port.capsule.offline() {
            Duration::ZERO
        } else {
            started.elapsed()
        };
        delay = next_delay(delay, lasted).filter(|_| transient(&*error));
        let Some(pause) = delay else {
            return Err(error);
        };
        port.capsule.disconnected();
        sleep(pause).await;
    }
}

async fn connect(
    slot: &mut Option<Server>,
    program: &Path,
    cwd: &Path,
    directory: &Path,
    lines: &mut input::Lines,
    switch: &watch::Sender<bool>,
    port: &voice::Port,
) -> Result<()> {
    // Keep a server that outlived its connection. It may still be running a turn.
    slot.take_if(|server| !server.is_running());
    let server = match slot {
        Some(server) => server,
        None => slot.insert(Server::start(program, child_path(), cwd).await?),
    };
    let options = Options {
        socket: server.socket().to_owned(),
        resume: None,
        voice: true,
    };
    tokio::select! {
        status = server.exited() => Err(Error::Exited(status?).into()),
        result = attach(&options, cwd, directory, lines, switch, port) => result,
    }
}

pub(super) fn workspace(home: &Path) -> Result<PathBuf> {
    // Create each component relative to its verified parent. Even an existing
    // link in Application Support must never redirect creation or the child.
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut parent = open(home, flags, Mode::empty())?;
    for name in Path::new(session::ASSISTANT) {
        match mkdirat(&parent, name, Mode::RWXU) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
            Err(error) => return Err(error.into()),
        }
        parent = openat(&parent, name, flags, Mode::empty())?;
    }
    let meta = fstat(&parent)?;
    let cwd = home.join(session::ASSISTANT);
    if meta.st_uid != geteuid().as_raw() || meta.st_mode & 0o077 != 0 || cwd.canonicalize()? != cwd
    {
        return Err("Orbe needs a private assistant directory without symlinks".into());
    }
    Ok(cwd)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::{Port, tests::Server as Codex};
    use rustix::process::{Pid, Signal, kill_process};
    use serde_json::json;
    use std::fs::Permissions;
    use std::os::unix::fs::symlink;
    use tokio::net::UnixListener;
    use tokio::sync::mpsc::Sender;
    use tokio::time::{self, timeout};

    // Each process stands in for the CLI and links its socket to one listener,
    // where the test plays the App Server.
    struct Private {
        _dir: tempfile::TempDir,
        home: PathBuf,
        cwd: PathBuf,
        listener: UnixListener,
        program: PathBuf,
    }

    impl Private {
        fn new() -> Result<Self> {
            let dir = tempfile::tempdir_in("/tmp")?;
            let home = dir.path().canonicalize()?;
            let private = Self {
                cwd: workspace(&home)?,
                listener: UnixListener::bind(home.join("listener"))?,
                program: home.join("codex"),
                home,
                _dir: dir,
            };
            private.install("ln -s \"$home/listener\" \"${5#unix://}\"; exec /bin/sleep 120")?;
            Ok(private)
        }

        fn install(&self, body: &str) -> Result<()> {
            let home = self.home.display();
            let script =
                format!("#!/bin/sh\nhome='{home}'\necho $$ >> \"$home/started\"\n{body}\n");
            std::fs::write(&self.program, script)?;
            Ok(std::fs::set_permissions(
                &self.program,
                Permissions::from_mode(0o700),
            )?)
        }

        fn started(&self) -> Result<Vec<i32>> {
            let started = std::fs::read_to_string(self.home.join("started"))?;
            started.lines().map(|id| Ok(id.parse()?)).collect()
        }

        fn kill(&self) -> Result<()> {
            let latest = self.started()?.last().copied().and_then(Pid::from_raw);
            Ok(kill_process(latest.ok_or("no server")?, Signal::KILL)?)
        }

        async fn open(&self, resume: bool) -> Result<Codex> {
            Codex::connect(&self.listener, &self.cwd, resume, "on-request").await
        }

        // A new server first answers the readiness probe.
        async fn launched(&self, resume: bool) -> Result<Codex> {
            self.listener.accept().await?;
            self.open(resume).await
        }

        async fn run(
            &self,
            verify: impl AsyncFnOnce(&Port, Sender<String>, watch::Receiver<bool>) -> Result<()>,
        ) -> Result<()> {
            let port = Port::default();
            let (lines, clicks) = input::Lines::new(None);
            let (switch, enabled) = watch::channel(false);
            let mut server = None;
            let directory = self.home.join(".orbe");
            let session = Box::pin(recover(
                &mut server,
                &self.program,
                &self.cwd,
                &directory,
                lines,
                switch,
                &port,
            ));
            // Long enough for every retry on a paused clock.
            let (result, verified) = timeout(Duration::from_secs(120), async {
                tokio::join!(session, verify(&port, clicks, enabled))
            })
            .await?;
            if let Some(server) = server {
                server.stop().await?;
            }
            verified?;
            result
        }
    }

    async fn offline(port: &Port) {
        while !port.capsule.offline() {
            sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(port.capsule.label_for_test(), "Reconnecting Codex");
    }

    #[tokio::test]
    async fn a_dead_server_is_replaced_without_restarting_voice_or_resending() -> Result<()> {
        let private = Private::new()?;
        let project = private.home.join("Atlas");
        std::fs::create_dir(&project)?;
        private
            .run(async |port, clicks, mut enabled| {
                let mut codex = private.launched(false).await?;
                enabled.changed().await?;
                port.capsule.set_voice(capsule::Voice::Ready);
                let reply = voice::tests::ask(port, "Fix the test");
                codex
                    .reply("turn/start", json!({"turn":{"id":"first"}}))
                    .await?;
                codex
                    .send(json!({"method":"item/permissions/requestApproval","id":9,
                        "params":{"threadId":"session","turnId":"first","itemId":"permission",
                            "environmentId":"local","cwd":private.cwd,"reason":"Fix it",
                            "permissions":{"fileSystem":{"write":[project]}}}}))
                    .await?;
                while !port.capsule.awaiting_decision() {
                    sleep(Duration::from_millis(1)).await;
                }
                let stale = port.capsule.accept_click().ok_or("no approval")?;

                private.kill()?;
                offline(port).await;
                assert!(port.capsule.accept_click().is_none());
                assert!(port.capsule.busy());
                assert!(reply.await.is_err());
                clicks.send(stale).await?;

                let mut codex = private.launched(true).await?;
                // The lookup of the interrupted request, then of its unread reply.
                codex.answer("first", "Fixed.").await?;
                codex.answer("first", "Fixed.").await?;
                while port.capsule.offline() {
                    sleep(Duration::from_millis(1)).await;
                }
                assert_eq!(port.capsule.label_for_test(), "Reply ready");
                assert!(!enabled.has_changed()?);

                // Voice requests are never queued behind the stale click.
                while voice::tests::status(port)
                    .await?
                    .message
                    .contains("Nothing sent")
                {
                    tokio::task::yield_now().await;
                }
                let _reply = voice::tests::ask(port, "Next");
                let next = codex.frame().await?;
                assert_eq!(next["method"], "turn/start");
                assert_eq!(next["params"]["input"][0]["text"], "Next");
                codex
                    .send(json!({"id":next["id"],"result":{"turn":{"id":"second"}}}))
                    .await?;
                clicks.send("/detach".into()).await?;
                clicks.closed().await;
                Ok(())
            })
            .await?;
        let started = private.started()?;
        assert_eq!(started.len(), 2);
        assert_ne!(started[0], started[1]);
        Ok(())
    }

    #[tokio::test]
    async fn a_lost_connection_reattaches_to_the_same_server_and_leaves_the_send_unconfirmed()
    -> Result<()> {
        let private = Private::new()?;
        private
            .run(async |port, clicks, mut enabled| {
                let mut codex = private.launched(false).await?;
                enabled.changed().await?;
                let reply = voice::tests::ask(port, "Work");
                let sent = codex.frame().await?;
                assert_eq!(sent["method"], "turn/start");
                codex.close().await?;
                offline(port).await;
                assert!(reply.await.is_err());
                let early = voice::tests::ask(port, "Too early").await?;
                assert!(early.message.contains("Nothing sent"));

                let mut codex = private.open(true).await?;
                codex.answer("first", "Unrelated").await?;
                while port.capsule.offline() {
                    sleep(Duration::from_millis(1)).await;
                }
                let request = sent["params"]["clientUserMessageId"].as_str();
                assert_eq!(
                    port.capsule.accept_click(),
                    request.map(|id| format!("/abandon {id}"))
                );
                let blocked = voice::tests::ask(port, "Again").await?;
                assert!(blocked.message.contains("No new request was sent"));
                clicks.send("/detach".into()).await?;
                // Nothing was resent. The next frame is the detached connection closing.
                assert!(codex.frame().await.is_err());
                clicks.closed().await;
                Ok(())
            })
            .await?;
        assert_eq!(private.started()?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn retries_are_bounded_when_the_server_never_comes_back() -> Result<()> {
        let private = Private::new()?;
        let mut waited = Duration::ZERO;
        let error = private
            .run(async |port, clicks, mut enabled| {
                let _codex = private.launched(false).await?;
                enabled.changed().await?;
                private.install("exit 1")?;
                private.kill()?;
                offline(port).await;
                time::pause();
                let started = Instant::now();
                clicks.closed().await;
                waited = started.elapsed();
                time::resume();
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(transient(&*error), "{error}");
        assert!(waited >= Duration::from_secs(15), "{waited:?}");
        assert!(private.started()?.len() <= 6);
        Ok(())
    }

    #[tokio::test]
    async fn a_permission_mismatch_after_a_disconnect_is_not_retried() -> Result<()> {
        let private = Private::new()?;
        let error = private
            .run(async |port, clicks, mut enabled| {
                let mut codex = private.launched(false).await?;
                enabled.changed().await?;
                let _reply = voice::tests::ask(port, "Work");
                codex
                    .reply("turn/start", json!({"turn":{"id":"first"}}))
                    .await?;
                codex.close().await?;
                let weakened = Codex::connect(&private.listener, &private.cwd, true, "never").await;
                assert!(weakened.is_err());
                clicks.closed().await;
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(matches!(error.downcast_ref(), Some(Error::Permissions)));
        Ok(())
    }

    #[tokio::test]
    async fn an_installation_that_never_starts_is_reported_at_once() -> Result<()> {
        let private = Private::new()?;
        private.install("exit 1")?;
        let error = private
            .run(async |_, clicks, _| {
                clicks.closed().await;
                Ok(())
            })
            .await
            .unwrap_err();
        assert!(matches!(error.downcast_ref(), Some(Error::Exited(_))));
        assert_eq!(private.started()?.len(), 1);
        std::fs::remove_file(&private.program)?;
        let error = private.run(async |_, _, _| Ok(())).await.unwrap_err();
        assert!(matches!(error.downcast_ref(), Some(Error::Launch(_))));
        Ok(())
    }

    #[test]
    fn retry_delays_grow_until_a_conversation_lasts() {
        let mut delay = None;
        let delays: Vec<_> = std::iter::from_fn(|| {
            delay = next_delay(delay, Duration::ZERO);
            delay.map(|delay| delay.as_millis())
        })
        .collect();
        assert_eq!(delays, [500, 1000, 2000, 4000, 8000]);
        assert_eq!(next_delay(Some(RETRY_LIMIT), STABLE), Some(RETRY));
    }

    #[test]
    fn only_connection_failures_are_transient() {
        for error in [
            Error::Launch(std::io::ErrorKind::NotFound.into()),
            Error::Permissions,
            Error::Mismatch,
            Error::Protocol,
            Error::IncompleteHistory,
            Error::Rejected("thread/resume", None),
        ] {
            assert!(!transient(&error), "{error}");
        }
        let storage: orbe_storage::Error = std::io::Error::other("disk").into();
        assert!(!transient(&storage));
        for error in [Error::Disconnected, Error::Timeout] {
            type Sent = orbe_core::DispatchError<orbe_storage::Error, Error>;
            assert!(transient(&Sent::Send(error)));
        }
    }

    #[test]
    fn the_assistant_workspace_is_private_and_reused() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().canonicalize()?;
        let cwd = workspace(&home)?;
        assert_eq!(cwd, home.join("Library/Application Support/Orbe/Assistant"));
        assert_eq!(cwd.metadata()?.permissions().mode() & 0o777, 0o700);
        std::fs::write(cwd.join("keep"), [])?;
        assert_eq!(workspace(&home)?, cwd);
        assert!(cwd.join("keep").is_file());
        std::fs::set_permissions(&cwd, Permissions::from_mode(0o755))?;
        assert!(workspace(&home).is_err());
        Ok(())
    }

    #[test]
    fn assistant_creation_never_follows_a_link_to_another_project() -> Result<()> {
        for component in Path::new(session::ASSISTANT).ancestors().take(4) {
            let dir = tempfile::tempdir()?;
            let home = dir.path().canonicalize()?;
            let other = home.join("other");
            let link = home.join(component);
            std::fs::create_dir(&other)?;
            std::fs::create_dir_all(link.parent().unwrap())?;
            symlink(&other, link)?;
            assert!(workspace(&home).is_err());
            assert!(other.read_dir()?.next().is_none());
        }
        Ok(())
    }

    #[test]
    fn finder_path_prepends_existing_user_tool_dirs_before_system_binaries() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().canonicalize()?;
        let local_bin = home.join(".local/bin");
        let cargo_bin = home.join(".cargo/bin");
        std::fs::create_dir_all(&local_bin)?;
        std::fs::create_dir_all(&cargo_bin)?;

        let paths: Vec<_> = env::split_paths(&finder_path(Some(&home))).collect();
        assert_eq!(paths[0], local_bin);
        assert_eq!(paths[1], cargo_bin);
        assert_eq!(paths[2], PathBuf::from("/opt/homebrew/bin"));
        assert!(!paths.contains(&home.join(".volta/bin")));

        assert_eq!(finder_path(None), OsString::from(BINARIES));
        Ok(())
    }

    #[test]
    fn resolve_binary_skips_directories_and_non_executables() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        std::fs::create_dir_all(first.join("codex"))?;
        std::fs::create_dir_all(&second)?;
        let non_exec = first.join("orca");
        std::fs::write(&non_exec, b"#!/bin/sh\n")?;
        std::fs::set_permissions(&non_exec, Permissions::from_mode(0o600))?;
        let exec_codex = second.join("codex");
        std::fs::write(&exec_codex, b"#!/bin/sh\n")?;
        std::fs::set_permissions(&exec_codex, Permissions::from_mode(0o700))?;

        let path = env::join_paths([&first, &second])?;
        assert_eq!(resolve_binary("codex", &path), exec_codex);
        assert_eq!(resolve_binary("orca", &path), PathBuf::from("orca"));
        Ok(())
    }

    #[test]
    fn instance_lock_prevents_concurrent_finder_launches() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().canonicalize()?;
        let cwd = workspace(&home)?;
        let first = acquire_instance_lock(&cwd)?;
        let second = acquire_instance_lock(&cwd);
        assert!(
            second
                .err()
                .is_some_and(|error| error.to_string().contains("already running"))
        );
        // A child spawned by a parallel test inherits the descriptor until it
        // runs its program. Keep a copy to hold the worst case open.
        let inherited = first.fd.try_clone()?;
        drop(first);
        let third = acquire_instance_lock(&cwd)?;
        drop(third);
        drop(inherited);

        let lock = cwd.parent().unwrap().join("app.lock");
        std::fs::remove_file(&lock)?;
        let decoy = home.join("decoy");
        std::fs::write(&decoy, b"")?;
        symlink(&decoy, &lock)?;
        assert!(acquire_instance_lock(&cwd).is_err());
        Ok(())
    }
}
