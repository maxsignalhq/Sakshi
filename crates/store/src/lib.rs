//! Sakshi's on-disk data: the per-session activity log.
//!
//! Each session appends to its own JSONL file. A line is exactly one IPC
//! protocol message, so a log can be replayed or fed back through any reader
//! of the protocol. Nothing here touches the network.

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use sakshi_core::{redact_event, Event, SessionId};
use sakshi_ipc::{encode_line, parse_line};
use sha2::{Digest, Sha256};
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time};

/// Environment variable that overrides where Sakshi keeps its data.
pub const DATA_DIR_ENV: &str = "SAKSHI_DATA_DIR";

/// Sakshi's data directory, or `None` if the platform has no home directory.
pub fn data_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os(DATA_DIR_ENV).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    ProjectDirs::from("dev", "maxsignalhq", "sakshi").map(|d| d.data_local_dir().to_path_buf())
}

/// Environment variable that points at a specific config file.
pub const CONFIG_ENV: &str = "SAKSHI_CONFIG";

/// Where Sakshi looks for its optional `config.toml`, or `None` if the
/// platform has no home directory. `SAKSHI_CONFIG` overrides it.
pub fn config_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(CONFIG_ENV).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(path));
    }
    ProjectDirs::from("dev", "maxsignalhq", "sakshi").map(|d| d.config_dir().join("config.toml"))
}

/// Create `path` and any missing parents, readable by the current user only on
/// Unix. Existing directories keep their permissions.
pub fn create_private_dir_all(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)
    }
}

/// Open `path` for appending, creating it readable by the current user only on
/// Unix. Logs hold commands and file paths, so other users have no business
/// reading them.
pub fn open_private_append(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Where session logs live inside a data directory.
pub fn sessions_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("sessions")
}

/// `20261024T101500Z`: sorts chronologically and is safe in file names.
fn format_stamp(ts: OffsetDateTime) -> String {
    let ts = ts.to_offset(time::UtcOffset::UTC);
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        ts.year(),
        u8::from(ts.month()),
        ts.day(),
        ts.hour(),
        ts.minute(),
        ts.second()
    )
}

fn parse_stamp(stamp: &str) -> Option<OffsetDateTime> {
    let b = stamp.as_bytes();
    if b.len() != 16 || b[8] != b'T' || b[15] != b'Z' {
        return None;
    }
    let num = |range: std::ops::Range<usize>| stamp.get(range)?.parse::<u32>().ok();
    let date = Date::from_calendar_date(
        i32::try_from(num(0..4)?).ok()?,
        Month::try_from(u8::try_from(num(4..6)?).ok()?).ok()?,
        u8::try_from(num(6..8)?).ok()?,
    )
    .ok()?;
    let time = Time::from_hms(
        u8::try_from(num(9..11)?).ok()?,
        u8::try_from(num(11..13)?).ok()?,
        u8::try_from(num(13..15)?).ok()?,
    )
    .ok()?;
    Some(PrimitiveDateTime::new(date, time).assume_utc())
}

/// Field that carries a line's chain value. It is spliced on as the last
/// member of each line: `,"chain":"<64 hex digits>"}`.
const CHAIN_FIELD: &str = ",\"chain\":\"";

/// Length of the whole chain suffix, closing brace included.
const CHAIN_SUFFIX_LEN: usize = CHAIN_FIELD.len() + 64 + "\"}".len();

