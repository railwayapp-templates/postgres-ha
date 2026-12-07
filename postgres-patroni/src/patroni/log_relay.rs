//! Routes the log of Patroni and of everything it starts by severity.
//!
//! Patroni writes its whole log to stderr, and the Postgres server it starts
//! inherits that stream, pgaudit records and pgBackRest's archive-push lines
//! included. The stream a line arrives on is what a log pipeline reads its
//! severity from (stdout is ingested as info, stderr as error), so a healthy
//! node reported about 360 "errors" an hour from Patroni's heartbeat alone
//! and a real FATAL was one red line among thousands.
//!
//! The runner now holds the read end of that stream. A line that names a
//! routine level (INFO, LOG, NOTICE, DEBUG) goes to stdout; every other line
//! stays on stderr, as before. Only a line positively read as routine moves:
//! a format this module does not know is still an error.
//!
//! The relay is a plain thread on blocking reads, never a task on the async
//! runtime: Postgres blocks on a full log pipe, so a reader that can be
//! starved by other work would stall the database. It never stops reading
//! while a writer exists and ignores its own write errors for the same reason.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

/// Set to `1` to leave Patroni's stderr as it is.
pub const DISABLE_ENV: &str = "LOG_SEVERITY_SPLIT_DISABLED";

/// A line longer than this is forwarded in pieces, all on the stream its
/// beginning chose.
const MAX_LINE: usize = 64 * 1024;

/// How far into a line a level is looked for: far enough for any log prefix,
/// short enough that the text of a message is not searched.
const LEVEL_SCAN: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    Out,
    Err,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Level {
    /// INFO, LOG, NOTICE, DEBUG: Patroni's heartbeat, a checkpoint, an audit record.
    Routine,
    /// WARNING, ERROR, FATAL, PANIC, CRITICAL.
    Problem,
    /// Postgres' DETAIL, HINT, CONTEXT, STATEMENT, QUERY, LOCATION, an indented
    /// line or an empty one: part of the message before it.
    Continuation,
    /// No level this module knows.
    Unknown,
}

