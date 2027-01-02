//! Drives `ceiba-repl` or `ceiba-client` line by line, and finds the UUIDs in
//! what they print. Shared by `client_bin.rs` and `docs.rs`.

use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::Duration;

use anyhow::{Context, bail, ensure};

/// A process that says nothing for this long is hung. Far above what any
/// command takes, so that a slow CI machine does not fail a test.
const SILENCE: Duration = Duration::from_secs(60);

/// A child process driven line by line. Dropping it kills the process.
pub struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    /// What the process prints, read by a thread so that a wait can time out.
    output: Receiver<Vec<u8>>,
}

impl Session {
    pub fn spawn(mut command: Command, stderr: Stdio) -> anyhow::Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr)
            .spawn()?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let (sender, output) = mpsc::channel();
        // Built first: from here on, every error path kills the child.
        let session = Self {
            child,
            stdin,
            output,
        };
        let mut stdout = stdout.context("no stdout")?;
        std::thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            // Ends when the process closes stdout.
            while let Ok(n @ 1..) = stdout.read(&mut chunk) {
                let bytes = chunk.get(..n).unwrap_or_default().to_vec();
                if sender.send(bytes).is_err() {
                    break;
                }
            }
        });
        Ok(session)
    }

    /// The next piece of output, or `None` when stdout is closed.
    fn next_chunk(&self) -> anyhow::Result<Option<Vec<u8>>> {
        match self.output.recv_timeout(SILENCE) {
            Ok(chunk) => Ok(Some(chunk)),
            Err(RecvTimeoutError::Disconnected) => Ok(None),
            Err(RecvTimeoutError::Timeout) => bail!("no output for {SILENCE:?}: hung"),
        }
    }

    /// Writes one input line.
    pub fn send(&mut self, line: &str) -> anyhow::Result<()> {
        let stdin = self.stdin.as_mut().context("stdin closed")?;
        stdin.write_all(line.as_bytes())?;
        stdin.write_all(b"\n")?;
        stdin.flush()?;
        Ok(())
    }

    /// Reads until the output ends with a prompt: the process is waiting for
    /// the next line.
    pub fn read_to_prompt(&self) -> anyhow::Result<String> {
        let mut seen = Vec::new();
        // A prompt starts the output or follows a newline.
        while !(seen == b"$ " || seen.ends_with(b"\n$ ")) {
            let chunk = self.next_chunk()?.with_context(|| {
                let text = String::from_utf8_lossy(&seen);
                format!("process closed stdout early: {text:?}")
            })?;
            seen.extend(chunk);
        }
        Ok(String::from_utf8(seen)?)
    }

    /// Closes stdin, returns the rest of the output and checks that the
    /// process succeeded.
    pub fn finish(mut self) -> anyhow::Result<String> {
        drop(self.stdin.take());
        let mut rest = Vec::new();
        while let Some(chunk) = self.next_chunk()? {
            rest.extend(chunk);
        }
        let status = self.child.wait()?;
        ensure!(status.success(), "process exited with {status}");
        Ok(String::from_utf8(rest)?)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Both fail when the process already ended, which is fine.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn is_uuid(bytes: &[u8]) -> bool {
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                *c == b'-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

/// Calls `f` with each UUID-shaped token and each other character.
pub fn scan_uuids(text: &str, mut f: impl FnMut(Result<&str, char>)) {
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        match rest.get(..36) {
            Some(head) if is_uuid(head.as_bytes()) => {
                f(Ok(head));
                rest = rest.get(36..).unwrap_or_default();
            }
            _ => {
                f(Err(c));
                rest = rest.get(c.len_utf8()..).unwrap_or_default();
            }
        }
    }
}

pub fn last_uuid(text: &str) -> Option<String> {
    let mut last = None;
    scan_uuids(text, |t| {
        if let Ok(id) = t {
            last = Some(id.to_owned());
        }
    });
    last
}
