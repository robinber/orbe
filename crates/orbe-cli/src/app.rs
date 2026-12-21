//! Finder launch. One selected project, one private Codex child, no terminal.

use std::env;
use std::fs::Permissions;
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use objc2::{MainThreadMarker, rc::autoreleasepool};
use objc2_app_kit::{NSAlert, NSModalResponseOK, NSOpenPanel};
use objc2_foundation::{NSString, ns_string};
use rustix::process::{Pid, Signal, kill_process};
use tokio::process::Child;
use tokio::time::{sleep, timeout};

use crate::{Options, Result, capsule, run_session, session, voice, with_runtime};

const FINDER: &str = "--finder";
const BINARIES: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

pub(super) fn run() -> Result<()> {
    let mtm = MainThreadMarker::new().ok_or("launch Orbe on the macOS main thread")?;
    let result = launch(mtm);
    if let Err(error) = &result {
        autoreleasepool(|_| {
            let alert = NSAlert::new(mtm);
            alert.setMessageText(ns_string!("Orbe could not continue"));
            alert.setInformativeText(&NSString::from_str(&error.to_string()));
            alert.runModal();
        });
    }
    result
}

fn launch(mtm: MainThreadMarker) -> Result<()> {
    // Replace this process once, before AppKit or Tokio starts. Finder has no
    // shell profile. Keep prompts, transcripts and answers out of Console.
    if env::args_os().nth(1).as_deref() != Some(FINDER.as_ref()) {
        return Err(Command::new(env::current_exe()?)
            .arg(FINDER)
            .env("PATH", BINARIES)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .exec()
            .into());
    }
    let Some(cwd) = autoreleasepool(|_| choose(mtm))? else {
        return Ok(());
    };
    let cwd = cwd.canonicalize()?;
    let directory = session::data_directory(&cwd)?;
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
            let mut server = tokio::process::Command::new("codex")
                .current_dir(&cwd)
                .args(["app-server", "--listen"])
                .arg(format!("unix://{}", options.socket.display()))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .map_err(|error| {
                    format!("Cannot start the Codex CLI. Check its installation. {error}")
                })?;
            supervise(&mut server, &options, &cwd, &directory).await
        })
    });
    let cleanup = private.close();
    result?;
    Ok(cleanup?)
}

fn choose(mtm: MainThreadMarker) -> Result<Option<PathBuf>> {
    capsule::application(mtm)?.activate();
    let panel = NSOpenPanel::openPanel(mtm);
    panel.setCanChooseDirectories(true);
    panel.setCanChooseFiles(false);
    panel.setAllowsMultipleSelection(false);
    panel.setPrompt(Some(ns_string!("Open Orbe")));
    let hint = match voice::shortcut() {
        Ok(shortcut) => format!("Hold {} to speak.", shortcut.escape_debug()),
        Err(error) => format!("Voice unavailable ({error})."),
    };
    panel.setMessage(Some(&NSString::from_str(&format!(
        "Choose a project. {hint} {}",
        voice::NOTICE,
    ))));
    if panel.runModal() != NSModalResponseOK {
        return Ok(None);
    }
    let project = panel
        .URL()
        .and_then(|url| url.to_file_path())
        .ok_or("select a local folder")?;
    Ok(Some(project))
}

async fn supervise(
    server: &mut Child,
    options: &Options,
    cwd: &Path,
    directory: &Path,
) -> Result<()> {
    let result = tokio::select! {
        status = server.wait() => {
            return Err(format!("Codex App Server stopped ({}). Check your Codex installation and account.", status?).into());
        }
        result = async {
            timeout(Duration::from_secs(10), ready(&options.socket)).await
                .map_err(|_| "Codex App Server did not start in time")??;
            run_session(options, cwd, directory, None).await
        } => result,
    };
    // Closing Orbe never stops a server supplied to the CLI.
    let stopped = stop(server).await;
    result?;
    stopped
}

async fn stop(server: &mut Child) -> Result<()> {
    // Only signal our own unreaped child. Let Codex remove its socket target.
    let Some(id) = server.id() else { return Ok(()) };
    let pid = Pid::from_raw(i32::try_from(id)?).ok_or("invalid Codex child ID")?;
    match kill_process(pid, Signal::INT) {
        Ok(()) | Err(rustix::io::Errno::SRCH) => {
            if let Ok(status) = timeout(Duration::from_secs(3), server.wait()).await {
                status?;
                return Ok(());
            }
        }
        Err(error) => {
            server.kill().await?;
            return Err(error.into());
        }
    }
    Ok(server.kill().await?)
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
        let options = Options {
            socket: dir.path().join("bad"),
            resume: None,
            voice: true,
        };
        std::fs::write(&options.socket, [])?;
        let mut child = tokio::process::Command::new("/bin/sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()?;
        let error = supervise(&mut child, &options, dir.path(), dir.path())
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
            .kill_on_drop(true)
            .spawn()?;
        assert_eq!(child.stdout.take().unwrap().read_u8().await?, b'x');
        stop(&mut child).await?;
        assert_eq!(child.wait().await?.signal(), Some(Signal::KILL.as_raw()));
        Ok(())
    }
}
