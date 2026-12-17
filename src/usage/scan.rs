//! The scan: Claude Code transcripts, Codex rollouts and Antigravity
//! conversations to token totals per local day, harness, account, model and
//! project.
//!
//! Only bytes appended since the last scan are read, and only whole lines: a
//! half-written tail is read again next time. Rows are found by byte markers
//! and their fields read in place (`bytes.rs`); a row the fast path cannot
//! vouch for is parsed whole. Several threads read a log each (`THREADS` in
//! `mod.rs` says how many and why), and their rows are counted in log order,
//! so which copy of a repeated message counts does not depend on which thread
//! finished first.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, mpsc};
use std::time::Instant;

use memchr::{memchr, memmem, memrchr};
use serde::Serialize;

use super::Day;
use super::accounts::{Book, CODEX_UNASSIGNED, codex_account};
use super::antigravity;
use super::bytes::{
    find, hash, iso_ms_at, object_at, object_end, rfind, starts_with_at, string_at, string_end,
    text, top_level_fields, uint_at,
};
use super::repos::repo_of;
use super::tally::{FileEntry, Key, Listing, ScanState, Seen, Tally, Totals};
use crate::account::Harness;

/// Where to look: each Claude config dir's `projects` (one per real
/// directory, since hats' accounts link theirs to one place) and each Codex
/// home.
#[derive(Default)]
pub struct Roots {
    /// Config dir as the switch logs name it, and its `projects` directory.
    pub claude: Vec<(String, PathBuf)>,
    pub codex: Vec<PathBuf>,
    /// Antigravity's directory and the conversations in it.
    pub antigravity: Vec<(String, PathBuf)>,
}

pub struct Input<'a> {
    pub roots: &'a Roots,
    pub book: &'a Book,
    /// Where the project walk stops.
    pub home: &'a Path,
    /// The calendar day of a Unix millisecond: local time, or a fixed zone in
    /// tests.
    pub day_of: fn(i64) -> Day,
    /// Bytes per read; a longer line is skipped through and read back only
    /// when it holds a row.
    pub chunk: usize,
    pub threads: usize,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Stats {
    /// Logs found.
    pub files: usize,
    /// Logs read because they grew.
    pub read: usize,
    pub bytes: u64,
    /// Requests counted.
    pub rows: u64,
    /// Repeats of a request already counted.
    pub duplicates: u64,
    /// Rows parsed whole because the fast path could not vouch for them.
    pub fallback: u64,
    /// Rows that did not parse.
    pub skipped: u64,
    /// Antigravity conversations `sqlite3` could not read; the next scan
    /// tries again.
    pub unreadable: u64,
    pub ms: u64,
}

impl Stats {
    /// What to say about the conversations that could not be read.
    pub fn unreadable_note(&self) -> Option<String> {
        (self.unreadable > 0).then(|| {
            format!(
                "{} Antigravity conversations could not be read: hats reads them with `sqlite3`.",
                self.unreadable
            )
        })
    }
}

struct Job {
    path: PathBuf,
    key: String,
    /// Bytes; for an Antigravity conversation, when it last changed.
    size: u64,
    harness: Harness,
    config_dir: String,
    session: Option<String>,
}

/// One request: its key (0 for none), local day, UTC day, context and
/// input, output, cache write 5 min, cache write 1 h, cache read, reasoning.
struct Row {
    key: u64,
    day: Day,
    utc_day: u16,
    ctx: u32,
    tokens: [u64; 6],
}

/// Account, model and project shared by a log's rows.
#[derive(PartialEq)]
struct Ctx {
    account: String,
    model: String,
    repo: String,
}

/// Projects found so far, shared by the reading threads: cwd to project key,
/// and project key to folder name.
struct Repos {
    cwds: HashMap<String, String>,
    labels: HashMap<String, String>,
}

struct Done {
    index: usize,
    harness: Harness,
    entry: Option<FileEntry>,
    bytes: u64,
    out: Out,
}

