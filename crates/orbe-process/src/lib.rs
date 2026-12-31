//! Child processes that never outlive their owner.

#![forbid(unsafe_code)]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use rustix::process::{Pid, Signal, kill_process_group};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

// Reads until the owner's end of the pipe closes, which a crash also does.
// Codex runs each command in a group of its own. It ends them when a second
// interrupt cuts the running turn short, but not when it is killed.
const WATCH: &str = r#"
while read -r _; do :; done
kill -INT -- "-$1"
tries=0
while [ $tries -lt 30 ] && kill -0 -- "-$1"; do
  [ $tries -ne 10 ] || kill -INT -- "-$1"
  tries=$((tries + 1))
  sleep 0.1
done
kill -KILL -- "-$1"
[ -z "$2" ] || { rm -f -- "$2"; rmdir -- "${2%/*}"; }
"#;

/// A child and the processes it starts.
///
/// A small shell watches the owner. Once this value is dropped, or the owner
/// crashes, it interrupts the group and kills what is left three seconds later.
#[derive(Debug)]
pub struct Group {
    child: Child,
    // Cleared with the leader, so nothing later signals a reused ID.
    id: Option<Pid>,
    watch: Option<Child>,
    // Removed once, here or by the watcher, so the name is never reused before that.
    socket: Option<PathBuf>,
}

impl Group {
    /// Start the command in its own group. This value then owns `socket` and the
    /// folder that holds only that file. Both are removed when the group ends.
    ///
    /// # Errors
    ///
    /// Fails if the command or its watcher cannot start.
    pub fn spawn(command: &mut Command, socket: Option<&Path>) -> io::Result<Self> {
        let child = command.process_group(0).spawn()?;
        let id = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(Pid::from_raw)
            .ok_or_else(|| io::Error::other("the child has no process ID"))?;
        let mut group = Self {
            child,
            id: Some(id),
            watch: None,
            socket: socket.map(Path::to_owned),
        };
        let watch = Command::new("/bin/sh")
            .args(["-c", WATCH, "orbe-watch", &id.to_string()])
            .arg(socket.unwrap_or(Path::new("")))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .current_dir("/")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn();
        match watch {
            Ok(watch) => group.watch = Some(watch),
            Err(error) => {
                let _ = group.finish();
                return Err(error);
            }
        }
        Ok(group)
    }

    /// Take the leader's piped input, once.
    pub fn stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    /// Take the leader's piped output, once.
    pub fn stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    /// Whether the leader is still alive. Cleans up the group if it is not.
    pub fn is_running(&mut self) -> bool {
        let running = matches!(self.child.try_wait(), Ok(None));
        if !running {
            let _ = self.finish();
        }
        running
    }

    /// Wait for the leader to end, then kill what it left behind. Cancel-safe.
    ///
    /// # Errors
    ///
    /// Fails if the process cannot be reaped or the socket cannot be removed.
    pub async fn exited(&mut self) -> io::Result<ExitStatus> {
        let status = self.child.wait().await?;
        self.finish()?;
        Ok(status)
    }

    /// Interrupt the group twice, wait at most `limit`, then kill it.
    ///
    /// # Errors
    ///
    /// Fails like [`Self::exited`].
    pub async fn stop(&mut self, limit: Duration) -> io::Result<()> {
        for wait in [limit / 4, limit / 4 * 3] {
            if let Some(id) = self.id {
                // macOS refuses this for a process that has already exited, and
                // the wait covers both.
                let _ = kill_process_group(id, Signal::INT);
            }
            if let Ok(status) = timeout(wait, self.exited()).await {
                return status.map(drop);
            }
        }
        let finished = self.finish();
        self.child.wait().await?;
        finished
    }

