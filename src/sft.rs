//! Supervised-fine-tuning traces.
//!
//! Every model call a session makes is appended to a JSONL file as one record:
//! the exact messages that went to the provider and the exact completion that
//! came back. Because the request is captured *after* the agent has layered on
//! the system prompt, the compaction summary, and the goal/task/mode context, a
//! record is a faithful sample of the task the model was actually given — which
//! is what makes the file usable for training a model to drive Abacus, rather
//! than just a log of what happened.
//!
//! What is deliberately kept:
//!
//! * **The full prompt**, including system messages and the rolling summary, so
//!   the compaction flow is learnable rather than invisible.
//! * **Reasoning**, where the provider exposes it separately from the answer.
//! * **Tool calls with their arguments**, and the tool results that followed —
//!   already present in the next record's messages, so a chain of records
//!   reconstructs the whole episode.
//!
//! One record per model call rather than one per session: a turn that makes
//! eight tool calls is eight training samples, each with its own correct
//! continuation, and a session that is never cleanly finished still leaves
//! usable data behind.
//!
//! A request repeats nearly all of the one before it, so most records hold only
//! what changed: instead of `messages` they have `messages_delta`, a list in
//! which `[from, to]` stands for those messages of the record on the line
//! before, and an object is a new message. Saving every request whole made the
//! trace of one long session gigabytes. `abacus pull` writes every record whole
//! again, which is the form to train on.
//!
//! `source` distinguishes a live capture from one rebuilt out of a saved
//! session by `abacus pull all`. Records written before the field existed
//! (schema version 1) are all live, since reconstruction did not exist then —
//! a reader may treat an absent `source` as `live`.
//!
//! Traces are plain files with no rotation. They contain your prompts, your
//! code, and your tool output, so they stay local and are trivially deletable —
//! `[trace] enabled = false` or the `/config` row turns them off.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// Schema version, so a later reader can tell what it is looking at. Version 2
/// added `source`, distinguishing a live capture from one rebuilt after the
/// fact out of a saved session. Version 3 added `messages_delta`.
pub const TRACE_VERSION: u32 = 3;

/// One model call: what was asked, and what came back.
#[derive(Debug, Serialize)]
struct Record<'a> {
    version: u32,
    /// RFC 3339, UTC.
    timestamp: String,
    session: &'a str,
    model: &'a str,
    /// `live` when captured as the call happened, `session` when rebuilt from a
    /// saved transcript. A rebuilt sample is lower fidelity — see
    /// [`records_from_session`] — so a trainer can weight or drop them.
    source: &'a str,
    /// Which model call within the session, from 1.
    step: u64,
    /// Workflow mode in force for this call — AUTO, PLAN, or BUILD.
    mode: &'a str,
    /// Exactly what was sent, system messages and all...
    #[serde(skip_serializing_if = "Option::is_none")]
    messages: Option<&'a [Value]>,
    /// ...or how it differs from what the record before this one sent.
    #[serde(skip_serializing_if = "Option::is_none")]
    messages_delta: Option<Vec<Part<'a>>>,
    /// Tool schemas offered, by name. The full schemas are large and identical
    /// across a session; the names are what a sample needs to be interpretable.
    tools: Vec<&'a str>,
    completion: Completion<'a>,
}

/// One entry of `messages_delta`.
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum Part<'a> {
    /// The previous record's messages from the first index up to the second.
    Kept([usize; 2]),
    New(&'a Value),
}

#[derive(Debug, Serialize)]
struct Completion<'a> {
    #[serde(skip_serializing_if = "str::is_empty")]
    content: &'a str,
    /// Chain-of-thought, when the provider reports it apart from the answer.
    #[serde(skip_serializing_if = "str::is_empty")]
    reasoning: &'a str,
    #[serde(skip_serializing_if = "<[Value]>::is_empty")]
    tool_calls: Vec<Value>,
    /// True when the user interrupted before the reply finished, so a trainer
    /// can drop truncated samples.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    cancelled: bool,
}

/// One model call, as the caller hands it over. A struct rather than a long
/// argument list so the call site names what each part is.
pub struct Sample<'a> {
    pub session: &'a str,
    pub model: &'a str,
    pub mode: &'a str,
    /// The request exactly as sent, system messages included.
    pub messages: &'a [Value],
    pub tools: &'a [Value],
    pub content: &'a str,
    pub reasoning: &'a str,
    pub tool_calls: &'a [crate::tools::ToolCall],
    pub cancelled: bool,
}

/// Appends records for one session.
///
/// Cloneable and internally locked so the agent task can write while the UI
/// reads. Every failure is swallowed after the first report: a training log is
/// never worth interrupting a session for.
#[derive(Clone)]
pub struct TraceWriter {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    file: File,
    path: PathBuf,
    /// The last record's number, once something has asked for it.
    step: Option<u64>,
    /// What this writer last wrote, for the next record to build on.
    last: Option<Last>,
    /// Set once a write fails, so a broken trace reports once and then stops
    /// trying rather than failing on every call.
    broken: bool,
}