/// The chain value of a line: SHA-256 over the previous chain value followed
/// by the line's bytes without the chain field. The first line uses `""`.
fn chain_value(previous: &str, payload: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(previous.as_bytes());
    hasher.update(payload.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A line as written: the payload with the chain field in place of its
/// closing brace.
fn chained_line(payload: &str, chain: &str) -> String {
    let body = payload.strip_suffix('}').unwrap_or(payload);
    format!("{body}{CHAIN_FIELD}{chain}\"}}")
}

/// Split a line that ends in a chain field into its payload (the line as it
/// was before the field was added) and its claimed chain value.
fn split_chain(line: &str) -> Option<(String, &str)> {
    let cut = line.len().checked_sub(CHAIN_SUFFIX_LEN)?;
    let tail = line.get(cut..)?;
    let chain = tail.strip_prefix(CHAIN_FIELD)?.strip_suffix("\"}")?;
    let well_formed = chain.len() == 64 && chain.bytes().all(|b| b.is_ascii_hexdigit());
    let body = line.get(..cut)?;
    well_formed.then(|| (format!("{body}}}"), chain))
}

/// What checking a log's chain found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogIntegrity {
    /// Every chained line checks out. `last_chain` is the chain value of the
    /// final line: keep it somewhere else and compare later to spot a log that
    /// has since lost lines from its end.
    Verified {
        /// How many lines carry a chain value.
        chained_lines: usize,
        /// The chain value of the final chained line.
        last_chain: String,
    },
    /// No line carries a chain value: a log written before chains existed, or
    /// one whose chain was removed. The two cannot be told apart.
    NotChained {
        /// Non-empty lines in the log.
        lines: usize,
    },
    /// Line `line` (1-based) does not match the chain before it: it was edited,
    /// removed or moved, or a line was added after the chain started.
    Broken {
        /// The first line that does not check out.
        line: usize,
    },
}

/// The outcome of reading a whole log: its integrity and the chain value a
/// writer must continue from.
struct Scan {
    integrity: LogIntegrity,
    chain: String,
    ends_with_newline: bool,
}

/// Check the chain of the log at `path`. A missing file counts as empty.
///
/// A line that is not a complete protocol message is skipped rather than
/// counted as tampering, because a crash can leave a partial line at the end
/// of a log. Such a line is not covered by the chain.
fn scan(path: &Path) -> io::Result<Scan> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    let ends_with_newline = data.is_empty() || data.ends_with(b"\n");
    let mut chain = String::new();
    let mut chained_lines = 0;
    let mut lines = 0;
    for (index, raw) in data.split(|byte| *byte == b'\n').enumerate() {
        let text = String::from_utf8_lossy(raw);
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        lines += 1;
        let number = index + 1;
        let broken = |chain| Scan {
            integrity: LogIntegrity::Broken { line: number },
            chain,
            ends_with_newline,
        };
        if let Some((payload, claimed)) = split_chain(text) {
            if chain_value(&chain, &payload) != claimed {
                return Ok(broken(chain));
            }
            chain = claimed.to_string();
            chained_lines += 1;
        } else if chained_lines > 0 && parse_line(text).is_ok() {
            return Ok(broken(chain));
        }
    }
    let integrity = if chained_lines == 0 {
        LogIntegrity::NotChained { lines }
    } else {
        LogIntegrity::Verified {
            chained_lines,
            last_chain: chain.clone(),
        }
    };
    Ok(Scan {
        integrity,
        chain,
        ends_with_newline,
    })
}

/// Check the chain of the log at `path`. See [`LogIntegrity`].
pub fn verify_log(path: &Path) -> io::Result<LogIntegrity> {
    Ok(scan(path)?.integrity)
}

/// An open, append-only log for one session.
pub struct ActivityLog {
    file: File,
    path: PathBuf,
    /// The chain value of the last line written, or of the last line already
    /// in the file when the log is reopened.
    chain: String,
}

impl ActivityLog {
    /// Create `<dir>/<start>-<session id>.jsonl`, creating `dir` if needed.
    /// An existing file is continued, and its chain carries on from its last
    /// line.
    pub fn create(dir: &Path, id: SessionId, started: OffsetDateTime) -> io::Result<Self> {
        create_private_dir_all(dir)?;
        let path = dir.join(format!("{}-{id}.jsonl", format_stamp(started)));
        let existing = scan(&path)?;
        let mut file = open_private_append(&path)?;
        if !existing.ends_with_newline {
            // A crash left a partial line; keep it apart from the next event.
            file.write_all(b"\n")?;
        }
        Ok(Self {
            file,
            path,
            chain: existing.chain,
        })
    }