    fn finish(&mut self) -> io::Result<()> {
        if let Some(id) = self.id.take() {
            // The group is usually gone already.
            let _ = kill_process_group(id, Signal::KILL);
        }
        if let Some(mut watch) = self.watch.take() {
            // It has nothing left to do and must not signal a reused ID.
            let _ = watch.start_kill();
        }
        let Some(socket) = self.socket.take() else {
            return Ok(());
        };
        match fs::remove_file(&socket) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        socket.parent().map_or(Ok(()), fs::remove_dir)
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;

    use rustix::io::Errno;
    use rustix::process::test_kill_process;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
    use tokio::time::sleep;

    use super::*;

    fn shell(script: &str, socket: Option<&Path>) -> Group {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]).stdout(Stdio::piped());
        Group::spawn(&mut command, socket).unwrap()
    }

    // The script prints the ID of a tool that ignores interrupts.
    async fn tool(group: &mut Group) -> Pid {
        let mut line = String::new();
        let mut output = BufReader::new(group.stdout().unwrap());
        output.read_line(&mut line).await.unwrap();
        Pid::from_raw(line.trim().parse().unwrap()).unwrap()
    }

    async fn gone(pid: Pid) {
        let wait = async {
            while test_kill_process(pid) != Err(Errno::SRCH) {
                sleep(Duration::from_millis(10)).await;
            }
        };
        timeout(Duration::from_secs(10), wait).await.unwrap();
    }

    const TOOL: &str = "(trap '' INT; exec /bin/sleep 120) & echo $!;";

    #[tokio::test]
    async fn stopping_reaps_the_leader_and_the_tools_that_survive_it() {
        let mut group = shell(&format!("{TOOL} exec /bin/sleep 120"), None);
        let tool = tool(&mut group).await;
        assert!(group.is_running());
        group.stop(Duration::from_secs(3)).await.unwrap();
        let status = group.exited().await.unwrap();
        assert_eq!(status.signal(), Some(Signal::INT.as_raw()));
        assert!(!group.is_running());
        gone(tool).await;
    }

    #[tokio::test]
    async fn a_leader_that_ends_alone_does_not_leave_its_tools_running() {
        let mut group = shell(&format!("{TOOL} exit 7"), None);
        let tool = tool(&mut group).await;
        assert_eq!(group.exited().await.unwrap().code(), Some(7));
        gone(tool).await;
    }

    #[tokio::test]
    async fn dropping_ends_the_group() {
        let mut group = shell(&format!("{TOOL} wait"), None);
        let tool = tool(&mut group).await;
        drop(group);
        gone(tool).await;
    }

    #[tokio::test]
    async fn only_the_owned_socket_is_removed_and_only_once() {
        let root = tempfile::tempdir().unwrap();
        for dropped in [true, false] {
            let private = root.path().join("private folder");
            let socket = private.join("socket");
            fs::create_dir(&private).unwrap();
            fs::write(&socket, []).unwrap();
            let mut group = shell(&format!("{TOOL} wait"), Some(&socket));
            let tool = tool(&mut group).await;
            if dropped {
                // The kernel closes the watcher's pipe the same way after a crash.
                drop(group);
                assert!(socket.exists());
                timeout(Duration::from_secs(10), async {
                    while private.exists() {
                        sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .unwrap();
            } else {
                group.stop(Duration::from_secs(1)).await.unwrap();
                assert!(!private.exists());
            }
            gone(tool).await;
            // Nothing may touch whoever takes the name next.
            fs::create_dir(&private).unwrap();
            fs::write(&socket, "next").unwrap();
            sleep(Duration::from_millis(300)).await;
            assert_eq!(fs::read_to_string(&socket).unwrap(), "next");
            fs::remove_dir_all(&private).unwrap();
        }
    }

    #[tokio::test]
    async fn a_leader_that_drains_on_the_first_interrupt_stops_on_the_second() {
        let script = "trap 'n=x$n; [ $n != xx ] || exit 5' INT; echo ready
            while :; do sleep 0.02; done";
        let mut group = shell(script, None);
        assert_eq!(group.stdout().unwrap().read_u8().await.unwrap(), b'r');
        group.stop(Duration::from_secs(8)).await.unwrap();
        assert_eq!(group.exited().await.unwrap().code(), Some(5));
    }

    #[tokio::test(start_paused = true)]
    async fn an_unresponsive_leader_is_killed_after_the_limit() {
        let mut group = shell("trap '' INT; printf x; exec /bin/sleep 120", None);
        assert_eq!(group.stdout().unwrap().read_u8().await.unwrap(), b'x');
        group.stop(Duration::from_secs(3)).await.unwrap();
        let status = group.exited().await.unwrap();
        assert_eq!(status.signal(), Some(Signal::KILL.as_raw()));
    }
}
