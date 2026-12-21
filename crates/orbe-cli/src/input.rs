use std::io::{self, BufRead, BufReader, Read};
use std::os::unix::net::UnixStream;

use rustix::event::{PollFd, PollFlags, poll};
use tokio::sync::mpsc::{self, Receiver};

use crate::Result;

const MAX_LINE: u64 = 64 * 1024;

// Keep terminal EOF distinct from a Finder session with no stdin at all.
pub(super) struct Lines {
    terminal: Option<Receiver<String>>,
    clicks: Receiver<String>,
}

impl Lines {
    pub(super) fn new(terminal: Option<Receiver<String>>) -> (Self, mpsc::Sender<String>) {
        let (send, clicks) = mpsc::channel(1);
        (Self { terminal, clicks }, send)
    }

    pub(super) fn finder(&self) -> bool {
        self.terminal.is_none()
    }

    pub(super) async fn recv(&mut self) -> Option<String> {
        let Some(terminal) = &mut self.terminal else {
            return self.clicks.recv().await;
        };
        tokio::select! {
            biased;
            line = terminal.recv() => line,
            Some(line) = self.clicks.recv() => Some(line),
        }
    }
}

// A blocking stdin read can outlive Tokio. Wake the reader on shutdown,
// including while it waits for the rest of a partial line.
struct Input {
    stdin: io::Stdin,
    stop: UnixStream,
}

impl Read for Input {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut fds = [
            PollFd::new(&self.stdin, PollFlags::IN),
            PollFd::new(&self.stop, PollFlags::IN),
        ];
        poll(&mut fds, None)?;
        if !fds[1].revents().is_empty() {
            return Ok(0);
        }
        Ok(rustix::io::read(&self.stdin, buf)?)
    }
}

pub(super) fn with_lines(run: impl FnOnce(Receiver<String>) -> Result<()>) -> Result<()> {
    let (writer, stop) = UnixStream::pair()?;
    let (send, receive) = mpsc::channel(1);
    std::thread::scope(|scope| {
        let reader =
            std::thread::Builder::new().spawn_scoped(scope, move || -> io::Result<()> {
                let mut input = BufReader::new(Input {
                    stdin: io::stdin(),
                    stop,
                });
                loop {
                    let mut line = String::new();
                    let len = input.by_ref().take(MAX_LINE + 1).read_line(&mut line)?;
                    if len as u64 > MAX_LINE {
                        return Err(io::Error::other("input exceeds 64 KiB"));
                    }
                    if len == 0 || send.blocking_send(line).is_err() {
                        return Ok(());
                    }
                }
            })?;
        let result = run(receive);
        drop(writer);
        reader.join().map_err(|_| "stdin reader failed")??;
        result
    })
}
