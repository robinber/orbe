//! Finder launch. One main conversation, one private Codex child, no terminal.

use std::env;
use std::ffi::{OsStr, OsString};
use std::fs::Permissions;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use objc2::{MainThreadMarker, rc::autoreleasepool};
use objc2_app_kit::NSAlert;
use objc2_foundation::{NSString, ns_string};
use rustix::fs::{FileType, FlockOperation, Mode, OFlags, flock, fstat, mkdirat, open, openat};
use rustix::process::{Pid, Signal, geteuid, kill_process_group};
use tokio::process::Child;
use tokio::time::{sleep, timeout};

use crate::{Options, Result, capsule, run_session, session, with_runtime};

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
    _fd: OwnedFd,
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
        Ok(()) => Ok(InstanceLock { _fd: fd }),
        Err(rustix::io::Errno::WOULDBLOCK) => {
            Err("Orbe is already running. Check the menu bar or capsule.".into())
        }
        Err(error) => Err(error.into()),
    }
}

pub(super) fn run() -> Result<()> {
    let mtm = MainThreadMarker::new().ok_or("launch Orbe on the macOS main thread")?;
    let result = launch(mtm);
    if let Err(error) = &result {
        autoreleasepool(|_| {
            let _ = capsule::application(mtm);
            let alert = NSAlert::new(mtm);
            alert.setMessageText(ns_string!("Orbe could not continue"));
            alert.setInformativeText(&NSString::from_str(&error.to_string()));
            alert.window().orderFrontRegardless();
            alert.runModal();
        });
    }
    result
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
    let private = tempfile::Builder::new()
        .prefix("orbe-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in("/tmp")?;
    let options = Options {
        socket: private.path().join("codex.sock"),
        resume: None,
        voice: true,
    };
    let result = with_runtime(|runtime| {
        runtime.block_on(async {
            let mut server = tokio::process::Command::new(resolve_binary("codex", path))
                .env("PATH", path)
                .current_dir(&cwd)
                .args([
                    "app-server",
                    "--enable",
                    "request_permissions_tool",
                    "--listen",
                ])
                .arg(format!("unix://{}", options.socket.display()))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0)
                .kill_on_drop(true)
                .spawn()
                .map_err(|error| {
                    format!("Cannot start the Codex CLI. Check its installation. {error}")
                })?;
            let session = std::pin::pin!(run_session(&options, &cwd, &directory, None));
            supervise(&mut server, session).await
        })
    });
    let cleanup = private.close();
    result?;
    Ok(cleanup?)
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

async fn supervise(server: &mut Child, session: impl Future<Output = Result<()>>) -> Result<()> {
    let group = server
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(Pid::from_raw);
    let result = tokio::select! {
        status = server.wait() => {
            if let Some(pid) = group {
                let _ = kill_process_group(pid, Signal::KILL);
            }
            return Err(format!("Codex App Server stopped ({}). Check your Codex installation and account.", status?).into());
        }
        result = session => result,
    };
    // Closing Orbe never stops a server supplied to the CLI.
    let stopped = stop(server).await;
    result?;
    stopped
}

async fn stop(server: &mut Child) -> Result<()> {
    // Only signal our own unreaped child's process group. Let Codex remove its socket target.
    let Some(id) = server.id() else { return Ok(()) };
    let pid = Pid::from_raw(i32::try_from(id)?).ok_or("invalid Codex child ID")?;
    match kill_process_group(pid, Signal::INT) {
        Ok(()) | Err(rustix::io::Errno::SRCH) => {
            if let Ok(status) = timeout(Duration::from_secs(3), server.wait()).await {
                let _ = kill_process_group(pid, Signal::KILL);
                status?;
                return Ok(());
            }
        }
        Err(error) => {
            let _ = kill_process_group(pid, Signal::KILL);
            server.kill().await?;
            return Err(error.into());
        }
    }
    let _ = kill_process_group(pid, Signal::KILL);
    Ok(server.kill().await?)
}

pub(super) async fn wait_for_socket(socket: &Path) -> Result<()> {
    timeout(Duration::from_secs(10), ready(socket))
        .await
        .map_err(|_| "Codex App Server did not start in time")?
}

async fn ready(socket: &Path) -> Result<()> {
    loop {
        // Codex can put a symlink in the freshly created private directory.
        match tokio::fs::metadata(socket).await {
            Ok(meta) if meta.file_type().is_socket() => return Ok(()),
            Ok(_) => return Err("unexpected file at the Codex socket path".into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                sleep(Duration::from_millis(25)).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::{fs::symlink, net::UnixListener};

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

    #[tokio::test]
    async fn accepts_codex_socket_links_but_not_ordinary_files() -> Result<()> {
        let dir = tempfile::tempdir_in("/tmp")?;
        let socket = dir.path().join("socket");
        let _listener = UnixListener::bind(&socket)?;
        let link = dir.path().join("codex.sock");
        symlink(&socket, &link)?;
        timeout(Duration::from_secs(2), ready(&link)).await??;
        std::fs::remove_file(&socket)?;
        std::fs::write(&socket, [])?;
        assert!(
            timeout(Duration::from_secs(2), ready(&link))
                .await?
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_broken_startup_reaps_the_private_server() -> Result<()> {
        use std::os::unix::process::ExitStatusExt;
        let dir = tempfile::tempdir()?;
        let socket = dir.path().join("bad");
        std::fs::write(&socket, [])?;
        let mut child = tokio::process::Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        let error = supervise(&mut child, wait_for_socket(&socket))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("unexpected file"));
        assert!(child.id().is_none());
        assert_eq!(child.wait().await?.signal(), Some(Signal::INT.as_raw()));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn an_unresponsive_server_is_killed_after_the_grace_period() -> Result<()> {
        use std::os::unix::process::ExitStatusExt;
        use tokio::io::AsyncReadExt;
        let mut child = tokio::process::Command::new("/bin/sh")
            .args(["-c", "trap '' INT; printf x; exec /bin/sleep 120"])
            .stdout(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        assert_eq!(child.stdout.take().unwrap().read_u8().await?, b'x');
        stop(&mut child).await?;
        assert_eq!(child.wait().await?.signal(), Some(Signal::KILL.as_raw()));
        Ok(())
    }

    #[tokio::test]
    async fn graceful_shutdown_also_cleans_up_surviving_process_group_members() -> Result<()> {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut child = tokio::process::Command::new("/bin/sh")
            .args([
                "-c",
                "(trap '' INT; exec /bin/sleep 120) & echo $!; exec /bin/sleep 120",
            ])
            .stdout(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .await?;
        let grandchild = Pid::from_raw(line.trim().parse::<i32>()?).ok_or("invalid grandchild")?;
        assert!(rustix::process::test_kill_process(grandchild).is_ok());
        stop(&mut child).await?;
        timeout(Duration::from_secs(2), async {
            while rustix::process::test_kill_process(grandchild) != Err(rustix::io::Errno::SRCH) {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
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
        drop(first);
        let third = acquire_instance_lock(&cwd)?;
        drop(third);

        let lock = cwd.parent().unwrap().join("app.lock");
        std::fs::remove_file(&lock)?;
        let decoy = home.join("decoy");
        std::fs::write(&decoy, b"")?;
        symlink(&decoy, &lock)?;
        assert!(acquire_instance_lock(&cwd).is_err());
        Ok(())
    }
}
