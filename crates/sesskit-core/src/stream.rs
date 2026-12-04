//! Bounded read-only JSONL observation over persisted history.

use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;
use serde_json::{json, Value};

use crate::commands::resolve_ref_projected;
use crate::envelope::{ApiError, EXIT_ERROR};
use crate::models::{status_label, SessionInfo};
use crate::parsers::{codex::turn::TurnState, ScanOptions};
use crate::transcript::{append_jsonl_events, codex_snapshot_events, load_events, TranscriptEvent};

pub const STREAM_SCHEMA_ID: &str = "sesskit.message-stream/v1";

#[derive(Debug, Clone)]
pub struct StreamQuery {
    pub home: PathBuf,
    pub session_ref: String,
    pub once: bool,
    pub unbounded: bool,
    pub timeout_secs: f64,
    pub max_events: usize,
    pub max_records: usize,
    pub max_bytes: usize,
    pub poll_interval_ms: u64,
    pub polls: Option<usize>,
    pub cursor: Option<String>,
    pub scan_limit: usize,
    pub include_missing_cwd: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct StreamRecord<E = Value> {
    pub schema: &'static str,
    pub session: String,
    pub seq: usize,
    pub generation: String,
    pub mode: &'static str,
    #[serde(rename = "type")]
    pub record_type: &'static str,
    pub state: &'static str,
    pub history_state: &'static str,
    pub key: Option<String>,
    pub event: Option<E>,
    pub complete: Option<bool>,
    pub reason: Option<String>,
    pub gap: bool,
    pub cursor: Option<String>,
    pub outcome: Option<Value>,
    pub truncated: bool,
    pub error: Option<Value>,
}

fn record<E>(
    session: &str,
    generation: &str,
    state: &'static str,
    ty: &'static str,
) -> StreamRecord<E> {
    StreamRecord {
        schema: STREAM_SCHEMA_ID,
        session: session.to_owned(),
        seq: 0,
        generation: generation.to_owned(),
        mode: "history",
        record_type: ty,
        state,
        history_state: state,
        key: None,
        event: None,
        complete: None,
        reason: None,
        gap: false,
        cursor: None,
        outcome: None,
        truncated: false,
        error: None,
    }
}

fn error_payload(exc: &ApiError) -> Value {
    json!({"code": exc.code, "message": exc.message, "hint": exc.hint, "next_commands": exc.next_commands})
}

pub fn stream_error_record(session_ref: &str, exc: &ApiError) -> StreamRecord {
    let session = if session_ref.is_empty() {
        "unknown"
    } else {
        session_ref
    };
    let mut out: StreamRecord = record(session, "unavailable", "unavailable", "end");
    out.seq = 1;
    out.reason = Some("error".into());
    out.error = Some(error_payload(exc));
    out
}

type FileStamp = (u64, Option<SystemTime>);

#[derive(PartialEq, Eq)]
struct SourceStamp {
    id: u64,
    size: u64,
    modified: Option<SystemTime>,
    wal: Option<FileStamp>,
    companion: Option<(FileStamp, Option<FileStamp>)>,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    fs::metadata(path)
        .ok()
        .map(|m| (m.len(), m.modified().ok()))
}

fn wal_path(path: &Path) -> PathBuf {
    let mut wal = path.as_os_str().to_os_string();
    wal.push("-wal");
    PathBuf::from(wal)
}

fn source_stamp(session: &SessionInfo) -> Result<SourceStamp, ApiError> {
    let mut path = PathBuf::from(&session.path);
    if session.source == "cursor" && path.is_dir() && path.join("store.db").is_file() {
        path = path.join("store.db");
    }
    let meta = fs::metadata(&path)
        .map_err(|e| ApiError::not_found(format!("cannot read history: {e}")))?;
    let mut hasher = DefaultHasher::new();
    path.hash(&mut hasher);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino()).hash(&mut hasher);
    }
    #[cfg(not(unix))]
    meta.created().ok().hash(&mut hasher);
    let companion = match session.source.as_str() {
        "antigravity" => crate::parsers::antigravity_errors::companion_path(&path),
        "cursor" => Some(
            crate::parsers::cursor::history_paths(&path)
                .0
                .join("prompt_history.json"),
        ),
        _ => None,
    }
    .and_then(|p| Some((file_stamp(&p)?, file_stamp(&wal_path(&p)))));
    Ok(SourceStamp {
        id: hasher.finish(),
        size: meta.len(),
        modified: meta.modified().ok(),
        wal: file_stamp(&wal_path(&path)),
        companion,
    })
}