pub fn scan(tally: &mut Tally, input: &Input) -> Stats {
    let started = Instant::now();
    let mut stats = Stats::default();
    let jobs = queue(&mut tally.state, input, &mut stats);
    let repos = Mutex::new(Repos {
        cwds: std::mem::take(&mut tally.state.cwds),
        labels: std::mem::take(&mut tally.totals.repos),
    });
    let next = AtomicUsize::new(0);
    let threads = input.threads.clamp(1, jobs.len().max(1));
    let entries = &tally.state.files;
    let mut read = Vec::new();
    std::thread::scope(|s| {
        let (tx, rx) = mpsc::channel::<Done>();
        for _ in 0..threads {
            let tx = tx.clone();
            let (jobs, next, repos) = (&jobs, &next, &repos);
            s.spawn(move || {
                let mut reader = Reader::new(input, repos);
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(job) = jobs.get(index) else {
                        break;
                    };
                    let entry = entries.get(&job.key).cloned().unwrap_or_default();
                    if tx.send(reader.read(index, job, entry)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        // Counted in log order, whichever thread finishes first.
        let mut pending: Vec<Option<Done>> = (0..jobs.len()).map(|_| None).collect();
        let mut at = 0;
        for done in rx {
            let index = done.index;
            pending[index] = Some(done);
            while let Some(done) = pending.get_mut(at).and_then(Option::take) {
                count(&mut tally.totals, &mut tally.seen, &done, &mut stats);
                if done.harness == Harness::Antigravity && done.entry.is_none() {
                    stats.unreadable += 1;
                }
                if let Some(entry) = done.entry {
                    stats.read += 1;
                    read.push((at, entry));
                }
                at += 1;
            }
        }
    });
    for (at, entry) in read {
        tally.state.files.insert(jobs[at].key.clone(), entry);
    }
    let repos = repos.into_inner().expect("no thread panicked holding it");
    tally.state.cwds = repos.cwds;
    tally.totals.repos = repos.labels;
    stats.ms = started.elapsed().as_millis() as u64;
    stats
}

fn count(totals: &mut Totals, seen: &mut Seen, done: &Done, stats: &mut Stats) {
    let out = &done.out;
    stats.bytes += done.bytes;
    stats.duplicates += out.duplicates;
    stats.fallback += out.fallback;
    stats.skipped += out.skipped;
    let ids: Vec<(u32, u32, u32)> = out
        .ctxs
        .iter()
        .map(|c| {
            (
                totals.intern(&c.account),
                totals.intern(&c.model),
                totals.intern(&c.repo),
            )
        })
        .collect();
    for row in &out.rows {
        if row.key != 0 && !seen.add(row.key, row.utc_day) {
            stats.duplicates += 1;
            continue;
        }
        stats.rows += 1;
        let (account, model, repo) = ids[row.ctx as usize];
        let key = Key {
            day: row.day,
            harness: done.harness,
            account,
            model,
            repo,
        };
        totals.add(key, &row.tokens);
    }
}

/// The logs that grew since the last scan, in walk order, forgetting the
/// directories and logs that no longer exist.
fn queue(state: &mut ScanState, input: &Input, stats: &mut Stats) -> Vec<Job> {
    let mut live_dirs = HashSet::new();
    let mut live_files = HashSet::new();
    let mut jobs = Vec::new();
    let mut push = |state: &ScanState, job: Job| {
        stats.files += 1;
        if !live_files.insert(job.key.clone()) {
            return;
        }
        let Ok(size) = fs::metadata(&job.path).map(|m| m.len()) else {
            return;
        };
        if state
            .files
            .get(&job.key)
            .is_some_and(|e| e.s == size && e.o <= size)
        {
            return;
        }
        jobs.push(Job { size, ..job });
    };
    for (config_dir, projects) in &input.roots.claude {
        let mut logs = Vec::new();
        walk(state, &mut live_dirs, projects, &mut logs, |_| true);
        for path in logs {
            // <project>/<session>.jsonl, or <project>/<session>/subagents/agent-<id>.jsonl
            let rel = path.strip_prefix(projects).unwrap_or(&path);
            let parts: Vec<&std::ffi::OsStr> = rel.iter().collect();
            let session = match parts.as_slice() {
                [_, file] => Path::new(file).file_stem(),
                [_, session, ..] => Some(*session),
                _ => None,
            }
            .map(|s| s.to_string_lossy().into_owned());
            let key = path.to_string_lossy().into_owned();
            let job = Job {
                path,
                key,
                size: 0,
                harness: Harness::Claude,
                config_dir: config_dir.clone(),
                session,
            };
            push(state, job);
        }
    }
    for home in &input.roots.codex {
        for sub in ["sessions", "archived_sessions"] {
            let mut logs = Vec::new();
            walk(state, &mut live_dirs, &home.join(sub), &mut logs, |n| {
                n.starts_with("rollout-")
            });
            for path in logs {
                let id = path.file_stem().unwrap_or_default().to_string_lossy();
                let key = format!("codex:{id}");
                let job = Job {
                    path,
                    key,
                    size: 0,
                    harness: Harness::Codex,
                    config_dir: home.to_string_lossy().into_owned(),
                    session: None,
                };
                push(state, job);
            }
        }
    }
    for (config_dir, conversations) in &input.roots.antigravity {
        let mut dbs: Vec<PathBuf> = fs::read_dir(conversations)
            .map(|entries| entries.flatten().map(|e| e.path()).collect())
            .unwrap_or_default();
        dbs.retain(|p| p.extension().is_some_and(|e| e == "db"));
        dbs.sort();
        for path in dbs {
            let key = path.to_string_lossy().into_owned();
            stats.files += 1;
            live_files.insert(key.clone());
            let changed = changed_at(&path);
            if state.files.get(&key).is_some_and(|e| e.s == changed) {
                continue;
            }
            jobs.push(Job {
                path,
                key,
                size: changed,
                harness: Harness::Antigravity,
                config_dir: config_dir.clone(),
                session: None,
            });
        }
    }
    state.dirs.retain(|dir, _| live_dirs.contains(dir));
    state.files.retain(|key, _| live_files.contains(key));
    jobs
}

/// When a SQLite file last changed, in nanoseconds: what it gains goes to
/// its `-wal` file first.
fn changed_at(db: &Path) -> u64 {
    [db, &antigravity::wal(db)]
        .into_iter()
        .filter_map(|p| fs::metadata(p).ok())
        .filter(|m| m.len() > 0)
        .map(|m| (m.mtime() * 1_000_000_000 + m.mtime_nsec()) as u64)
        .max()
        .unwrap_or(0)
}

fn walk(
    state: &mut ScanState,
    live: &mut HashSet<String>,
    dir: &Path,
    out: &mut Vec<PathBuf>,
    keep: fn(&str) -> bool,
) {
    let Some(Listing(_, subdirs, logs)) = list(state, live, dir) else {
        return;
    };
    out.extend(logs.iter().filter(|n| keep(n)).map(|n| dir.join(n)));
    for sub in subdirs {
        walk(state, live, &dir.join(sub), out, keep);
    }
}

/// A directory's listing, reused while its mtime holds.
fn list(state: &mut ScanState, live: &mut HashSet<String>, dir: &Path) -> Option<Listing> {
    let key = dir.to_string_lossy().into_owned();
    let mtime = match fs::metadata(dir) {
        Ok(meta) => meta.mtime() * 1_000_000_000 + meta.mtime_nsec(),
        Err(_) => return None,
    };
    live.insert(key.clone());
    if let Some(cached) = state.dirs.get(&key).filter(|l| l.0 == mtime) {
        return Some(cached.clone());
    }
    let (mut subdirs, mut logs) = (Vec::new(), Vec::new());
    for entry in fs::read_dir(dir).ok()?.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if kind.is_dir() {
            if name != "tool-results" {
                subdirs.push(name);
            }
        } else if kind.is_file() && name.ends_with(".jsonl") {
            logs.push(name);
        }
    }
    let listing = Listing(mtime, subdirs, logs);
    state.dirs.insert(key, listing.clone());
    Some(listing)
}

const USAGE: &[u8] = br#""usage":{"#;
const T_ASSIST: &[u8] = br#""type":"assistant","uuid""#;
const ASSISTANT: &[u8] = br#""type":"assistant""#;
const MSG_MODEL: &[u8] = br#""message":{"model":""#;
const ID_AFTER_MODEL: &[u8] = br#","id":""#;
const REQUEST_ID: &[u8] = br#","requestId":""#;
const TIMESTAMP: &[u8] = br#""timestamp":""#;
const CWD: &[u8] = br#""cwd":""#;
const USAGE_KEYS: [&[u8]; 6] = [
    b"input_tokens",
    b"output_tokens",
    b"cache_creation_input_tokens",
    b"cache_read_input_tokens",
    b"cache_creation",
    b"speed",
];
const TOKEN_COUNT: &[u8] = br#""token_count""#;
const TURN_CONTEXT: &[u8] = br#""type":"turn_context""#;
const SESSION_META: &[u8] = br#""type":"session_meta""#;
const MODEL: &[u8] = br#""model":""#;
const CREATOR: &[u8] = br#""creator_account_id":""#;

/// The byte strings rows are found and read by, with their searchers built
/// once.
struct Needles {
    claude: [memmem::Finder<'static>; 1],
    codex: [memmem::Finder<'static>; 3],
    t_assist: memmem::Finder<'static>,
    assistant: memmem::Finder<'static>,
    msg_model: memmem::Finder<'static>,
    timestamp: memmem::Finder<'static>,
    cwd: memmem::Finder<'static>,
    model: memmem::Finder<'static>,
    creator: memmem::Finder<'static>,
    usage: memmem::FinderRev<'static>,
    request_id: memmem::FinderRev<'static>,
}

static NEEDLES: LazyLock<Needles> = LazyLock::new(|| Needles {
    claude: [memmem::Finder::new(USAGE)],
    codex: [TOKEN_COUNT, TURN_CONTEXT, SESSION_META].map(memmem::Finder::new),
    t_assist: memmem::Finder::new(T_ASSIST),
    assistant: memmem::Finder::new(ASSISTANT),
    msg_model: memmem::Finder::new(MSG_MODEL),
    timestamp: memmem::Finder::new(TIMESTAMP),
    cwd: memmem::Finder::new(CWD),
    model: memmem::Finder::new(MODEL),
    creator: memmem::Finder::new(CREATOR),
    usage: memmem::FinderRev::new(USAGE),
    request_id: memmem::FinderRev::new(REQUEST_ID),
});

const CODEX_USAGE_KEYS: [&[u8]; 5] = [
    b"input_tokens",
    b"cached_input_tokens",
    b"output_tokens",
    b"reasoning_output_tokens",
    b"cache_write_input_tokens",
];

/// The tokens in the `usage` object spanning `[open, close]`.
fn usage_of(b: &[u8], (open, close): (usize, usize)) -> Message<'static> {
    let [input, output, write, read, cache_creation, speed] =
        top_level_fields(b, open, close, &USAGE_KEYS);
    let num = |at: Option<usize>| at.map_or(0, |at| uint_at(b, at));
    let write_1h = object_at(b, cache_creation).map_or(0, |(open, close)| {
        let [v] = top_level_fields(b, open, close, &[b"ephemeral_1h_input_tokens"]);
        num(v)
    });
    Message {
        key: 0,
        ms: 0,
        model: "",
        fast: string_at(b, speed) == Some(b"fast"),
        input: num(input),
        output: num(output),
        write: num(write),
        write_1h,
        read: num(read),
    }
}

/// A Claude request as read from its row.
struct Message<'b> {
    key: u64,
    ms: i64,
    model: &'b str,
    fast: bool,
    input: u64,
    output: u64,
    write: u64,
    write_1h: u64,
    read: u64,
}

struct Reader<'a> {
    input: &'a Input<'a>,
    repos: &'a Mutex<Repos>,
    buf: Vec<u8>,
    days: HashMap<i64, Day>,
    /// Keys of the log being read already in its rows: a response is
    /// written once per content block, and only its first row needs to
    /// reach the count.
    keys: HashSet<u64>,
}

impl<'a> Reader<'a> {
    fn new(input: &'a Input<'a>, repos: &'a Mutex<Repos>) -> Self {
        Self {
            input,
            repos,
            buf: vec![0; input.chunk],
            days: HashMap::new(),
            keys: HashSet::new(),
        }
    }

    /// The local day, looked up once per quarter hour: no zone offset is
    /// finer.
    fn day(&mut self, ms: i64) -> Day {
        let quarter = ms.div_euclid(900_000);
        let day_of = self.input.day_of;
        *self
            .days
            .entry(quarter)
            .or_insert_with(|| day_of(quarter * 900_000))
    }

    fn repo(&self, cwd: &str) -> String {
        let mut repos = self.repos.lock().expect("no thread panicked holding it");
        if let Some(key) = repos.cwds.get(cwd) {
            return key.clone();
        }
        let repo = repo_of(cwd, self.input.home);
        repos.cwds.insert(cwd.to_owned(), repo.key.clone());
        repos.labels.insert(repo.key.clone(), repo.label);
        repo.key
    }

    fn read(&mut self, index: usize, job: &Job, mut entry: FileEntry) -> Done {
        let mut out = Out::default();
        self.keys.clear();
        if job.harness == Harness::Antigravity {
            let entry = self.conversation(job, entry, &mut out);
            return Done {
                index,
                harness: job.harness,
                entry,
                bytes: 0,
                out,
            };
        }
        let Ok(file) = File::open(&job.path) else {
            return Done {
                index,
                harness: job.harness,
                entry: None,
                bytes: 0,
                out,
            };
        };
        if job.size < entry.o {
            // Rewritten: start over.
            entry.o = 0;
            entry.t = None;
        }
        let markers: &[memmem::Finder] = match job.harness {
            Harness::Claude => &NEEDLES.claude,
            Harness::Codex => &NEEDLES.codex,
            Harness::Antigravity => unreachable!("read above"),
        };
        let mut buf = std::mem::take(&mut self.buf);
        let (offset, bytes) =
            read_lines(
                &file,
                &mut buf,
                entry.o,
                job.size,
                markers,
                |line, m| match job.harness {
                    Harness::Claude => self.claude_row(line, m, job, &mut entry, &mut out),
                    Harness::Codex => self.codex_row(line, m, &mut entry, &mut out),
                    Harness::Antigravity => unreachable!("read above"),
                },
            );
        self.buf = buf;
        entry.o = offset;
        entry.s = job.size;
        Done {
            index,
            harness: job.harness,
            entry: Some(entry),
            bytes,
            out,
        }
    }

    /// An Antigravity conversation's responses since the last one counted;
    /// `None` when it could not be read.
    fn conversation(
        &mut self,
        job: &Job,
        mut entry: FileEntry,
        out: &mut Out,
    ) -> Option<FileEntry> {
        // From the last one counted, to see it is still there: going back in
        // a conversation may write others in its place. Those are read from
        // the start, and the keys keep the rest from counting twice.
        let from = entry.o.saturating_sub(1);
        let mut talk = antigravity::read(&job.path, from).ok()?;
        if entry.m.is_some() && talk.responses.first().map(|r| &r.id) != entry.m.as_ref() {
            talk = antigravity::read(&job.path, 0).ok()?;
            entry.o = 0;
        }
        if entry.r.is_none() {
            entry.r = talk.cwd.as_deref().map(|cwd| self.repo(cwd));
        }
        let repo = entry.r.as_deref().unwrap_or("?");
        for r in talk.responses.iter().filter(|r| r.idx >= entry.o) {
            let account = self.input.book.antigravity(&job.config_dir, r.ms);
            let ctx = out.ctx(account, &r.model, repo);
            out.rows.push(Row {
                key: hash(r.id.as_bytes(), b"antigravity"),
                day: self.day(r.ms),
                // Kept for good: conversations stay, and going back in an
                // old one reads all its responses again.
                utc_day: u16::MAX,
                ctx,
                tokens: r.tokens,
            });
        }
        if let Some(last) = talk.responses.last() {
            entry.o = last.idx + 1;
            entry.m = Some(last.id.clone());
        }
        entry.s = job.size;
        Some(entry)
    }

    fn claude_row(&mut self, b: &[u8], m: usize, job: &Job, entry: &mut FileEntry, out: &mut Out) {
        let le = b.len();
        let n = &*NEEDLES;
        let Some(t) = find(b, &n.t_assist, m, le) else {
            // Not the assistant row shape this knows. Tool results carry
            // `usage` too; only an assistant row is billed.
            if find(b, &n.assistant, 0, le).is_some() {
                self.claude_fallback(b, job, entry, out);
            }
            return;
        };
        let fast = || -> Option<(Message<'_>, Option<&[u8]>)> {
            let mi = find(b, &n.msg_model, 0, le).filter(|&mi| mi <= m)?;
            let u0 = rfind(b, &n.usage, 0, t)?;
            let open = u0 + USAGE.len() - 1;
            let close = object_end(b, open, t)?;
            let model_from = mi + MSG_MODEL.len();
            let model_to = string_end(b, model_from, m)?;
            if !starts_with_at(b, model_to + 1, ID_AFTER_MODEL) {
                return None;
            }
            let id_from = model_to + 1 + ID_AFTER_MODEL.len();
            let id_to = string_end(b, id_from, m)?;
            if !starts_with_at(b, id_from, b"msg_") {
                return None;
            }
            let ri = rfind(b, &n.request_id, close + 1, t)?;
            let req_from = ri + REQUEST_ID.len();
            let req_to = string_end(b, req_from, t)?;
            let ts = find(b, &n.timestamp, t, le)?;
            let ms = iso_ms_at(b, ts + TIMESTAMP.len())?;
            let model = std::str::from_utf8(&b[model_from..model_to]).ok()?;
            let cwd = find(b, &n.cwd, t, le).and_then(|c| {
                let from = c + CWD.len();
                string_end(b, from, le).map(|to| &b[from..to])
            });
            Some((
                Message {
                    key: hash(&b[id_from..id_to], &b[req_from..req_to]),
                    ms,
                    model,
                    ..usage_of(b, (open, close))
                },
                cwd,
            ))
        };
        match fast() {
            Some((msg, cwd)) => {
                if entry.r.is_none()
                    && let Some(cwd) = cwd
                {
                    entry.r = Some(self.repo(&text(cwd)));
                }
                self.claude_count(&msg, job, entry, out);
            }
            None => self.claude_fallback(b, job, entry, out),
        }
    }

    /// A row the fast path cannot vouch for, read by its structure, in any
    /// key order. Same result, slower.
    fn claude_fallback(&mut self, b: &[u8], job: &Job, entry: &mut FileEntry, out: &mut Out) {
        out.fallback += 1;
        let Some((open, close)) = object_at(b, memchr(b'{', b)) else {
            out.skipped += 1;
            return;
        };
        let [kind, cwd, req, ts, message] = top_level_fields(
            b,
            open,
            close,
            &[b"type", b"cwd", b"requestId", b"timestamp", b"message"],
        );
        if entry.r.is_none()
            && let Some(cwd) = string_at(b, cwd)
        {
            entry.r = Some(self.repo(&text(cwd)));
        }
        let Some((open, close)) = object_at(b, message) else {
            return;
        };
        let [id, model, usage] = top_level_fields(b, open, close, &[b"id", b"model", b"usage"]);
        let ms = string_at(b, ts).and_then(|t| iso_ms_at(t, 0));
        let (Some(usage), Some(ms)) = (object_at(b, usage), ms) else {
            return;
        };
        if string_at(b, kind) != Some(b"assistant") {
            return;
        }
        let (id, req) = (string_at(b, id), string_at(b, req));
        let msg = Message {
            key: match (id, req) {
                (Some(id), Some(req)) if !id.is_empty() && !req.is_empty() => hash(id, req),
                _ => 0,
            },
            ms,
            model: string_at(b, model)
                .and_then(|m| std::str::from_utf8(m).ok())
                .unwrap_or("unknown"),
            ..usage_of(b, usage)
        };
        self.claude_count(&msg, job, entry, out);
    }

    fn claude_count(&mut self, msg: &Message, job: &Job, entry: &FileEntry, out: &mut Out) {
        if msg.model == "<synthetic>" {
            return;
        }
        if msg.key != 0 && !self.keys.insert(msg.key) {
            out.duplicates += 1;
            return;
        }
        let model = if msg.model.starts_with("claude-haiku-5-5")
            && msg.input + msg.read + msg.write > 100_000
        {
            format!("{}+long", msg.model)
        } else if msg.fast {
            format!("{}+fast", msg.model)
        } else {
            msg.model.to_owned()
        };
        let account = self
            .input
            .book
            .claude(&job.config_dir, job.session.as_deref(), msg.ms);
        let repo = entry.r.as_deref().unwrap_or("?");
        let ctx = out.ctx(account, &model, repo);
        let day = self.day(msg.ms);
        out.rows.push(Row {
            key: msg.key,
            day,
            utc_day: utc_day(msg.ms),
            ctx,
            tokens: [
                msg.input,
                msg.output,
                msg.write.saturating_sub(msg.write_1h),
                msg.write_1h,
                msg.read,
                0,
            ],
        });
    }

    /// Per-session cumulative totals: a row adds the difference from the
    /// previous one.
    fn codex_row(&mut self, b: &[u8], m: usize, entry: &mut FileEntry, out: &mut Out) {
        let le = b.len();
        let n = &*NEEDLES;
        let string_after = |marker: &memmem::Finder, from: usize| {
            let at = find(b, marker, from, le)? + marker.needle().len();
            string_end(b, at, le).map(|end| text(&b[at..end]))
        };
        if starts_with_at(b, m, SESSION_META) {
            entry.a = Some(codex_account(string_after(&n.creator, 0).as_deref()));
            if let Some(cwd) = string_after(&n.cwd, 0) {
                entry.r = Some(self.repo(&cwd));
            }
            return;
        }
        if starts_with_at(b, m, TURN_CONTEXT) {
            if let Some(model) = string_after(&n.model, m) {
                entry.m = Some(model);
            }
            return;
        }
        let Some((open, close)) = object_at(b, memchr(b'{', b)) else {
            out.skipped += 1;
            return;
        };
        let [ts, payload] = top_level_fields(b, open, close, &[b"timestamp", b"payload"]);
        let Some((open, close)) = object_at(b, payload) else {
            return;
        };
        let [kind, info] = top_level_fields(b, open, close, &[b"type", b"info"]);
        if string_at(b, kind) != Some(b"token_count") {
            return;
        }
        let Some(ms) = string_at(b, ts).and_then(|t| iso_ms_at(t, 0)) else {
            return;
        };
        let Some((open, close)) = object_at(b, info) else {
            return;
        };
        let [total, last] =
            top_level_fields(b, open, close, &[b"total_token_usage", b"last_token_usage"]);
        let Some(total) = object_at(b, total) else {
            return;
        };
        let cols = |object: Option<(usize, usize)>| {
            object.map_or([0; 5], |(open, close)| {
                top_level_fields(b, open, close, &CODEX_USAGE_KEYS)
                    .map(|at| at.map_or(0, |at| uint_at(b, at)))
            })
        };
        let now = cols(Some(total));
        let prev = entry.t.unwrap_or_default();
        // A counter that went down was reset (a resumed or compacted
        // session): this row's own use.
        let d = if now.iter().zip(prev).any(|(n, p)| *n < p) {
            cols(object_at(b, last))
        } else {
            std::array::from_fn(|i| now[i] - prev[i])
        };
        entry.t = Some(now);
        if d.iter().all(|v| *v == 0) {
            return;
        }
        let account = entry.a.as_deref().unwrap_or(CODEX_UNASSIGNED);
        let model = entry.m.as_deref().unwrap_or("unknown");
        let repo = entry.r.as_deref().unwrap_or("?");
        let ctx = out.ctx(account, model, repo);
        let day = self.day(ms);
        // The same columns as Claude: input is the uncached part, cached
        // input is the cache read.
        out.rows.push(Row {
            key: 0,
            day,
            utc_day: utc_day(ms),
            ctx,
            tokens: [d[0].saturating_sub(d[1]), d[2], d[4], 0, d[1], d[3]],
        });
    }
}

#[derive(Default)]
struct Out {
    ctxs: Vec<Ctx>,
    rows: Vec<Row>,
    duplicates: u64,
    fallback: u64,
    skipped: u64,
}

impl Out {
    fn ctx(&mut self, account: &str, model: &str, repo: &str) -> u32 {
        let same = |c: &Ctx| c.account == account && c.model == model && c.repo == repo;
        if let Some(i) = self.ctxs.iter().rposition(same) {
            return i as u32;
        }
        self.ctxs.push(Ctx {
            account: account.to_owned(),
            model: model.to_owned(),
            repo: repo.to_owned(),
        });
        (self.ctxs.len() - 1) as u32
    }
}

fn utc_day(ms: i64) -> u16 {
    ms.div_euclid(86_400_000).clamp(0, i64::from(u16::MAX)) as u16
}

/// Reads `[from, size)` of `file` a buffer at a time and calls `handle` with
/// each whole line that holds a marker and where in it the first one starts.
/// Returns the offset after the last whole line, and the bytes read.
fn read_lines(
    file: &File,
    buf: &mut [u8],
    from: u64,
    size: u64,
    markers: &[memmem::Finder],
    mut handle: impl FnMut(&[u8], usize),
) -> (u64, u64) {
    let first = |b: &[u8]| markers.iter().filter_map(|f| f.find(b)).min();
    // Kept from a skipped long line so a marker across two reads is seen.
    let overlap = markers.iter().map(|f| f.needle().len()).max().unwrap_or(1) - 1;
    let mut pos = from;
    let mut have = 0usize;
    let mut bytes = 0u64;
    // A line longer than the buffer: where it starts and whether it holds a
    // marker.
    let mut long: Option<(u64, bool)> = None;
    while pos < size {
        let want = (buf.len() - have).min((size - pos) as usize);
        let n = match file.read_at(&mut buf[have..have + want], pos) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let base = pos - have as u64;
        pos += n as u64;
        have += n;
        bytes += n as u64;
        let mut start = 0;
        if let Some((line_start, marked)) = long {
            let nl = memchr(b'\n', &buf[..have]);
            let marked = marked || first(&buf[..nl.unwrap_or(have)]).is_some();
            let Some(nl) = nl else {
                let keep = overlap.min(have);
                buf.copy_within(have - keep..have, 0);
                have = keep;
                long = Some((line_start, marked));
                continue;
            };
            if marked {
                let mut line = vec![0; (base + nl as u64 - line_start) as usize];
                if file.read_exact_at(&mut line, line_start).is_ok()
                    && let Some(m) = first(&line)
                {
                    handle(&line, m);
                }
            }
            long = None;
            start = nl + 1;
        }
        let end = memrchr(b'\n', &buf[start..have]).map_or(start, |i| start + i + 1);
        let mut from = start;
        while from < end {
            let Some(m) = first(&buf[from..end]).map(|m| from + m) else {
                break;
            };
            let ls = memrchr(b'\n', &buf[from..m]).map_or(from, |i| from + i + 1);
            let le = m + memchr(b'\n', &buf[m..end]).expect("end follows a newline");
            handle(&buf[ls..le], m - ls);
            from = le + 1;
        }
        if have - end == buf.len() {
            // One line fills the buffer: skip through it, remembering whether
            // it held a marker.
            long = Some((base + end as u64, first(&buf[..have]).is_some()));
            let keep = overlap.min(have);
            buf.copy_within(have - keep..have, 0);
            have = keep;
        } else {
            buf.copy_within(end..have, 0);
            have -= end;
        }
    }
    let offset = match long {
        Some((line_start, _)) => line_start,
        None => pos - have as u64,
    };
    (offset, bytes)
}

#[cfg(test)]
#[path = "scan_tests.rs"]
mod tests;