struct Last {
    messages: Vec<Value>,
    /// Where its line ends in the file.
    end: u64,
    /// How many bytes of deltas may follow before the next whole record. As
    /// many as the last whole one took: the file stays within a few times the
    /// size of the conversation, and a damaged or cut-off line costs no more
    /// than the records up to the next whole one.
    room: usize,
}

impl TraceWriter {
    /// Open (creating if needed) the trace for `session` under `directory`.
    pub fn open(directory: &Path, session: &str) -> Result<Self> {
        std::fs::create_dir_all(directory).with_context(|| format!("could not create {}", directory.display()))?;
        let path = directory.join(format!("{session}.jsonl"));
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("could not open {}", path.display()))?;
        Ok(Self { inner: Arc::new(Mutex::new(Inner { file, path, step: None, last: None, broken: false })) })
    }

    pub fn path(&self) -> PathBuf {
        self.lock().path.clone()
    }

    /// Records written so far, for the diagnostics panel.
    pub fn steps(&self) -> u64 {
        self.lock().last_step()
    }

    /// Append one model call. Returns the error only the first time, so a
    /// caller can surface it once; later failures are silent.
    pub fn record(&self, sample: Sample<'_>) -> Result<()> {
        let mut inner = self.lock();
        if inner.broken {
            return Ok(());
        }
        let step = inner.last_step() + 1;
        inner.step = Some(step);
        let length = inner.file.metadata().map(|file| file.len()).ok();
        // Only onto the line directly before: if another process has written to
        // this trace since, the record is written whole.
        let last = inner.last.take().filter(|last| Some(last.end) == length);
        let mut record = Record {
            version: TRACE_VERSION,
            timestamp: chrono::Utc::now().to_rfc3339(),
            session: sample.session,
            model: sample.model,
            source: "live",
            step,
            mode: sample.mode,
            messages: None,
            messages_delta: last.as_ref().and_then(|last| delta(&last.messages, sample.messages)),
            tools: sample
                .tools
                .iter()
                .filter_map(|tool| tool.pointer("/function/name").or_else(|| tool.get("name")).and_then(Value::as_str))
                .collect(),
            completion: Completion {
                content: sample.content,
                reasoning: sample.reasoning,
                tool_calls: sample
                    .tool_calls
                    .iter()
                    .map(|call| {
                        json!({
                            "id": call.id,
                            "name": call.name,
                            // Left as the raw string the model emitted: a
                            // trainer needs the bytes that were produced, not a
                            // re-encoding of them.
                            "arguments": call.arguments,
                        })
                    })
                    .collect(),
                cancelled: sample.cancelled,
            },
        };
        let mut line = serde_json::to_vec(&record).context("could not encode trace record")?;
        let room = last.map_or(0, |last| last.room);
        let room = if record.messages_delta.is_some() && line.len() <= room {
            room - line.len()
        } else {
            (record.messages, record.messages_delta) = (Some(sample.messages), None);
            line = serde_json::to_vec(&record).context("could not encode trace record")?;
            line.len()
        };
        line.push(b'\n');
        match inner.file.write_all(&line).and_then(|()| inner.file.flush()) {
            Ok(()) => {
                inner.last = length.map(|length| Last {
                    messages: sample.messages.to_vec(),
                    end: length + line.len() as u64,
                    room,
                });
                Ok(())
            }
            Err(error) => {
                inner.broken = true;
                Err(error).with_context(|| format!("could not write {}", inner.path.display()))
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Inner {
    /// The number of the last record. Resuming a session continues its trace,
    /// so numbering picks up where the file left off instead of restarting and
    /// colliding. Looked up on first use, because the terminal opens the trace
    /// on the thread that draws the screen.
    fn last_step(&mut self) -> u64 {
        *self.step.get_or_insert_with(|| last_step(&mut self.file).unwrap_or(0))
    }
}

/// The number of the last record in `trace`, read from its end: a long
/// session's trace can run to gigabytes. A last line cut short by a crash is
/// passed over.
fn last_step(trace: &mut (impl Read + Seek)) -> std::io::Result<u64> {
    #[derive(Deserialize)]
    struct Numbered {
        step: u64,
    }

    let mut end = trace.seek(SeekFrom::End(0))?;
    while end > 0 {
        let start = line_start(trace, end)?;
        trace.seek(SeekFrom::Start(start))?;
        let line = BufReader::new(trace.by_ref().take(end - start));
        if let Ok(record) = serde_json::from_reader::<_, Numbered>(line) {
            return Ok(record.step);
        }
        end = start;
    }
    Ok(0)
}

/// Where the line ending at `end` begins.
fn line_start(trace: &mut (impl Read + Seek), end: u64) -> std::io::Result<u64> {
    let mut buffer = vec![0_u8; 64 * 1024];
    // The line's own newline is not the one to look for.
    let mut before = end - 1;
    while before > 0 {
        let size = before.min(buffer.len() as u64);
        before -= size;
        let block = &mut buffer[..size as usize];
        trace.seek(SeekFrom::Start(before))?;
        trace.read_exact(block)?;
        if let Some(newline) = block.iter().rposition(|&byte| byte == b'\n') {
            return Ok(before + newline as u64 + 1);
        }
    }
    Ok(0)
}

/// How `messages` differ from the `previous` ones, or `None` when they share
/// nothing. More than the start is shared: older tool results are shortened in
/// place as a session goes on, and what follows them stays the same.
fn delta<'a>(previous: &[Value], messages: &'a [Value]) -> Option<Vec<Part<'a>>> {
    let mut parts = Vec::new();
    let mut next = 0;
    for message in messages {
        let Some(skipped) = previous[next..].iter().position(|earlier| earlier == message) else {
            parts.push(Part::New(message));
            continue;
        };
        let from = next + skipped;
        next = from + 1;
        match parts.last_mut() {
            Some(Part::Kept([_, to])) if *to == from => *to = next,
            _ => parts.push(Part::Kept([from, next])),
        }
    }
    parts.iter().any(|part| matches!(part, Part::Kept(_))).then_some(parts)
}

/// The messages a `messages_delta` stands for, given the previous record's.
/// `None` if it does not fit them.
fn apply_delta(previous: &[Value], delta: Value) -> Option<Vec<Value>> {
    let Value::Array(parts) = delta else { return None };
    let mut messages = Vec::new();
    for part in parts {
        if part.is_array() {
            let [from, to]: [usize; 2] = serde_json::from_value(part).ok()?;
            messages.extend_from_slice(previous.get(from..to)?);
        } else {
            messages.push(part);
        }
    }
    Some(messages)
}

/// Hand every record of `trace` to `each` as one line of JSON, with its
/// messages whole. Lines from before deltas, or that are no record at all, are
/// handed over as they are. A delta without the record it builds on is left
/// out: a synced trace can start with a few, because sync carries only the
/// newest part of a long one.
fn whole_records(mut trace: impl BufRead, mut each: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
    #[derive(Deserialize)]
    struct Head {
        version: u32,
        step: u64,
    }

    let mut last: Option<(u64, Vec<Value>)> = None;
    let mut line = Vec::new();
    loop {
        line.clear();
        if trace.read_until(b'\n', &mut line).context("could not read a trace")? == 0 {
            return Ok(());
        }
        let text = line.trim_ascii();
        if text.is_empty() {
            continue;
        }
        let before = last.take();
        let head = serde_json::from_slice::<Head>(text).ok().filter(|head| head.version >= 3);
        let (Some(head), Ok(mut record)) = (head, serde_json::from_slice::<Map<String, Value>>(text)) else {
            each(text)?;
            continue;
        };
        if let Some(delta) = record.remove("messages_delta") {
            let Some(messages) = before
                .filter(|(step, _)| step + 1 == head.step)
                .and_then(|(_, previous)| apply_delta(&previous, delta))
            else {
                continue;
            };
            record.insert("messages".into(), Value::Array(messages));
            each(&serde_json::to_vec(&record).context("could not encode trace record")?)?;
        } else {
            each(text)?;
        }
        if let Some(Value::Array(messages)) = record.remove("messages") {
            last = Some((head.step, messages));
        }
    }
}

/// Rebuild trace records from a saved session transcript.
///
/// A session file stores the *conversation*, not the requests that produced it,
/// so a rebuilt record is necessarily thinner than a live capture: there is no
/// reasoning (never persisted), no list of tools that were offered, and no
/// record of which mode each call ran under. What it does have is the prompt as
/// the model saw it and the completion it produced, which is the substance of a
/// training sample.
///
/// One record per assistant message: everything before it is the prompt, and it
/// is the correct continuation — the same shape a live trace produces.
///
/// One at a time, because together they are far larger than the session: each
/// repeats the conversation up to it.
pub fn records_from_session(session: &Value) -> impl Iterator<Item = Value> {
    let messages = session["messages"].as_array().map_or(&[][..], Vec::as_slice);
    let id = session["id"].as_str().unwrap_or("unknown");
    let model = session["model"].as_str().unwrap_or("unknown");
    let timestamp = session["updated_at"].as_str().unwrap_or_default();

    let mut step = 0u64;
    messages.iter().enumerate().filter_map(move |(index, message)| {
        if message["role"] != "assistant" {
            return None;
        }
        // An assistant message with neither text nor a call teaches nothing.
        let content = message["content"].as_str().unwrap_or_default();
        let calls = message["tool_calls"].as_array();
        if content.trim().is_empty() && calls.is_none_or(|calls| calls.is_empty()) {
            return None;
        }
        step += 1;
        let tool_calls = calls
            .map(|calls| {
                calls
                    .iter()
                    .map(|call| {
                        json!({
                            "id": call["id"],
                            "name": call.pointer("/function/name"),
                            "arguments": call.pointer("/function/arguments"),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let mut completion = json!({});
        if !content.is_empty() {
            completion["content"] = json!(content);
        }
        if !tool_calls.is_empty() {
            completion["tool_calls"] = json!(tool_calls);
        }
        Some(json!({
            "version": TRACE_VERSION,
            "timestamp": timestamp,
            "session": id,
            "model": model,
            "source": "session",
            "step": step,
            "mode": "UNKNOWN",
            "messages": crate::compaction::without_markers(&messages[..index]),
            "tools": [],
            "completion": completion,
        }))
    })
}

/// Rebuild traces for every saved session under `sessions_root`, skipping any
/// whose id already has a live trace — a live capture is strictly better, so it
/// is never replaced by a reconstruction.
pub fn pull_sessions(
    sessions_root: &Path,
    destination: &Path,
    already: &std::collections::HashSet<String>,
) -> Result<Vec<PullEntry>> {
    if !sessions_root.exists() {
        return Ok(Vec::new());
    }
    std::fs::create_dir_all(destination).with_context(|| format!("could not create {}", destination.display()))?;

    let mut pulled = Vec::new();
    // Sessions live one directory deep, keyed by workspace.
    let mut stack = vec![sessions_root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let Ok(contents) = std::fs::read(&path) else {
                continue;
            };
            let Ok(session) = serde_json::from_slice::<Value>(&contents) else {
                continue;
            };
            let Some(id) = session["id"].as_str() else {
                continue;
            };
            let name = format!("{id}.jsonl");
            if already.contains(&name) {
                continue;
            }
            pulled.push(place(destination, name, |each| {
                records_from_session(&session).try_for_each(|record| each(&serde_json::to_vec(&record)?))
            })?);
        }
    }
    pulled.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(pulled)
}

/// What a `pull` did to one trace file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pulled {
    Copied,
    /// The destination already held an identical file.
    Unchanged,
    /// Refreshed a destination that differed — traces only ever grow, so the
    /// source is the fuller version.
    Updated,
    /// A session that recorded nothing; not useful as training data.
    Empty,
}

/// One trace considered by a `pull`.
#[derive(Debug, Clone)]
pub struct PullEntry {
    pub name: String,
    pub records: usize,
    pub bytes: u64,
    pub outcome: Pulled,
}

/// Put the trace that `records` hands over, one record at a time, at
/// `directory/name`, and say what that took. It is compared with what is there
/// as it arrives and written from the first difference on, so a trace of any
/// size is never held in memory. One that records nothing is not written: it is
/// not useful as training data.
fn place(
    directory: &Path,
    name: String,
    records: impl FnOnce(&mut dyn FnMut(&[u8]) -> Result<()>) -> Result<()>,
) -> Result<PullEntry> {
    let into = directory.join(&name);
    let existed = into.exists();
    let mut file: Option<File> = None;
    let (mut count, mut bytes, mut changed) = (0, 0_u64, false);
    let mut add = |record: &[u8]| -> std::io::Result<()> {
        let file = match &mut file {
            Some(file) => file,
            None => file.insert(OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&into)?),
        };
        let line = [record, b"\n"].concat();
        if !changed {
            let mut there = vec![0_u8; line.len()];
            changed = file.read_exact(&mut there).is_err() || there != line;
            if changed {
                file.set_len(bytes)?;
                file.seek(SeekFrom::Start(bytes))?;
            }
        }
        if changed {
            file.write_all(&line)?;
        }
        count += 1;
        bytes += line.len() as u64;
        Ok(())
    };
    let could_not_write = || format!("could not write {}", into.display());
    records(&mut |record| add(record).with_context(could_not_write))?;
    if let Some(file) = &file
        && file.metadata().with_context(could_not_write)?.len() != bytes
    {
        file.set_len(bytes).with_context(could_not_write)?;
        changed = true;
    }
    let outcome = match (count, changed, existed) {
        (0, ..) => Pulled::Empty,
        (_, false, _) => Pulled::Unchanged,
        (_, true, true) => Pulled::Updated,
        (_, true, false) => Pulled::Copied,
    };
    Ok(PullEntry { name, records: count, bytes, outcome })
}

/// Copy every trace from `source` into `destination` with its records whole
/// (see [`whole_records`]), leaving the originals exactly where they are.
///
/// Copies rather than moves on purpose: the traces directory is the running
/// record of this machine's sessions, and a live session may be appending to a
/// file while this runs. Taking them away would break capture and lose the
/// history; taking a copy costs only disk.
///
/// A destination file that already matches is left alone, and one that differs
/// is refreshed — traces are append-only, so the source is a superset of an
/// earlier copy. Files recording nothing are skipped.
pub fn pull(source: &Path, destination: &Path) -> Result<Vec<PullEntry>> {
    if !source.exists() {
        return Ok(Vec::new());
    }
    let source = source.canonicalize().with_context(|| format!("could not resolve {}", source.display()))?;
    std::fs::create_dir_all(destination).with_context(|| format!("could not create {}", destination.display()))?;
    let target = destination.canonicalize().with_context(|| format!("could not resolve {}", destination.display()))?;
    if target == source {
        anyhow::bail!("that is where the traces already live ({}) — run this somewhere else", source.display());
    }

    let mut pulled = Vec::new();
    for entry in std::fs::read_dir(&source).with_context(|| format!("could not read {}", source.display()))? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) != Some("jsonl") {
            continue;
        }
        let Some(name) = path.file_name().and_then(|value| value.to_str()) else {
            continue;
        };
        // A file that vanished or is unreadable is passed over rather than
        // aborting a pull that has already copied others.
        let Ok(trace) = File::open(&path) else {
            continue;
        };
        pulled.push(place(&target, name.to_owned(), |each| whole_records(BufReader::new(trace), each))?);
    }
    pulled.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(pulled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolCall;
    use tempfile::tempdir;

    fn call(name: &str, arguments: &str) -> ToolCall {
        ToolCall { id: "call_1".into(), name: name.into(), arguments: arguments.into() }
    }

    fn write_one(writer: &TraceWriter, content: &str) {
        let messages =
            [json!({"role":"system","content":"be careful"}), json!({"role":"user","content":"fix the parser"})];
        let tools = [json!({"type":"function","function":{"name":"read_file"}})];
        let calls = [call("read_file", r#"{"path":"src/parser.rs"}"#)];
        writer
            .record(Sample {
                session: "session-1",
                model: "test-model",
                mode: "BUILD",
                messages: &messages,
                tools: &tools,
                content,
                reasoning: "let me check the file first",
                tool_calls: &calls,
                cancelled: false,
            })
            .unwrap();
    }

    /// A saved transcript becomes one sample per assistant message: everything
    /// before it is the prompt, it is the continuation.
    #[test]
    fn a_session_rebuilds_into_one_record_per_model_call() {
        let session = json!({
            "id": "abc",
            "model": "test-model",
            "updated_at": "2026-07-31T00:00:00Z",
            "messages": [
                {"role":"system","content":"be careful"},
                {"role":"user","content":"read it"},
                {"role":"assistant","content":null,"tool_calls":[
                    {"id":"c1","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"a.rs\"}"}}
                ]},
                {"role":"tool","tool_call_id":"c1","name":"read_file","content":"fn main() {}"},
                {"role":"assistant","content":"It is a main function."}
            ]
        });
        let records: Vec<Value> = records_from_session(&session).collect();
        assert_eq!(records.len(), 2);

        // First sample: prompt is everything before the call.
        assert_eq!(records[0]["step"], 1);
        assert_eq!(records[0]["source"], "session");
        assert_eq!(records[0]["messages"].as_array().unwrap().len(), 2);
        assert_eq!(records[0]["completion"]["tool_calls"][0]["name"], "read_file");

        // Second: the tool result is now part of the prompt.
        assert_eq!(records[1]["messages"].as_array().unwrap().len(), 4);
        assert_eq!(records[1]["completion"]["content"], "It is a main function.");
        // Honest about what a reconstruction cannot know.
        assert_eq!(records[1]["mode"], "UNKNOWN");
        assert!(records[1]["completion"].get("reasoning").is_none());
    }

    #[test]
    fn an_assistant_message_with_nothing_in_it_is_not_a_sample() {
        let session = json!({
            "id": "abc",
            "model": "m",
            "messages": [
                {"role":"user","content":"hi"},
                {"role":"assistant","content":""},
                {"role":"assistant","content":"real answer"}
            ]
        });
        assert_eq!(records_from_session(&session).count(), 1);
    }

    /// A rebuilt prompt is the history as the model saw it, which never held
    /// the marker compaction leaves for the transcript.
    #[test]
    fn a_rebuilt_prompt_leaves_out_the_compaction_marker() {
        let session = json!({
            "id": "abc",
            "model": "m",
            "messages": [
                {"role":"system","content":"be careful"},
                {"role":"user","content":"read it"},
                {"role":"system","content":"","compacted":{"messages":12,"tokens":9000,"summarised":true}},
                {"role":"user","content":"and now?"},
                {"role":"assistant","content":"Done."}
            ]
        });
        let records: Vec<Value> = records_from_session(&session).collect();
        let prompt = records[0]["messages"].as_array().unwrap();
        assert_eq!(prompt.len(), 3);
        assert!(prompt.iter().all(|message| message.get("compacted").is_none()));
    }

    /// A live capture carries reasoning and the tool list; a reconstruction
    /// cannot. Where both exist for a session, the live one must win.
    #[test]
    fn a_live_trace_is_never_replaced_by_a_reconstruction() {
        let home = tempdir().unwrap();
        let sessions = home.path().join("sessions/workspace-1");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            sessions.join("kept.json"),
            serde_json::to_vec(&json!({
                "id": "session-1",
                "model": "m",
                "messages": [
                    {"role":"user","content":"hi"},
                    {"role":"assistant","content":"rebuilt"}
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let out = tempdir().unwrap();
        let traces = home.path().join("traces");
        let writer = TraceWriter::open(&traces, "session-1").unwrap();
        write_one(&writer, "live");
        let live = pull(&traces, out.path()).unwrap();
        let captured: std::collections::HashSet<String> = live.iter().map(|entry| entry.name.clone()).collect();

        let rebuilt = pull_sessions(&home.path().join("sessions"), out.path(), &captured).unwrap();
        assert!(rebuilt.is_empty(), "the session already had a live trace: {rebuilt:?}");
        let kept = std::fs::read_to_string(out.path().join("session-1.jsonl")).unwrap();
        assert!(kept.contains("\"source\":\"live\""));
    }

    #[test]
    fn sessions_without_a_trace_are_rebuilt() {
        let home = tempdir().unwrap();
        let sessions = home.path().join("sessions/workspace-1");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            sessions.join("old.json"),
            serde_json::to_vec(&json!({
                "id": "older",
                "model": "m",
                "messages": [
                    {"role":"user","content":"hi"},
                    {"role":"assistant","content":"an answer"}
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        let out = tempdir().unwrap();
        let rebuilt = pull_sessions(&home.path().join("sessions"), out.path(), &Default::default()).unwrap();
        assert_eq!(rebuilt.len(), 1);
        assert_eq!(rebuilt[0].records, 1);
        let body = std::fs::read_to_string(out.path().join("older.jsonl")).unwrap();
        assert!(body.contains("\"source\":\"session\""));
        // Originals untouched, exactly as for a plain pull.
        assert!(sessions.join("old.json").exists());
    }

    /// The originals are the machine's running record and a live session may be
    /// appending to one. Pulling must never take them away.
    #[test]
    fn pull_copies_and_leaves_the_originals_in_place() {
        let home = tempdir().unwrap();
        let out = tempdir().unwrap();
        let writer = TraceWriter::open(home.path(), "session-1").unwrap();
        write_one(&writer, "first");
        let original = writer.path();

        let pulled = pull(home.path(), out.path()).unwrap();
        assert_eq!(pulled.len(), 1);
        assert_eq!(pulled[0].outcome, Pulled::Copied);
        assert_eq!(pulled[0].records, 1);

        assert!(original.exists(), "the source must survive a pull");
        let copy = out.path().join("session-1.jsonl");
        assert!(copy.exists());
        assert_eq!(std::fs::read(&original).unwrap(), std::fs::read(&copy).unwrap());
    }

    /// Pulling twice is not an error and does not rewrite what already matches;
    /// a source that has grown since refreshes the copy.
    #[test]
    fn pulling_again_is_idempotent_until_the_source_grows() {
        let home = tempdir().unwrap();
        let out = tempdir().unwrap();
        let writer = TraceWriter::open(home.path(), "session-1").unwrap();
        write_one(&writer, "first");
        pull(home.path(), out.path()).unwrap();

        let again = pull(home.path(), out.path()).unwrap();
        assert_eq!(again[0].outcome, Pulled::Unchanged);

        write_one(&writer, "second");
        let grown = pull(home.path(), out.path()).unwrap();
        assert_eq!(grown[0].outcome, Pulled::Updated);
        assert_eq!(grown[0].records, 2);
        let copy = std::fs::read_to_string(out.path().join("session-1.jsonl")).unwrap();
        assert_eq!(copy.lines().filter(|l| !l.trim().is_empty()).count(), 2);
    }

    #[test]
    fn pull_skips_empty_traces_and_other_files() {
        let home = tempdir().unwrap();
        let out = tempdir().unwrap();
        // A session that recorded nothing, and a file that is not a trace.
        std::fs::write(home.path().join("empty.jsonl"), "").unwrap();
        std::fs::write(home.path().join("notes.txt"), "ignore me").unwrap();
        let writer = TraceWriter::open(home.path(), "real").unwrap();
        write_one(&writer, "content");

        let pulled = pull(home.path(), out.path()).unwrap();
        let names: Vec<&str> = pulled.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, vec!["empty.jsonl", "real.jsonl"]);
        assert_eq!(pulled[0].outcome, Pulled::Empty);
        assert!(!out.path().join("empty.jsonl").exists(), "an empty trace is not training data");
        assert!(!out.path().join("notes.txt").exists());
        assert!(out.path().join("real.jsonl").exists());
    }

    /// Pulling into the traces directory itself would be a self-copy; refuse
    /// rather than do something surprising.
    #[test]
    fn pulling_into_the_source_is_refused() {
        let home = tempdir().unwrap();
        let writer = TraceWriter::open(home.path(), "session-1").unwrap();
        write_one(&writer, "first");
        assert!(pull(home.path(), home.path()).is_err());
    }

    #[test]
    fn pulling_with_nothing_recorded_is_not_an_error() {
        let home = tempdir().unwrap();
        let out = tempdir().unwrap();
        assert!(pull(&home.path().join("missing"), out.path()).unwrap().is_empty());
    }

    #[test]
    fn a_record_keeps_the_whole_prompt_and_the_reasoning() {
        let dir = tempdir().unwrap();
        let writer = TraceWriter::open(dir.path(), "session-1").unwrap();
        write_one(&writer, "reading it now");

        let text = std::fs::read_to_string(writer.path()).unwrap();
        let record: Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!(record["version"], TRACE_VERSION);
        assert_eq!(record["source"], "live", "a live capture must say so, to be told apart from a reconstruction");
        assert_eq!(record["step"], 1);
        assert_eq!(record["mode"], "BUILD");
        // The system message is the point: without it a sample cannot teach the
        // model what it was actually asked to do.
        assert_eq!(record["messages"][0]["role"], "system");
        assert_eq!(record["messages"][0]["content"], "be careful");
        assert_eq!(record["tools"][0], "read_file");
        assert_eq!(record["completion"]["reasoning"], "let me check the file first");
        assert_eq!(record["completion"]["tool_calls"][0]["name"], "read_file");
        assert_eq!(
            record["completion"]["tool_calls"][0]["arguments"], r#"{"path":"src/parser.rs"}"#,
            "arguments must survive as the model emitted them"
        );
    }

    #[test]
    fn one_line_per_model_call() {
        let dir = tempdir().unwrap();
        let writer = TraceWriter::open(dir.path(), "session-1").unwrap();
        write_one(&writer, "first");
        write_one(&writer, "second");
        let text = std::fs::read_to_string(writer.path()).unwrap();
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(lines.len(), 2);
        // Every line has to parse on its own — that is the whole contract of
        // JSONL, and a half-written record would break a training run.
        for (index, line) in lines.iter().enumerate() {
            let record: Value = serde_json::from_str(line).unwrap();
            assert_eq!(record["step"], index as u64 + 1);
        }
    }

    /// Resuming a session appends to its trace rather than restarting the
    /// numbering, so steps stay unique across the whole episode.
    #[test]
    fn reopening_continues_the_numbering() {
        let dir = tempdir().unwrap();
        let writer = TraceWriter::open(dir.path(), "session-1").unwrap();
        write_one(&writer, "first");
        drop(writer);

        let resumed = TraceWriter::open(dir.path(), "session-1").unwrap();
        assert_eq!(resumed.steps(), 1);
        write_one(&resumed, "second");
        let text = std::fs::read_to_string(resumed.path()).unwrap();
        let steps: Vec<u64> = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|line| serde_json::from_str::<Value>(line).unwrap()["step"].as_u64().unwrap())
            .collect();
        assert_eq!(steps, vec![1, 2]);
    }

    fn write_messages(writer: &TraceWriter, messages: &[Value]) {
        writer
            .record(Sample {
                session: "session-1",
                model: "test-model",
                mode: "BUILD",
                messages,
                tools: &[],
                content: "done",
                reasoning: "",
                tool_calls: &[],
                cancelled: false,
            })
            .unwrap();
    }

    fn message(role: &str, number: usize, size: usize) -> Value {
        json!({"role": role, "content": format!("{number} {}", "x".repeat(size))})
    }

    fn read_whole(trace: &[u8]) -> Vec<Value> {
        let mut records = Vec::new();
        whole_records(trace, |record| {
            records.push(serde_json::from_slice(record)?);
            Ok(())
        })
        .unwrap();
        records
    }

    /// Every request used to be saved whole, so a long session's trace grew
    /// with the square of its length.
    #[test]
    fn a_long_conversation_is_saved_small_and_read_back_whole() {
        let dir = tempdir().unwrap();
        let mut writer = TraceWriter::open(dir.path(), "session-1").unwrap();
        let mut messages = vec![message("system", 0, 2_000)];
        let mut sent = Vec::new();
        for step in 1..=300 {
            messages.push(message("assistant", step, 100));
            messages.push(message("tool", step, 2_000));
            // An older tool result is shortened where it stands...
            if let Some(old) = messages.len().checked_sub(21).filter(|&old| messages[old]["role"] == "tool") {
                messages[old]["content"] = json!(format!("{step} shortened"));
            }
            // ...the conversation is compacted, and the session is resumed.
            if step == 200 {
                messages.splice(1..351, [message("system", step, 500)]);
            }
            if step == 250 {
                writer = TraceWriter::open(dir.path(), "session-1").unwrap();
            }
            write_messages(&writer, &messages);
            sent.push(messages.clone());
        }

        let saved = std::fs::read(writer.path()).unwrap();
        let whole: usize = sent.iter().map(|messages| serde_json::to_vec(messages).unwrap().len()).sum();
        assert!(saved.len() * 5 < whole, "{} bytes saved for {whole} bytes of requests", saved.len());
        let records = read_whole(&saved);
        assert_eq!(records.len(), sent.len());
        for (index, (record, messages)) in records.iter().zip(&sent).enumerate() {
            assert_eq!(record["step"], index as u64 + 1);
            assert_eq!(record["messages"].as_array(), Some(messages), "step {}", index + 1);
            assert!(record.get("messages_delta").is_none());
            assert_eq!(record["completion"]["content"], "done");
        }

        // A pull is what goes into training, so it is whole on disk as well.
        let out = tempdir().unwrap();
        assert_eq!(pull(dir.path(), out.path()).unwrap()[0].records, sent.len());
        let copy = std::fs::read(out.path().join("session-1.jsonl")).unwrap();
        assert_eq!(copy.split(|&byte| byte == b'\n').filter(|line| !line.is_empty()).count(), sent.len());
        assert!(!String::from_utf8(copy).unwrap().contains("messages_delta"));
        assert_eq!(pull(dir.path(), out.path()).unwrap()[0].outcome, Pulled::Unchanged);
    }

    /// A delta only ever builds on the line before it, so a second process
    /// writing to the same trace cannot make it mean something else.
    #[test]
    fn a_record_after_another_writers_is_whole() {
        let dir = tempdir().unwrap();
        let (one, two) =
            (TraceWriter::open(dir.path(), "session-1").unwrap(), TraceWriter::open(dir.path(), "session-1").unwrap());
        let messages = [message("system", 0, 1_000), message("user", 1, 10)];
        for writer in [&one, &two, &one, &one] {
            write_messages(writer, &messages);
        }
        let saved = std::fs::read_to_string(one.path()).unwrap();
        let whole: Vec<bool> = saved.lines().map(|line| line.contains("\"messages\":")).collect();
        assert_eq!(whole, [true, true, true, false]);
        assert!(read_whole(saved.as_bytes()).iter().all(|record| record["messages"] == json!(messages)));
    }

    #[test]
    fn a_delta_cut_off_from_its_record_is_left_out_and_older_lines_are_kept() {
        let dir = tempdir().unwrap();
        let writer = TraceWriter::open(dir.path(), "session-1").unwrap();
        let messages = [message("system", 0, 1_000), message("user", 1, 10)];
        for _ in 0..3 {
            write_messages(&writer, &messages);
        }
        let saved = std::fs::read_to_string(writer.path()).unwrap();
        let (whole, deltas) = saved.split_once('\n').unwrap();
        assert_eq!(read_whole(deltas.as_bytes()).len(), 0);
        assert_eq!(read_whole(format!("{deltas}{whole}\n").as_bytes()).len(), 1);

        let older = "{\"version\":2,\"step\":1,\"messages\":[]}\n{\"version\":2,\"st\n";
        let mut kept = String::new();
        whole_records(format!("{older}\n{whole}\n").as_bytes(), |record| {
            kept.push_str(std::str::from_utf8(record)?);
            kept.push('\n');
            Ok(())
        })
        .unwrap();
        assert_eq!(kept, format!("{older}{whole}\n"));
    }

    /// A copy from somewhere else is made to match, whichever way it differs.
    #[test]
    fn a_pulled_copy_that_differs_is_made_to_match() {
        let (home, out) = (tempdir().unwrap(), tempdir().unwrap());
        let writer = TraceWriter::open(home.path(), "session-1").unwrap();
        write_one(&writer, "first");
        let original = std::fs::read_to_string(writer.path()).unwrap();
        let copy = out.path().join("session-1.jsonl");
        for other in [format!("{original}more\n"), "different\n".repeat(200), String::new()] {
            std::fs::write(&copy, other).unwrap();
            assert_eq!(pull(home.path(), out.path()).unwrap()[0].outcome, Pulled::Updated);
            assert_eq!(std::fs::read_to_string(&copy).unwrap(), original);
        }
    }

    /// Counts what is read from a trace.
    struct Counted<T> {
        trace: T,
        read: usize,
    }

    impl<T: Read> Read for Counted<T> {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let read = self.trace.read(buffer)?;
            self.read += read;
            Ok(read)
        }
    }

    impl<T: Seek> Seek for Counted<T> {
        fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
            self.trace.seek(to)
        }
    }

    /// Continuing a trace used to read all of it into memory, which for a long
    /// session was gigabytes: the first message after a resume could take the
    /// whole computer down.
    #[test]
    fn a_long_trace_is_continued_from_its_last_record() {
        let record = |step: u64| {
            let messages = [json!({"role": "user", "content": "x".repeat(100_000)})];
            format!("{}\n", json!({"messages": messages, "step": step}))
        };
        let long: String = (1..=80).map(record).collect();
        let mut trace = Counted { trace: std::io::Cursor::new(&long), read: 0 };
        assert_eq!(last_step(&mut trace).unwrap(), 80);
        assert!(trace.read < 500_000, "read {} of {} bytes", trace.read, long.len());

        // Cut short by a crash, padded with blank lines, or empty.
        let last = |text: &str| last_step(&mut std::io::Cursor::new(text)).unwrap();
        assert_eq!(last(&format!("{}{}", record(7), &record(8)[..60_000])), 7);
        assert_eq!(last(&format!("{}\n\n", record(7))), 7);
        assert_eq!(last(record(7).trim_end()), 7);
        assert_eq!(last("not a trace\n"), 0);
        assert_eq!(last(""), 0);
    }

    /// Empty optional fields are omitted so a plain text turn does not carry
    /// three empty keys, and `cancelled` marks a truncated sample.
    #[test]
    fn empty_fields_are_omitted_and_cancellation_is_marked() {
        let dir = tempdir().unwrap();
        let writer = TraceWriter::open(dir.path(), "session-1").unwrap();
        let messages = [json!({"role":"user","content":"hi"})];
        writer
            .record(Sample {
                session: "session-1",
                model: "test-model",
                mode: "PLAN",
                messages: &messages,
                tools: &[],
                content: "hello",
                reasoning: "",
                tool_calls: &[],
                cancelled: true,
            })
            .unwrap();
        let text = std::fs::read_to_string(writer.path()).unwrap();
        let record: Value = serde_json::from_str(text.trim()).unwrap();
        assert!(record["completion"].get("reasoning").is_none());
        assert!(record["completion"].get("tool_calls").is_none());
        assert_eq!(record["completion"]["cancelled"], true);
        assert_eq!(record["completion"]["content"], "hello");
    }
}