// A versioned checkpoint binds the session, source identity and the exact
// previously delivered prefix. It is valid across a pure append only.
#[derive(Clone, Copy)]
struct Position {
    source: u64,
    generation: u64,
    index: usize,
    digest: u64,
}

impl Position {
    fn encode(&self) -> String {
        format!(
            "v2:{:016x}:{:016x}:{}:{:016x}",
            self.source, self.generation, self.index, self.digest
        )
    }
    fn decode(s: &str) -> Option<Self> {
        let [version, source, generation, index, digest]: [&str; 5] =
            s.split(':').collect::<Vec<_>>().try_into().ok()?;
        (version == "v2").then_some(Self {
            source: u64::from_str_radix(source, 16).ok()?,
            generation: u64::from_str_radix(generation, 16).ok()?,
            index: index.parse().ok()?,
            digest: u64::from_str_radix(digest, 16).ok()?,
        })
    }
}

fn next_digest(last: u64, event: &Value) -> u64 {
    let mut hasher = DefaultHasher::new();
    last.hash(&mut hasher);
    event.hash(&mut hasher);
    hasher.finish()
}

fn prefix_hash(events: &[Value], count: usize) -> Option<u64> {
    Some(events.get(..count)?.iter().fold(0, next_digest))
}

struct Snapshot {
    events: Vec<Value>,
    tail: Option<JsonlTail>,
    codex_turn: Option<TurnState>,
}

fn snapshot(session: &SessionInfo, stamp: &mut SourceStamp) -> Result<Snapshot, ApiError> {
    if session.source != "codex" {
        return Ok(Snapshot {
            events: load_events(session)?
                .into_iter()
                .map(TranscriptEvent::into_json)
                .collect(),
            tail: JsonlTail::open(session, stamp),
            codex_turn: None,
        });
    }

    // Decode outcome and events from the exact prefix used to seed the tail.
    // A growing file may commit more records during this read; their bytes
    // belong to the next poll. Retry replacement or in-place rewrite races.
    for _ in 0..3 {
        let mut bytes = Vec::new();
        fs::File::open(&session.path)
            .and_then(|file| file.take(stamp.size).read_to_end(&mut bytes))
            .map_err(|e| ApiError::not_found(format!("cannot read Codex history: {e}")))?;
        let after = source_stamp(session)?;
        if bytes.len() as u64 == stamp.size
            && after.id == stamp.id
            && (after.size > stamp.size || after == *stamp)
        {
            bytes.truncate(complete_prefix_len(&bytes));
            let tail = JsonlTail::from_committed_bytes(&bytes);
            let (events, turn) = codex_snapshot_events(&bytes);
            return Ok(Snapshot {
                events: events.into_iter().map(TranscriptEvent::into_json).collect(),
                tail: Some(tail),
                codex_turn: Some(turn),
            });
        }
        *stamp = after;
    }
    Err(ApiError::new(
        "history_changed",
        "Codex history changed during the snapshot read",
        EXIT_ERROR,
    ))
}

fn complete_prefix_len(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |at| at + 1)
}

// Codex/Claude append ordered JSONL. Retain the last complete offset and
// check the immutable head and last consumed bytes before reading the suffix.
struct JsonlTail {
    offset: u64,
    fingerprint: u64,
    head_len: usize,
}

impl JsonlTail {
    fn from_committed_bytes(bytes: &[u8]) -> Self {
        let head_len = bytes.len().min(512);
        let mut hash = DefaultHasher::new();
        bytes[..head_len].hash(&mut hash);
        bytes[bytes.len() - head_len..].hash(&mut hash);
        Self {
            offset: bytes.len() as u64,
            fingerprint: hash.finish(),
            head_len,
        }
    }

    fn fingerprint(file: &mut fs::File, offset: u64, head_len: usize) -> Option<u64> {
        let mut hash = DefaultHasher::new();
        let mut buf = [0; 512];
        file.seek(SeekFrom::Start(0)).ok()?;
        file.read_exact(&mut buf[..head_len]).ok()?;
        buf[..head_len].hash(&mut hash);
        let size = offset.min(buf.len() as u64) as usize;
        file.seek(SeekFrom::Start(offset - size as u64)).ok()?;
        file.read_exact(&mut buf[..size]).ok()?;
        buf[..size].hash(&mut hash);
        Some(hash.finish())
    }

