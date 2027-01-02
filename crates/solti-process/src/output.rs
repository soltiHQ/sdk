use std::{fmt, io, process::ExitStatus, sync::Arc};

use memchr::{memchr_iter, memmem};
use tokio::io::{AsyncRead, AsyncReadExt};
use zeroize::Zeroizing;

use crate::Error;

/// The child's output pipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    /// Standard output.
    Stdout,
    /// Standard error.
    Stderr,
}

/// Final leader status and bounded, sanitized output. Debug omits the bytes.
pub struct Output {
    /// Exit code or terminating signal of the group leader.
    pub status: ExitStatus,
    /// Captured standard output, preserving LF delimiters if present.
    pub stdout: Vec<u8>,
    /// Captured standard error, preserving LF delimiters if present.
    pub stderr: Vec<u8>,
    /// At least one line exceeded the line or capture budget. Explicitly
    /// filtered lines and redactions do not count as truncation.
    pub truncated: bool,
    /// Count of oversized lines dropped before both capture and streaming.
    pub oversized_lines: u64,
}

impl fmt::Debug for Output {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Output")
            .field("status", &self.status)
            .field("truncated", &self.truncated)
            .field("oversized_lines", &self.oversized_lines)
            .finish_non_exhaustive()
    }
}

impl Output {
    /// Requires the leader to have exited successfully.
    ///
    /// # Errors
    /// Returns [`Error::Exit`] for a signal or nonzero exit.
    pub fn check(&self) -> Result<(), Error> {
        if self.status.success() {
            Ok(())
        } else {
            Err(Error::Exit(self.status))
        }
    }

    /// Applies an application-specific verdict to status and sanitized output.
    /// Consider rejecting truncated captures when parsing a required summary.
    ///
    /// # Errors
    /// Forwards the verdict's typed error unchanged.
    pub fn check_with<T, E>(&self, verdict: impl FnOnce(&Self) -> Result<T, E>) -> Result<T, E> {
        verdict(self)
    }
}

type Filter = Arc<dyn Fn(Stream, &[u8]) -> bool + Send + Sync>;

#[derive(Clone)]
pub(super) struct Policy {
    pub(super) private: bool,
    pub(super) line_limit: usize,
    pub(super) capture_limit: usize,
    pub(super) secrets: Vec<Zeroizing<Vec<u8>>>,
    pub(super) filters: Vec<Filter>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            private: false,
            line_limit: 16 * 1024,
            capture_limit: 64 * 1024,
            secrets: Vec::new(),
            filters: Vec::new(),
        }
    }
}

impl Policy {
    // Borrow each literal once per run and share the searchers across both pipes.
    fn finders(&self) -> Vec<memmem::Finder<'_>> {
        if self.private {
            return Vec::new();
        }
        self.secrets
            .iter()
            .map(|secret| memmem::Finder::new(secret.as_slice()))
            .collect()
    }
}

/// One buffer per stream. Hold a whole line before inspecting it so a token
/// split across two reads can't escape. Never emit a prefix on overflow.
#[derive(Default)]
struct Lines {
    pending: Vec<u8>,
    oversized: bool,
    oversized_lines: u64,
    captured: Vec<u8>,
    full: bool,
}

impl Lines {
    fn append(&mut self, data: &[u8], limit: usize) {
        if self.oversized {
            return;
        }
        if data.len() > limit.saturating_sub(self.pending.len()) {
            self.oversized = true;
            self.pending.clear();
        } else {
            self.pending.extend_from_slice(data);
        }
    }

