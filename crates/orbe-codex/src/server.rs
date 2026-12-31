use std::ffi::OsStr;
use std::fs::Permissions;
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use orbe_process::Group;
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::time::{sleep, timeout};

use crate::Error;

const START_LIMIT: Duration = Duration::from_secs(10);
const STOP_LIMIT: Duration = Duration::from_secs(3);

/// A private App Server owned by the caller. It ends shortly after this value is
/// dropped or the caller crashes.
///
/// Prefer [`Self::stop`], which lets Codex remove its own files first.
#[derive(Debug)]
#[must_use = "dropping Server ends its process group"]
pub struct Server {
    process: Group,
    socket: PathBuf,
}

impl Server {
    /// Spawn it in `directory` and wait until its socket accepts connections.
    /// Cancelling the wait drops the server.
    ///
    /// # Errors
    ///
    /// Reports a CLI that cannot run, exits early or never opens a valid socket.
    pub async fn start(
        program: &Path,
        path: Option<&OsStr>,
        directory: &Path,
    ) -> Result<Self, Error> {
        let private = tempfile::Builder::new()
            .prefix("orbe-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in("/tmp")?;
        let socket = private.path().join("codex.sock");
        let mut command = Command::new(program);
        if let Some(path) = path {
            command.env("PATH", path);
        }
        command
            .current_dir(directory)
            .args([
                "app-server",
                "--enable",
                "request_permissions_tool",
                "--listen",
            ])
            .arg(format!("unix://{}", socket.display()))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let process = Group::spawn(&mut command, Some(&socket)).map_err(Error::Launch)?;
        // From here the group removes the folder, whichever way it ends.
        let _ = private.keep();
        let mut server = Self { process, socket };
        let started = tokio::select! {
            status = server.process.exited() => Err(match status {
                Ok(status) => Error::Exited(status),
                Err(error) => Error::Launch(error),
            }),
            ready = timeout(START_LIMIT, ready(&server.socket)) => {
                ready.unwrap_or(Err(Error::Startup))
            }
        };
        if let Err(error) = started {
            // The reason it never started matters more than a failed cleanup.
            let _ = server.stop().await;
            return Err(error);
        }
        Ok(server)
    }

    /// Path for [`crate::Client`] connections, valid while the server lives.
    #[must_use]
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Whether the server process is still alive.
    pub fn is_running(&mut self) -> bool {
        self.process.is_running()
    }

    /// Resolves when the server process ends. Cancel-safe.
    ///
    /// # Errors
    ///
    /// Fails if the operating system cannot report the process status.
    pub async fn exited(&mut self) -> io::Result<ExitStatus> {
        self.process.exited().await
    }

    /// Interrupt, wait briefly, then kill the group and remove the private directory.
    ///
    /// # Errors
    ///
    /// Fails if the process cannot be reaped or its directory cannot be removed.
    pub async fn stop(mut self) -> Result<(), Error> {
        self.process.stop(STOP_LIMIT).await.map_err(Error::Stop)
    }
}

async fn ready(socket: &Path) -> Result<(), Error> {
    loop {
        // Codex can put a symlink in the freshly created private directory.
        let opened = match tokio::fs::metadata(socket).await {
            Ok(meta) if meta.file_type().is_socket() => UnixStream::connect(socket).await.map(drop),
            Ok(_) => Err(io::Error::other("unexpected file at the socket path")),
            Err(error) => Err(error),
        };
        match opened {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                sleep(Duration::from_millis(25)).await;
            }
            result => return Ok(result?),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as StdError;
    use std::fs;
    use std::os::unix::{fs::symlink, net::UnixListener};

    use rustix::io::Errno;
    use rustix::process::{Pid, test_kill_process};
    use tokio::net::UnixSocket;

    use super::*;

    type Result<T> = std::result::Result<T, Box<dyn StdError>>;
    const WAIT: Duration = Duration::from_secs(10);

    // Stands in for the CLI. `$5` is the socket URL Codex receives. A body that
    // traps INT loops in the foreground, as the shell's `wait` can miss a signal.
    fn fake(directory: &Path, body: &str) -> Result<PathBuf> {
        let program = directory.join("codex");
        fs::write(
            &program,
            format!("#!/bin/sh\nsocket=${{5#unix://}}\n{body}\n"),
        )?;
        fs::set_permissions(&program, Permissions::from_mode(0o700))?;
        Ok(program)
    }

    async fn gone(id: &str) -> Result<()> {
        let pid = Pid::from_raw(id.trim().parse()?).ok_or("invalid process ID")?;
        timeout(WAIT, async {
            while test_kill_process(pid) != Err(Errno::SRCH) {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_started_server_is_private_and_stop_removes_it() -> Result<()> {
        let dir = tempfile::tempdir_in("/tmp")?;
        let home = dir.path().canonicalize()?;
        let _listener = UnixListener::bind(home.join("target"))?;
        let program = fake(
            &home,
            r#"printf '%s\n' "$PWD" "$PATH" "$@" > started
trap 'echo interrupted > stopped; exit' INT
ln -s "$PWD/target" "$socket"
while :; do /bin/sleep 0.05; done"#,
        )?;
        let path = OsStr::new("/usr/bin:/bin");
        let mut server = Server::start(&program, Some(path), &home).await?;
        let socket = server.socket().to_owned();
        let private = socket.parent().ok_or("missing directory")?.to_owned();
        assert_eq!(private.parent(), Some(Path::new("/tmp")));
        assert_eq!(private.metadata()?.permissions().mode() & 0o777, 0o700);
        assert_eq!(
            fs::read_to_string(home.join("started"))?,
            format!(
                "{}\n/usr/bin:/bin\napp-server\n--enable\nrequest_permissions_tool\n--listen\nunix://{}\n",
                home.display(),
                socket.display()
            )
        );
        assert!(
            timeout(Duration::from_millis(20), server.exited())
                .await
                .is_err()
        );
        server.stop().await?;
        assert_eq!(fs::read_to_string(home.join("stopped"))?, "interrupted\n");
        assert!(!private.try_exists()?);
        Ok(())
    }

    #[tokio::test]
    async fn dropping_a_server_ends_its_group_and_removes_its_directory() -> Result<()> {
        let dir = tempfile::tempdir_in("/tmp")?;
        let home = dir.path().canonicalize()?;
        let _listener = UnixListener::bind(home.join("target"))?;
        let program = fake(
            &home,
            r#"trap '' INT
/bin/sleep 120 & echo $! > child
ln -s "$PWD/target" "$socket"
wait"#,
        )?;
        let server = Server::start(&program, None, &home).await?;
        let private = server
            .socket()
            .parent()
            .ok_or("missing directory")?
            .to_owned();
        drop(server);
        gone(&fs::read_to_string(home.join("child"))?).await?;
        timeout(WAIT, async {
            while private.exists() {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_server_that_ends_is_reported_with_its_group_cleaned_up() -> Result<()> {
        for polled in [false, true] {
            let dir = tempfile::tempdir_in("/tmp")?;
            let home = dir.path().canonicalize()?;
            let _listener = UnixListener::bind(home.join("target"))?;
            let program = fake(
                &home,
                r#"/bin/sleep 120 & echo $! > child
ln -s "$PWD/target" "$socket"
while [ ! -e finish ]; do /bin/sleep 0.01; done
exit 3"#,
            )?;
            let mut server = Server::start(&program, None, &home).await?;
            assert!(server.is_running());
            fs::write(home.join("finish"), [])?;
            if polled {
                timeout(WAIT, async {
                    while server.is_running() {
                        sleep(Duration::from_millis(10)).await;
                    }
                })
                .await?;
            } else {
                assert_eq!(timeout(WAIT, server.exited()).await??.code(), Some(3));
            }
            gone(&fs::read_to_string(home.join("child"))?).await?;
            assert!(!server.is_running());
            assert_eq!(server.exited().await?.code(), Some(3));
            server.stop().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_missing_or_broken_cli_is_reported_without_waiting() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let missing = dir.path().join("missing");
        let error = Server::start(&missing, None, dir.path()).await.unwrap_err();
        assert!(matches!(error, Error::Launch(_)));
        assert!(error.to_string().contains("check its installation"));

        let broken = fake(dir.path(), "echo private >&2; exit 2")?;
        let error = timeout(WAIT, Server::start(&broken, None, dir.path()))
            .await?
            .unwrap_err();
        assert!(matches!(&error, Error::Exited(status) if status.code() == Some(2)));
        assert!(!error.to_string().contains("private"));
        Ok(())
    }

    // Never rely on closing a listener here. A child spawned by a parallel test
    // can hold an inherited copy until it runs its program.
    #[tokio::test]
    async fn accepts_listening_codex_socket_links_but_not_ordinary_files() -> Result<()> {
        let dir = tempfile::tempdir_in("/tmp")?;
        let target = dir.path().join("socket");
        let link = dir.path().join("codex.sock");
        symlink(&target, &link)?;
        let socket = UnixSocket::new_stream()?;
        socket.bind(&target)?;
        assert!(
            timeout(Duration::from_millis(100), ready(&link))
                .await
                .is_err()
        );
        let _listener = socket.listen(1)?;
        timeout(WAIT, ready(&link)).await??;
        fs::remove_file(&target)?;
        fs::write(&target, [])?;
        assert!(timeout(WAIT, ready(&link)).await?.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn a_broken_startup_reaps_the_private_server() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let program = fake(
            dir.path(),
            r#"trap 'echo "$socket" > stopped; exit' INT
echo $$ > leader
: > "$socket"
while :; do /bin/sleep 0.05; done"#,
        )?;
        let error = timeout(WAIT, Server::start(&program, None, dir.path()))
            .await?
            .unwrap_err();
        assert!(error.to_string().contains("unexpected file"));
        gone(&fs::read_to_string(dir.path().join("leader"))?).await?;
        let socket = fs::read_to_string(dir.path().join("stopped"))?;
        let private = Path::new(socket.trim())
            .parent()
            .ok_or("missing directory")?;
        assert!(!private.try_exists()?);
        Ok(())
    }
}