    fn open(session: &SessionInfo, stamp: &SourceStamp) -> Option<Self> {
        if !matches!(session.source.as_str(), "claude" | "codex")
            || stamp.size == 0
            || source_stamp(session).ok()? != *stamp
        {
            return None;
        }
        let mut file = fs::File::open(&session.path).ok()?;
        file.seek(SeekFrom::Start(stamp.size - 1)).ok()?;
        let mut last = [0];
        file.read_exact(&mut last).ok()?;
        if last[0] != b'\n' {
            return None;
        }
        let head_len = stamp.size.min(512) as usize;
        Some(Self {
            offset: stamp.size,
            fingerprint: Self::fingerprint(&mut file, stamp.size, head_len)?,
            head_len,
        })
    }

    fn advance(&mut self, path: &Path, size: u64) -> Option<Vec<u8>> {
        let growth = size.checked_sub(self.offset)?;
        if growth == 0 || growth > 16 * 1024 * 1024 {
            return None;
        }
        let mut file = fs::File::open(path).ok()?;
        if Self::fingerprint(&mut file, self.offset, self.head_len)? != self.fingerprint {
            return None;
        }
        let mut suffix = vec![0; growth as usize];
        file.read_exact(&mut suffix).ok()?;
        suffix.truncate(complete_prefix_len(&suffix));
        self.offset += suffix.len() as u64;
        self.fingerprint = Self::fingerprint(&mut file, self.offset, self.head_len)?;
        Some(suffix)
    }
}

fn serialize(mut rec: StreamRecord, seq: usize) -> Vec<u8> {
    rec.seq = seq;
    let mut line = serde_json::to_vec(&rec).expect("stream record contains only JSON values");
    line.push(b'\n');
    line
}

struct BudgetBuffer<'a> {
    bytes: &'a mut Vec<u8>,
    limit: usize,
}

impl Write for BudgetBuffer<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
            return Err(io::Error::other(
                "stream record exceeds remaining byte budget",
            ));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Output<'a, W> {
    writer: &'a mut W,
    seq: usize,
    bytes: usize,
    max_bytes: usize,
    max_records: usize,
}

impl<W: Write> Output<'_, W> {
    fn fits(&self, pending: &[&[u8]]) -> bool {
        pending.len() <= self.max_records.saturating_sub(self.seq)
            && pending.iter().map(|line| line.len()).sum::<usize>()
                <= self.max_bytes.saturating_sub(self.bytes)
    }
    fn push(&mut self, line: &[u8]) -> io::Result<()> {
        self.writer.write_all(line)?;
        self.writer.flush()?;
        self.seq += 1;
        self.bytes += line.len();
        Ok(())
    }
}

struct View<'a> {
    session: &'a str,
    state: &'static str,
    position: Position,
    outcome: Value,
}

impl View<'_> {
    fn record(&self, kind: &'static str) -> StreamRecord {
        record(
            self.session,
            &format!("{:016x}", self.position.generation),
            self.state,
            kind,
        )
    }
    fn update_codex_outcome(&mut self, turn: Option<&TurnState>) -> bool {
        let Some(outcome) = turn.map(TurnState::outcome) else {
            return false;
        };
        if self.outcome == outcome {
            return false;
        }
        self.outcome = outcome;
        true
    }

    fn checkpoint(&self, truncated: bool) -> StreamRecord {
        let mut checkpoint = self.record("checkpoint");
        checkpoint.cursor = Some(self.position.encode());
        checkpoint.outcome = Some(self.outcome.clone());
        checkpoint.truncated = truncated;
        checkpoint
    }

    fn terminal(&self, seq: usize, reason: &str, truncated: bool) -> (Vec<u8>, Vec<u8>) {
        let checkpoint = self.checkpoint(truncated);
        let mut end = checkpoint.clone();
        end.record_type = "end";
        end.reason = Some(reason.into());
        (serialize(checkpoint, seq), serialize(end, seq + 1))
    }
}

fn io_error(err: io::Error) -> ApiError {
    ApiError::new("stream_write_failed", err.to_string(), EXIT_ERROR)
}