    /// Append one event, with secrets masked (see [`redact_event`]). Flushed
    /// immediately so a crash loses nothing.
    pub fn append(&mut self, event: &Event) -> io::Result<()> {
        let payload = encode_line(&redact_event(event));
        let chain = chain_value(&self.chain, &payload);
        let mut line = chained_line(&payload, &chain);
        line.push('\n');
        self.file.write_all(line.as_bytes())?;
        self.file.flush()?;
        // Advance only once the line is on disk.
        self.chain = chain;
        Ok(())
    }

    /// The log file's path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Writes events into one log per session, opening logs as sessions appear.
///
/// Failures are logged and swallowed: losing the activity log must never
/// disturb a running session.
pub struct LogSet {
    dir: PathBuf,
    logs: HashMap<SessionId, ActivityLog>,
}

impl LogSet {
    /// Write logs into `dir`.
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            logs: HashMap::new(),
        }
    }

    /// Append `event` to its session's log.
    pub fn record(&mut self, event: &Event) {
        if !self.logs.contains_key(&event.session_id) {
            match ActivityLog::create(&self.dir, event.session_id, event.ts) {
                Ok(log) => {
                    self.logs.insert(event.session_id, log);
                }
                Err(e) => {
                    tracing::warn!("cannot open activity log in {}: {e}", self.dir.display());
                    return;
                }
            }
        }
        if let Some(log) = self.logs.get_mut(&event.session_id) {
            if let Err(e) = log.append(event) {
                tracing::warn!("cannot write {}: {e}", log.path().display());
            }
        }
    }
}

/// A log file found on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogInfo {
    /// The session the log belongs to.
    pub id: SessionId,
    /// The log file.
    pub path: PathBuf,
    /// When the session started, from the file name.
    pub started: OffsetDateTime,
}

/// Parse `<stamp>-<id>.jsonl`.
fn parse_log_name(path: &Path) -> Option<LogInfo> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_suffix(".jsonl")?;
    let (stamp, id) = stem.split_once('-')?;
    Some(LogInfo {
        id: id.parse().ok()?,
        started: parse_stamp(stamp)?,
        path: path.to_path_buf(),
    })
}

/// The logs in `dir`, newest first. A missing directory means no logs.
pub fn list_logs(dir: &Path) -> io::Result<Vec<LogInfo>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut logs: Vec<LogInfo> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| parse_log_name(&entry.path()))
        .collect();
    logs.sort_by(|a, b| b.started.cmp(&a.started).then_with(|| b.id.cmp(&a.id)));
    Ok(logs)
}