    #[inline(always)]
    fn finish(
        &mut self,
        stream: Stream,
        newline: bool,
        policy: &Policy,
        finders: &[memmem::Finder<'_>],
        inspect: &mut impl FnMut(Stream, &[u8]),
        emit: &mut impl FnMut(Stream, &[u8]),
    ) {
        if self.oversized {
            self.oversized_lines = self.oversized_lines.saturating_add(1);
            self.oversized = false;
            return;
        }
        if !newline && self.pending.is_empty() {
            return;
        }
        inspect(stream, &self.pending);
        if policy.private {
            self.pending.clear();
            return;
        }
        let line = if finders
            .iter()
            .any(|finder| finder.find(&self.pending).is_some())
        {
            b"[REDACTED]".as_slice()
        } else {
            self.pending.as_slice()
        };
        if policy.filters.iter().all(|keep| keep(stream, line)) {
            emit(stream, line);
            let room = policy.capture_limit.saturating_sub(self.captured.len());
            if line.len().saturating_add(usize::from(newline)) > room {
                self.full = true;
            }
            if !self.full {
                self.captured.extend_from_slice(line);
                if newline {
                    self.captured.push(b'\n');
                }
            }
        }
        self.pending.clear();
    }

    fn feed(
        &mut self,
        stream: Stream,
        bytes: &[u8],
        policy: &Policy,
        finders: &[memmem::Finder<'_>],
        inspect: &mut impl FnMut(Stream, &[u8]),
        emit: &mut impl FnMut(Stream, &[u8]),
    ) {
        if bytes.is_empty() {
            self.finish(stream, false, policy, finders, inspect, emit);
            return;
        }
        let mut start = 0;
        for end in memchr_iter(b'\n', bytes) {
            self.append(&bytes[start..end], policy.line_limit);
            self.finish(stream, true, policy, finders, inspect, emit);
            start = end + 1;
        }
        self.append(&bytes[start..], policy.line_limit);
    }
}

#[derive(Default)]
pub(super) struct Capture {
    out: Lines,
    err: Lines,
}

impl Capture {
    pub(super) fn finish(self, status: ExitStatus) -> Output {
        let oversized_lines = self
            .out
            .oversized_lines
            .saturating_add(self.err.oversized_lines);
        Output {
            status,
            stdout: self.out.captured,
            stderr: self.err.captured,
            truncated: self.out.full || self.err.full || oversized_lines > 0,
            oversized_lines,
        }
    }
}

pub(super) fn replay(
    policy: &Policy,
    status: ExitStatus,
    stdout: &[u8],
    stderr: &[u8],
    mut emit: impl FnMut(Stream, &[u8]),
) -> Output {
    let finders = policy.finders();
    let mut capture = Capture::default();
    for (lines, stream, data) in [
        (&mut capture.out, Stream::Stdout, stdout),
        (&mut capture.err, Stream::Stderr, stderr),
    ] {
        for chunk in [data, &[]] {
            lines.feed(stream, chunk, policy, &finders, &mut |_, _| {}, &mut emit);
        }
    }
    capture.finish(status)
}

pub(super) async fn drain(
    mut stdout: impl AsyncRead + Unpin,
    mut stderr: impl AsyncRead + Unpin,
    policy: &Policy,
    mut inspect: impl FnMut(Stream, &[u8]),
    mut emit: impl FnMut(Stream, &[u8]),
) -> io::Result<Capture> {
    let finders = policy.finders();
    let mut capture = Capture::default();
    let mut out = Box::new([0; 8192]);
    let mut err = Box::new([0; 8192]);
    let mut out_open = true;
    let mut err_open = true;
    while out_open || err_open {
        tokio::select! {
            read = stdout.read(&mut *out), if out_open => {
                let n = read?;
                out_open = n != 0;
                capture.out.feed(Stream::Stdout, &out[..n], policy, &finders, &mut inspect, &mut emit);
            },
            read = stderr.read(&mut *err), if err_open => {
                let n = read?;
                err_open = n != 0;
                capture.err.feed(Stream::Stderr, &err[..n], policy, &finders, &mut inspect, &mut emit);
            }
        }
    }
    Ok(capture)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_split_hides_secrets_and_discards_overflow() {
        let policy = Policy {
            line_limit: 10,
            secrets: vec![
                Zeroizing::new(b"key".to_vec()),
                Zeroizing::new(b"token".to_vec()),
            ],
            ..Policy::default()
        };
        let finders = policy.finders();
        let bytes = b"\xFFtoken\nlonglongtoken\nkey\n\nlast";
        for split in 1..bytes.len() {
            let mut state = Lines::default();
            let mut seen = Vec::new();
            {
                let mut emit = |_: Stream, bytes: &[u8]| seen.push(bytes.to_vec());
                for chunk in [&bytes[..split], &bytes[split..], &[]] {
                    state.feed(
                        Stream::Stderr,
                        chunk,
                        &policy,
                        &finders,
                        &mut |_, _| {},
                        &mut emit,
                    );
                }
            }
            assert_eq!(
                seen,
                [b"[REDACTED]".as_slice(), b"[REDACTED]", b"", b"last"]
            );
            assert_eq!(state.captured, b"[REDACTED]\n[REDACTED]\n\nlast");
            assert_eq!(state.oversized_lines, 1);
        }
    }
}