/// The first level word in the line: uppercase letters and digits at the start
/// of the line or after a space, followed by a colon and then a space or the
/// end. That is `INFO:` in `2026-12-07 05:37:39,103 INFO: no action`, `LOG:` in
/// `2026-12-07 07:02:16.785 UTC [101] LOG:  checkpoint starting` and `INFO:` in
/// `2026-12-07 07:02:17.420 P00   INFO: pushed WAL file`. The level always
/// precedes the message, so the first one found is the line's own.
fn level(line: &[u8]) -> Level {
    let text = match line.iter().position(|b| *b == b'\n') {
        Some(end) => &line[..end],
        None => line,
    };
    let text = text.strip_suffix(b"\r").unwrap_or(text);
    if text.is_empty() || text[0] == b' ' || text[0] == b'\t' {
        return Level::Continuation;
    }
    let text = &text[..text.len().min(LEVEL_SCAN)];
    let mut start = 0;
    while start < text.len() {
        let len = text[start..]
            .iter()
            .take_while(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            .count();
        let end = start + len;
        let closed = text.get(end) == Some(&b':') && text.get(end + 1).map_or(true, |b| *b == b' ');
        if len > 0 && closed {
            match &text[start..end] {
                b"INFO" | b"LOG" | b"NOTICE" | b"DEBUG" | b"DEBUG1" | b"DEBUG2" | b"DEBUG3"
                | b"DEBUG4" | b"DEBUG5" => return Level::Routine,
                b"WARNING" | b"WARN" | b"ERROR" | b"FATAL" | b"PANIC" | b"CRITICAL" => {
                    return Level::Problem
                }
                b"DETAIL" | b"HINT" | b"CONTEXT" | b"STATEMENT" | b"QUERY" | b"LOCATION" => {
                    return Level::Continuation
                }
                _ => {}
            }
        }
        // On to the next word: the byte after the next space.
        match text[end..].iter().position(|b| *b == b' ') {
            Some(space) => start = end + space + 1,
            None => break,
        }
    }
    Level::Unknown
}

/// Chooses the stream of each line, remembering the last choice for the lines
/// that continue a message.
#[derive(Debug)]
pub struct Router {
    last: Stream,
}

impl Default for Router {
    fn default() -> Self {
        // A continuation with nothing before it is not known to be routine.
        Self { last: Stream::Err }
    }
}

impl Router {
    pub fn route(&mut self, line: &[u8]) -> Stream {
        self.last = match level(line) {
            Level::Routine => Stream::Out,
            Level::Problem | Level::Unknown => Stream::Err,
            Level::Continuation => self.last,
        };
        self.last
    }
}

/// Splits what was read into lines and hands each to `emit` with its stream.
/// Bytes after the last newline wait in `pending` for the rest of their line,
/// up to `MAX_LINE`.
fn forward(
    router: &mut Router,
    pending: &mut Vec<u8>,
    mid_line: &mut Option<Stream>,
    chunk: &[u8],
    emit: &mut impl FnMut(Stream, &[u8]),
) {
    pending.extend_from_slice(chunk);
    let mut from = 0;
    while let Some(newline) = pending[from..].iter().position(|b| *b == b'\n') {
        let line = &pending[from..=from + newline];
        let stream = mid_line.take().unwrap_or_else(|| router.route(line));
        emit(stream, line);
        from += newline + 1;
    }
    pending.drain(..from);
    if pending.len() >= MAX_LINE {
        let stream = mid_line.unwrap_or_else(|| router.route(pending));
        emit(stream, pending);
        *mid_line = Some(stream);
        pending.clear();
    }
}

fn write_to(stream: Stream, bytes: &[u8]) {
    // A failed write must not end the relay: see the module comment.
    match stream {
        Stream::Out => {
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(bytes);
            let _ = out.flush();
        }
        Stream::Err => {
            let _ = std::io::stderr().lock().write_all(bytes);
        }
    }
}

/// The read end the relay is draining, for [`settle`]. -1 when there is none.
static RELAY_FD: AtomicI32 = AtomicI32::new(-1);

/// A pipe for the child's stderr: the write end for the child, the read end
/// for [`spawn`]. None when the split is disabled or the pipe cannot be made;
/// the child then inherits stderr as it always did.
pub fn pipe() -> Option<(OwnedFd, OwnedFd)> {
    if std::env::var(DISABLE_ENV).is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true")) {
        tracing::info!("{DISABLE_ENV} is set: Patroni and Postgres keep logging to stderr");
        return None;
    }
    match cloexec_pipe() {
        Ok(ends) => Some(ends),
        Err(e) => {
            tracing::warn!(error = %e, "could not create the log pipe; Patroni and Postgres keep logging to stderr");
            None
        }
    }
}

/// Both ends close-on-exec: the child gets the write end as its stderr and
/// nothing else, so the stream ends when its last writer does.
fn cloexec_pipe() -> nix::Result<(OwnedFd, OwnedFd)> {
    #[cfg(target_os = "linux")]
    {
        nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC)
    }
    #[cfg(not(target_os = "linux"))]
    {
        use nix::fcntl::{fcntl, FcntlArg, FdFlag};
        let (read, write) = nix::unistd::pipe()?;
        for end in [&read, &write] {
            fcntl(end.as_raw_fd(), FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
        }
        Ok((read, write))
    }
}