/// Read every event in a log. Lines that cannot be parsed are skipped, so a
/// log damaged by a crash or written by a newer Sakshi still loads.
pub fn read_events(path: &Path) -> io::Result<Vec<Event>> {
    let reader = BufReader::new(File::open(path)?);
    let mut events = Vec::new();
    for line in reader.split(b'\n') {
        let line = line?;
        let text = String::from_utf8_lossy(&line);
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        match parse_line(text) {
            Ok(event) => events.push(event),
            Err(e) => tracing::debug!("skipping unreadable log line in {}: {e}", path.display()),
        }
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use sakshi_core::{Badge, EventKind, SessionState};

    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("sakshi-store-{}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn at(secs: i64, id: u64, kind: EventKind) -> Event {
        Event {
            session_id: SessionId(id),
            ts: OffsetDateTime::from_unix_timestamp(1_800_000_000 + secs).unwrap(),
            kind,
        }
    }

    fn msg(secs: i64, id: u64, text: &str) -> Event {
        at(secs, id, EventKind::Message { text: text.into() })
    }

    #[test]
    fn stamps_round_trip() {
        let ts = OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let stamp = format_stamp(ts);
        assert_eq!(stamp.len(), 16);
        assert_eq!(parse_stamp(&stamp), Some(ts));
    }

    #[test]
    fn bad_stamps_are_rejected() {
        for s in [
            "",
            "2026",
            "20261324T000000Z",
            "20260101T000000",
            "garbage-garbage1",
        ] {
            assert_eq!(parse_stamp(s), None, "{s}");
        }
    }

    #[test]
    fn events_survive_a_write_and_read() {
        let dir = Scratch::new("roundtrip");
        let events = vec![
            at(
                0,
                7,
                EventKind::Session {
                    name: "claude".into(),
                    agent: "claude".into(),
                    cwd: "/w".into(),
                },
            ),
            at(1, 7, EventKind::State(SessionState::Working)),
            at(
                2,
                7,
                EventKind::Trust {
                    badge: Badge::Green,
                    findings: Vec::new(),
                },
            ),
            msg(3, 7, "multi\nline \"quoted\""),
        ];
        let mut log = ActivityLog::create(&dir.0, SessionId(7), events[0].ts).unwrap();
        for e in &events {
            log.append(e).unwrap();
        }
        assert_eq!(read_events(log.path()).unwrap(), events);
    }

    #[test]
    fn secrets_are_masked_in_what_reaches_the_disk() {
        let dir = Scratch::new("redact");
        let mut set = LogSet::new(dir.0.clone());
        set.record(&at(
            0,
            1,
            EventKind::Command {
                command: "curl --token abc123 https://x".into(),
            },
        ));
        let log = &list_logs(&dir.0).unwrap()[0];
        let raw = std::fs::read_to_string(&log.path).unwrap();
        assert!(!raw.contains("abc123"), "{raw}");
        assert!(raw.contains("[redacted]"), "{raw}");
    }

    #[cfg(unix)]
    #[test]
    fn logs_are_private_to_the_user() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Scratch::new("perms");
        let mut set = LogSet::new(dir.0.join("sessions"));
        set.record(&msg(0, 1, "hi"));
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir.0.join("sessions")), 0o700);
        let log = &list_logs(&dir.0.join("sessions")).unwrap()[0];
        assert_eq!(mode(&log.path), 0o600);
    }

    #[test]
    fn appending_continues_an_existing_log() {
        let dir = Scratch::new("append");
        let first = msg(0, 1, "a");
        let mut log = ActivityLog::create(&dir.0, SessionId(1), first.ts).unwrap();
        log.append(&first).unwrap();
        let path = log.path().to_path_buf();
        drop(log);
        let mut again = ActivityLog::create(&dir.0, SessionId(1), first.ts).unwrap();
        again.append(&msg(1, 1, "b")).unwrap();
        assert_eq!(read_events(&path).unwrap().len(), 2);
    }

    #[test]
    fn unreadable_lines_are_skipped() {
        let dir = Scratch::new("damaged");
        std::fs::create_dir_all(&dir.0).unwrap();
        let path = dir.0.join("log.jsonl");
        let good = encode_line(&msg(0, 1, "kept"));
        let mut content = b"not json\n\xff\xfe\n".to_vec();
        content.extend_from_slice(good.as_bytes());
        content.extend_from_slice(b"\n{\"v\":1,\"truncated\n");
        std::fs::write(&path, content).unwrap();
        let events = read_events(&path).unwrap();
        assert_eq!(events, vec![msg(0, 1, "kept")]);
    }

    #[test]
    fn a_log_set_keeps_one_file_per_session() {
        let dir = Scratch::new("logset");
        let mut set = LogSet::new(dir.0.clone());
        set.record(&msg(0, 1, "a1"));
        set.record(&msg(1, 2, "b1"));
        set.record(&msg(2, 1, "a2"));
        let logs = list_logs(&dir.0).unwrap();
        assert_eq!(logs.len(), 2);
        let counts: HashMap<SessionId, usize> = logs
            .iter()
            .map(|l| (l.id, read_events(&l.path).unwrap().len()))
            .collect();
        assert_eq!(counts[&SessionId(1)], 2);
        assert_eq!(counts[&SessionId(2)], 1);
    }

    #[test]
    fn logs_are_listed_newest_first_and_junk_is_ignored() {
        let dir = Scratch::new("list");
        let mut set = LogSet::new(dir.0.clone());
        set.record(&msg(0, 1, "old"));
        set.record(&msg(100, 2, "new"));
        std::fs::write(dir.0.join("notes.txt"), "x").unwrap();
        std::fs::write(dir.0.join("bad-name.jsonl"), "x").unwrap();
        let logs = list_logs(&dir.0).unwrap();
        let ids: Vec<_> = logs.iter().map(|l| l.id).collect();
        assert_eq!(ids, [SessionId(2), SessionId(1)]);
    }

    #[test]
    fn a_missing_directory_has_no_logs() {
        let dir = Scratch::new("missing");
        assert!(list_logs(&dir.0).unwrap().is_empty());
    }

    /// Write `events` to a fresh log and return its path.
    fn chained_log(dir: &Scratch, events: &[Event]) -> PathBuf {
        let mut log = ActivityLog::create(&dir.0, SessionId(9), events[0].ts).unwrap();
        for e in events {
            log.append(e).unwrap();
        }
        log.path().to_path_buf()
    }

    fn three_events() -> Vec<Event> {
        vec![msg(0, 9, "first"), msg(1, 9, "second"), msg(2, 9, "third")]
    }

    fn rewrite(path: &Path, change: impl Fn(&str) -> String) {
        let text = std::fs::read_to_string(path).unwrap();
        std::fs::write(path, change(&text)).unwrap();
    }

    #[test]
    fn a_chained_log_verifies_and_reads_as_before() {
        let dir = Scratch::new("chain-ok");
        let events = three_events();
        let path = chained_log(&dir, &events);
        assert_eq!(read_events(&path).unwrap(), events);
        match verify_log(&path).unwrap() {
            LogIntegrity::Verified {
                chained_lines,
                last_chain,
            } => {
                assert_eq!(chained_lines, 3);
                assert_eq!(last_chain.len(), 64);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_edited_middle_line_is_broken() {
        let dir = Scratch::new("chain-edit-middle");
        let path = chained_log(&dir, &three_events());
        rewrite(&path, |t| t.replace("second", "SECOND"));
        assert_eq!(verify_log(&path).unwrap(), LogIntegrity::Broken { line: 2 });
    }

    #[test]
    fn an_edited_last_line_is_broken() {
        let dir = Scratch::new("chain-edit-last");
        let path = chained_log(&dir, &three_events());
        rewrite(&path, |t| t.replace("third", "THIRD"));
        assert_eq!(verify_log(&path).unwrap(), LogIntegrity::Broken { line: 3 });
    }

    #[test]
    fn a_deleted_line_is_broken() {
        let dir = Scratch::new("chain-delete");
        let path = chained_log(&dir, &three_events());
        rewrite(&path, |t| {
            t.lines()
                .enumerate()
                .filter(|(i, _)| *i != 1)
                .map(|(_, l)| format!("{l}\n"))
                .collect()
        });
        assert_eq!(verify_log(&path).unwrap(), LogIntegrity::Broken { line: 2 });
    }

    #[test]
    fn reordered_lines_are_broken() {
        let dir = Scratch::new("chain-reorder");
        let path = chained_log(&dir, &three_events());
        rewrite(&path, |t| {
            let mut lines: Vec<&str> = t.lines().collect();
            lines.swap(0, 1);
            lines.iter().map(|l| format!("{l}\n")).collect()
        });
        assert_eq!(verify_log(&path).unwrap(), LogIntegrity::Broken { line: 1 });
    }

    #[test]
    fn a_line_added_after_the_chain_is_broken() {
        let dir = Scratch::new("chain-insert");
        let path = chained_log(&dir, &three_events());
        let extra = encode_line(&msg(3, 9, "smuggled"));
        rewrite(&path, |t| format!("{t}{extra}\n"));
        assert_eq!(verify_log(&path).unwrap(), LogIntegrity::Broken { line: 4 });
    }

    #[test]
    fn reopening_continues_the_chain() {
        let dir = Scratch::new("chain-reopen");
        let events = three_events();
        let path = chained_log(&dir, &events[..2]);
        let mut again = ActivityLog::create(&dir.0, SessionId(9), events[0].ts).unwrap();
        again.append(&events[2]).unwrap();
        assert_eq!(read_events(&path).unwrap(), events);
        assert!(matches!(
            verify_log(&path).unwrap(),
            LogIntegrity::Verified {
                chained_lines: 3,
                ..
            }
        ));
    }

    #[test]
    fn logs_from_before_chains_are_not_chained() {
        let dir = Scratch::new("chain-old");
        std::fs::create_dir_all(&dir.0).unwrap();
        let path = dir.0.join("old.jsonl");
        let text: String = three_events()
            .iter()
            .map(|e| format!("{}\n", encode_line(e)))
            .collect();
        std::fs::write(&path, text).unwrap();
        assert_eq!(
            verify_log(&path).unwrap(),
            LogIntegrity::NotChained { lines: 3 }
        );
        assert_eq!(read_events(&path).unwrap(), three_events());
    }

    #[test]
    fn a_chain_started_on_an_old_log_verifies_from_its_first_chained_line() {
        let dir = Scratch::new("chain-upgrade");
        std::fs::create_dir_all(&dir.0).unwrap();
        let path = dir.0.join("9-upgraded.jsonl");
        std::fs::write(&path, format!("{}\n", encode_line(&msg(0, 9, "old")))).unwrap();
        let mut log = ActivityLog::create(&dir.0, SessionId(9), msg(0, 9, "").ts).unwrap();
        log.append(&msg(1, 9, "new")).unwrap();
        assert_eq!(
            verify_log(log.path()).unwrap(),
            LogIntegrity::Verified {
                chained_lines: 1,
                last_chain: log.chain.clone(),
            }
        );
    }

    #[test]
    fn a_crash_mid_line_is_not_tampering() {
        let dir = Scratch::new("chain-crash");
        let events = three_events();
        let path = chained_log(&dir, &events[..2]);
        // A partial write: no newline, not a complete message.
        let mut raw = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        raw.write_all(b"{\"v\":1,\"session_id\":\"9\",\"ty")
            .unwrap();
        drop(raw);
        assert!(matches!(
            verify_log(&path).unwrap(),
            LogIntegrity::Verified {
                chained_lines: 2,
                ..
            }
        ));
        // Resuming starts a fresh line and carries on the chain.
        let mut again = ActivityLog::create(&dir.0, SessionId(9), events[0].ts).unwrap();
        again.append(&events[2]).unwrap();
        assert!(matches!(
            verify_log(&path).unwrap(),
            LogIntegrity::Verified {
                chained_lines: 3,
                ..
            }
        ));
    }

    #[test]
    fn a_saved_last_chain_shows_lines_lost_from_the_end() {
        let dir = Scratch::new("chain-truncate");
        let path = chained_log(&dir, &three_events());
        let LogIntegrity::Verified { last_chain, .. } = verify_log(&path).unwrap() else {
            panic!("expected a verified log");
        };
        rewrite(&path, |t| {
            t.lines().take(2).map(|l| format!("{l}\n")).collect()
        });
        // The shorter log still verifies, so only the saved value shows the loss.
        let LogIntegrity::Verified {
            last_chain: now, ..
        } = verify_log(&path).unwrap()
        else {
            panic!("expected a verified log");
        };
        assert_ne!(now, last_chain);
    }

    #[test]
    fn the_data_dir_can_be_overridden() {
        // Only this test touches the variable, so setting it here is safe.
        std::env::set_var(DATA_DIR_ENV, "/somewhere/else");
        assert_eq!(data_dir(), Some(PathBuf::from("/somewhere/else")));
        std::env::remove_var(DATA_DIR_ENV);
        assert_ne!(data_dir(), Some(PathBuf::from("/somewhere/else")));
    }
}