pub fn run_stream<W: Write>(q: &StreamQuery, writer: &mut W) -> Result<(), ApiError> {
    if !q.unbounded
        && (!q.timeout_secs.is_finite()
            || q.timeout_secs <= 0.0
            || q.max_bytes < 1024
            || q.max_records < 2
            || q.max_events == 0)
    {
        return Err(ApiError::usage(
            "stream requires positive duration and event limit, at least 2 records and 1024 bytes",
        ));
    }
    let opts = ScanOptions {
        limit: q.scan_limit,
        include_missing_cwd: q.include_missing_cwd,
        home: q.home.clone(),
    };
    let session = resolve_ref_projected(&q.session_ref, &opts, false)?;
    let key = session.key();
    let mut stamp = source_stamp(&session)?;
    let Snapshot {
        mut events,
        mut tail,
        mut codex_turn,
    } = snapshot(&session, &mut stamp)?;
    let mut source_hasher = DefaultHasher::new();
    key.hash(&mut source_hasher);
    stamp.id.hash(&mut source_hasher);
    let mut source = source_hasher.finish();
    let resume = q
        .cursor
        .as_deref()
        .and_then(Position::decode)
        .filter(|p| p.source == source && prefix_hash(&events, p.index) == Some(p.digest));
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let mut view = View {
        session: &key,
        state: if events.is_empty() {
            "empty"
        } else {
            "available"
        },
        outcome: codex_turn.as_ref().map_or_else(|| {
            let status = status_label(&session.status_tag);
            json!({"status": status, "evidence": {"origin": if status == "unknown" { "unknown" } else { "native" }}})
        }, TurnState::outcome),
        position: resume.unwrap_or(Position {
            source,
            generation: now,
            index: 0,
            digest: 0,
        }),
    };
    let mut output = Output {
        writer,
        seq: 0,
        bytes: 0,
        max_bytes: if q.unbounded { usize::MAX } else { q.max_bytes },
        max_records: if q.unbounded {
            usize::MAX
        } else {
            q.max_records
        },
    };
    let mut needs_reset = q.cursor.is_some() && resume.is_none();
    let mut state = view.record("state");
    state.reason = Some("history_snapshot".into());
    state.outcome = Some(view.outcome.clone());
    let state = serialize(state, 1);
    let (cp, end) = view.terminal(2, "budget_reached", true);
    if output.fits(&[&state, &cp, &end]) {
        output.push(&state).map_err(io_error)?;
    }
    let started = Instant::now();
    let mut polls = 0;
    let mut emitted = 0;
    let mut truncated = false;
    let mut checkpoint_due = false;
    let mut line = Vec::with_capacity(4096);
    let reason = 'observe: loop {
        polls += 1;
        if needs_reset {
            let mut reset = view.record("reset");
            reset.gap = true;
            reset.reason = Some("source_or_history_changed".into());
            let reset = serialize(reset, output.seq + 1);
            let (cp, end) = view.terminal(output.seq + 2, "budget_reached", true);
            if !output.fits(&[&reset, &cp, &end]) {
                truncated = true;
                break "budget_reached";
            }
            output.push(&reset).map_err(io_error)?;
            needs_reset = false;
        }
        for event in &events[view.position.index..] {
            if !q.unbounded && emitted >= q.max_events {
                truncated = true;
                break 'observe "budget_reached";
            }
            let prev = view.position;
            view.position.index += 1;
            let mut item = record(
                view.session,
                &format!("{:016x}", view.position.generation),
                view.state,
                "upsert",
            );
            item.seq = output.seq + 1;
            item.key = Some(format!("history:{}", view.position.index));
            item.event = Some(event);
            let (cp, end) = view.terminal(output.seq + 2, "budget_reached", true);
            line.clear();
            let remaining = output
                .max_bytes
                .saturating_sub(output.bytes)
                .saturating_sub(cp.len() + end.len());
            if !output.fits(&[&[], &cp, &end])
                || crate::envelope::write_json(
                    &mut BudgetBuffer {
                        bytes: &mut line,
                        limit: remaining,
                    },
                    &item,
                    true,
                )
                .is_err()
            {
                view.position = prev;
                truncated = true;
                break 'observe "budget_reached";
            }
            view.position.digest = next_digest(prev.digest, event);
            output.push(&line).map_err(io_error)?;
            emitted += 1;
        }
        if q.once || q.polls.is_some_and(|max| polls >= max) {
            break "complete";
        }
        let remaining = q.timeout_secs - started.elapsed().as_secs_f64();
        if !q.unbounded && remaining <= 0.0 {
            break "timeout";
        }
        if checkpoint_due {
            let checkpoint = serialize(view.checkpoint(false), output.seq + 1);
            let (cp, end) = view.terminal(output.seq + 2, "budget_reached", true);
            if !output.fits(&[&checkpoint, &cp, &end]) {
                truncated = true;
                break "budget_reached";
            }
            output.push(&checkpoint).map_err(io_error)?;
            checkpoint_due = false;
        }
        let interval = Duration::from_millis(q.poll_interval_ms.clamp(50, 60_000));
        std::thread::sleep(if q.unbounded {
            interval
        } else {
            Duration::from_secs_f64(remaining.min(interval.as_secs_f64()))
        });
        let mut next = match source_stamp(&session) {
            Ok(next) => next,
            Err(error) => {
                let mut end = view.record("end");
                end.error = Some(error_payload(&error));
                end.reason = Some("error".into());
                end.state = "unavailable";
                end.history_state = "unavailable";
                let line = serialize(end, output.seq + 1);
                if output.fits(&[&line]) {
                    output.push(&line).map_err(io_error)?;
                }
                return Ok(());
            }
        };
        if next != stamp {
            if next.id == stamp.id && next.size > stamp.size {
                if let Some(suffix) = tail
                    .as_mut()
                    .and_then(|reader| reader.advance(Path::new(&session.path), next.size))
                {
                    let append =
                        append_jsonl_events(&session.source, &suffix, &events, codex_turn.as_mut());
                    events.extend(append.into_iter().map(TranscriptEvent::into_json));
                    checkpoint_due |= view.update_codex_outcome(codex_turn.as_ref());
                    view.state = if events.is_empty() {
                        "empty"
                    } else {
                        "available"
                    };
                    stamp = next;
                    continue;
                }
            }
            let Snapshot {
                events: updated,
                tail: next_tail,
                codex_turn: next_turn,
            } = match snapshot(&session, &mut next) {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    let mut end = view.record("end");
                    end.error = Some(error_payload(&error));
                    end.reason = Some("error".into());
                    end.state = "unavailable";
                    end.history_state = "unavailable";
                    let line = serialize(end, output.seq + 1);
                    if output.fits(&[&line]) {
                        output.push(&line).map_err(io_error)?;
                    }
                    return Ok(());
                }
            };
            tail = next_tail;
            codex_turn = next_turn;
            checkpoint_due |= view.update_codex_outcome(codex_turn.as_ref());
            if next.id != stamp.id
                || prefix_hash(&updated, view.position.index) != Some(view.position.digest)
            {
                let mut key_hash = DefaultHasher::new();
                key.hash(&mut key_hash);
                next.id.hash(&mut key_hash);
                source = key_hash.finish();
                view.position = Position {
                    source,
                    generation: view.position.generation.wrapping_add(1),
                    index: 0,
                    digest: 0,
                };
                needs_reset = true;
            }
            view.state = if updated.is_empty() {
                "empty"
            } else {
                "available"
            };
            stamp = next;
            events = updated;
        }
    };
    let (cp, end) = view.terminal(output.seq + 1, reason, truncated);
    if output.fits(&[&cp, &end]) {
        output.push(&cp).map_err(io_error)?;
        output.push(&end).map_err(io_error)?;
    } else {
        let mut end = view.record("end");
        end.truncated = true;
        end.reason = Some("budget_reached".into());
        let line = serialize(end, output.seq + 1);
        if output.fits(&[&line]) {
            output.push(&line).map_err(io_error)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    #[test]
    fn append_decoder_keeps_sequence_and_boundary_deduplication() {
        let previous = vec![json!({"type":"assistant_message","text":"same","seq":1})];
        let bytes = br#"{"type":"event_msg","payload":{"type":"agent_message","message":"same"}}
{"type":"event_msg","payload":{"type":"task_complete","error":{"message":"quota"}}}
"#;
        let events = append_jsonl_events("codex", bytes, &previous, None);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].seq, 2);
        assert_eq!(events[0].text.as_deref(), Some("quota"));
    }

    #[test]
    fn tail_waits_for_complete_line_and_rejects_rewritten_boundary() {
        let path = std::env::temp_dir().join(format!(
            "sesskit-tail-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::write(&path, b"old\nunfinished").unwrap();
        let mut tail = JsonlTail {
            offset: 4,
            head_len: 4,
            fingerprint: JsonlTail::fingerprint(&mut fs::File::open(&path).unwrap(), 4, 4).unwrap(),
        };
        assert!(tail.advance(&path, 14).unwrap().is_empty());
        assert_eq!(tail.offset, 4);
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"\nnext")
            .unwrap();
        assert_eq!(tail.advance(&path, 19).unwrap(), b"unfinished\n");
        fs::write(&path, b"new\nunfinished\nnext\n").unwrap();
        assert!(tail.advance(&path, 20).is_none());
        fs::remove_file(path).unwrap();
    }
}