/// Start draining `read` until every writer has closed it.
pub fn spawn(read: OwnedFd) {
    let fd = read.as_raw_fd();
    let started = std::thread::Builder::new()
        .name("patroni-log-relay".to_string())
        .spawn(move || {
            let mut source = File::from(read);
            let mut router = Router::default();
            let (mut pending, mut mid_line) = (Vec::with_capacity(8192), None);
            let mut chunk = vec![0u8; 64 * 1024];
            loop {
                match source.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => forward(
                        &mut router,
                        &mut pending,
                        &mut mid_line,
                        &chunk[..n],
                        &mut write_to,
                    ),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            RELAY_FD.store(-1, Ordering::SeqCst);
            if !pending.is_empty() {
                let stream = mid_line.unwrap_or_else(|| router.route(&pending));
                write_to(stream, &pending);
            }
        });
    match started {
        Ok(_) => {
            RELAY_FD.store(fd, Ordering::SeqCst);
            // The runner leaves through std::process::exit in several places;
            // this runs on each of them and on a return from main.
            unsafe { nix::libc::atexit(settle) };
        }
        // The read end is gone with the closure: the child's writes fail and
        // Patroni and Postgres both carry on without a log.
        Err(e) => {
            tracing::error!(error = %e, "could not start the log relay; Patroni's and Postgres' log is lost")
        }
    }
}

/// Gives the relay a moment to forward what Patroni wrote last (the reason it
/// died is usually there) before the process ends. Returns as soon as the pipe
/// reads empty twice in a row, after a quarter of a second at most.
extern "C" fn settle() {
    let mut empty_reads = 0;
    for _ in 0..25 {
        let fd = RELAY_FD.load(Ordering::SeqCst);
        if fd < 0 {
            return;
        }
        let mut waiting: nix::libc::c_int = 0;
        let known = unsafe { nix::libc::ioctl(fd, nix::libc::FIONREAD, &mut waiting) } == 0;
        if !known {
            return;
        }
        empty_reads = if waiting == 0 { empty_reads + 1 } else { 0 };
        if empty_reads == 2 {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn routed(lines: &[&str]) -> Vec<Stream> {
        let mut router = Router::default();
        lines.iter().map(|l| router.route(l.as_bytes())).collect()
    }

    #[test]
    fn routine_lines_of_each_writer_go_to_stdout() {
        use Stream::Out;
        assert_eq!(
            routed(&[
                "2026-12-07 05:37:39,103 INFO: no action. I am (pg-1), the leader with the lock\n",
                "2026-12-07 07:02:16.785 UTC [101] LOG:  checkpoint starting: time\n",
                "2026-12-07 07:02:16.785 UTC [101] LOG:  AUDIT: SESSION,1,1,DDL,CREATE TABLE,,,create table t(i int),<none>\n",
                "2026-12-07 07:02:17.420 P00   INFO: pushed WAL file '000000010000000000000009' to the archive asynchronously\n",
                "2026-12-07 07:02:16.785 UTC [140] NOTICE:  table \"t\" does not exist, skipping\n",
                "2026-12-07 07:02:16.785 UTC [140] DEBUG1:  autovacuum: processing database\n",
                "LOG:  a server with an empty log_line_prefix\n",
            ]),
            vec![Out; 7]
        );
    }

    #[test]
    fn problems_stay_on_stderr() {
        use Stream::Err;
        assert_eq!(
            routed(&[
                "2026-12-07 05:37:39,103 WARNING: Could not activate Linux watchdog device\n",
                "2026-12-07 05:37:39,103 ERROR: Error communicating with DCS\n",
                "2026-12-07 05:37:39,103 CRITICAL: system ID mismatch\n",
                "2026-12-07 07:02:16.785 UTC [101] FATAL:  lock file \"postmaster.pid\" already exists\n",
                "2026-12-07 07:02:16.785 UTC [101] PANIC:  could not locate a valid checkpoint record\n",
                "2026-12-07 07:02:16.785 UTC [150] ERROR:  division by zero\n",
                "2026-12-07 07:02:17.420 P00   WARN: option 'repo1-retention-full' is not set\n",
                "2026-12-07 07:02:17.420 P00  ERROR: [055]: unable to load info file\n",
            ]),
            vec![Err; 8]
        );
    }

    #[test]
    fn a_format_nobody_declared_is_still_an_error() {
        use Stream::Err;
        assert_eq!(
            routed(&[
                "pg_basebackup: error: connection to server failed\n",
                "Traceback (most recent call last):\n",
                "ValueError: boom\n",
                "waiting for server to start....\n",
                // A level word later in the text is not the line's level.
                "pg_rewind: servers diverged at WAL location 0/3000000 on timeline 1 INFO\n",
            ]),
            vec![Err; 5]
        );
    }

    #[test]
    fn the_level_is_the_first_one_not_one_inside_the_message() {
        assert_eq!(
            routed(&[
                "2026-12-07 07:02:16.785 UTC [150] LOG:  statement: select 'ERROR: not one'\n",
                "2026-12-07 07:02:16.785 UTC [150] ERROR:  relation \"INFO: x\" does not exist\n",
            ]),
            vec![Stream::Out, Stream::Err]
        );
    }

    #[test]
    fn continuation_lines_follow_their_message() {
        use Stream::{Err, Out};
        assert_eq!(
            routed(&[
                // Nothing before it: not known to be routine.
                "\tat the very start\n",
                "2026-12-07 07:02:16.785 UTC [150] ERROR:  division by zero\n",
                "2026-12-07 07:02:16.785 UTC [150] STATEMENT:  select 1/0\n",
                "2026-12-07 07:02:16.785 UTC [150] LOG:  duration: 1200 ms  statement: select\n",
                "\t  pg_sleep(1)\n",
                "2026-12-07 07:02:16.785 UTC [150] DETAIL:  parameters: $1 = '1'\n",
                "\n",
                "2026-12-07 05:37:39,103 ERROR: Exception in the main loop\n",
                "  File \"/usr/lib/python3/patroni/ha.py\", line 1, in run_cycle\n",
            ]),
            vec![Err, Err, Err, Out, Out, Out, Out, Err, Err]
        );
    }

    #[test]
    fn a_time_of_day_is_not_a_level() {
        // "07:02:16.785" opens with digits and a colon, and so does "5432:".
        assert_eq!(level(b"07:02:16.785 UTC [1] LOG:  x\n"), Level::Routine);
        assert_eq!(level(b"port 5432: Connection refused\n"), Level::Unknown);
        assert_eq!(level(b"INFO:no space after the colon\n"), Level::Unknown);
        assert_eq!(level(b"INFO:"), Level::Routine);
    }

    #[test]
    fn a_level_past_the_scan_window_is_not_looked_for() {
        let line = format!("{} LOG:  late\n", "x".repeat(LEVEL_SCAN));
        assert_eq!(level(line.as_bytes()), Level::Unknown);
    }

    fn forwarded(chunks: &[&[u8]]) -> Vec<(Stream, Vec<u8>)> {
        let (mut router, mut pending, mut mid_line) = (Router::default(), Vec::new(), None);
        let mut seen = Vec::new();
        for chunk in chunks {
            forward(
                &mut router,
                &mut pending,
                &mut mid_line,
                chunk,
                &mut |s, b| seen.push((s, b.to_vec())),
            );
        }
        seen
    }

    #[test]
    fn lines_split_across_reads_are_put_back_together() {
        let seen = forwarded(&[
            b"2026 INFO: one\n2026 ERR",
            b"OR: two\n2026 IN",
            b"FO: three\n",
        ]);
        assert_eq!(
            seen,
            vec![
                (Stream::Out, b"2026 INFO: one\n".to_vec()),
                (Stream::Err, b"2026 ERROR: two\n".to_vec()),
                (Stream::Out, b"2026 INFO: three\n".to_vec()),
            ]
        );
    }

    #[test]
    fn bytes_that_are_not_text_pass_through() {
        let seen = forwarded(&[b"2026 LOG:  \xff\xfe\x00 raw\n"]);
        assert_eq!(
            seen,
            vec![(Stream::Out, b"2026 LOG:  \xff\xfe\x00 raw\n".to_vec())]
        );
    }

    #[test]
    fn a_very_long_line_keeps_the_stream_of_its_beginning() {
        let mut long = b"2026 LOG:  ".to_vec();
        long.extend(std::iter::repeat(b'a').take(MAX_LINE * 2));
        // The tail would read as an error on its own.
        long.extend_from_slice(b" ERROR: inside the same line\n");
        let mut input = long.clone();
        input.extend_from_slice(b"2026 ERROR: next\n");
        // As a pipe delivers it: a few kilobytes at a time.
        let chunks: Vec<&[u8]> = input.chunks(4096).collect();
        let seen = forwarded(&chunks);

        let (last, pieces) = seen.split_last().unwrap();
        assert_eq!(last, &(Stream::Err, b"2026 ERROR: next\n".to_vec()));
        assert!(pieces.len() > 1, "the long line was held whole in memory");
        assert!(pieces.iter().all(|(s, _)| *s == Stream::Out));
        assert_eq!(
            pieces
                .iter()
                .flat_map(|(_, b)| b.clone())
                .collect::<Vec<_>>(),
            long
        );
    }
}
