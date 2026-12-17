//! Antigravity's conversations: one SQLite file each, with a protobuf per
//! response that holds its tokens. Read through the `sqlite3` program, so
//! hats does not carry a database for it.
//!
//! The fields, by number, as `agy` 1.5.32 names them in its own binary and as
//! measured on 1,551 responses (output is always thinking plus answer, and
//! input never includes what the cache held):
//!
//! ```text
//! gen_metadata.data    1 chat model, 2 step indices
//!   chat model         4 usage, 19 response model
//!     usage            2 input, 3 output, 4 cache write, 5 cache read,
//!                      7 message id, 9 thinking, 11 response id
//! steps.metadata       1 created at (1 seconds, 2 nanoseconds)
//! trajectory_metadata_blob.data   1 workspace (1 folder URI)
//! ```

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// One response, with the columns of `scan::Row`.
#[derive(Debug, PartialEq)]
pub struct Response {
    pub idx: u64,
    pub id: String,
    /// Unix milliseconds.
    pub ms: i64,
    pub model: String,
    pub tokens: [u64; 6],
}

#[derive(Debug, Default, PartialEq)]
pub struct Conversation {
    pub cwd: Option<String>,
    pub responses: Vec<Response>,
}

/// The responses of `db` from row `from` on. One in progress has no tokens
/// yet and is left out.
pub fn read(db: &Path, from: u64) -> Result<Conversation, String> {
    // One transaction: every response finds its steps though Antigravity is
    // writing. The times and the folder are at the start of their blobs.
    let sql = format!(
        "BEGIN;\
         SELECT 'w',0,hex(substr(data,1,4096)) FROM trajectory_metadata_blob;\
         SELECT 's',idx,hex(substr(metadata,1,32)) FROM steps;\
         SELECT 'g',idx,hex(data) FROM gen_metadata WHERE idx>={from} ORDER BY idx;\
         COMMIT;"
    );
    let mut child = Command::new("sqlite3")
        .args(["-readonly", "-batch", "-noheader", "-list"])
        .args(["-separator", "|", "-init", "/dev/null"])
        .args(["-cmd", ".timeout 2000"])
        .arg(uri(db))
        .arg(sql)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("could not start sqlite3: {e}"))?;
    let mut out = Conversation::default();
    let mut times: HashMap<u64, i64> = HashMap::new();
    let mut line = String::new();
    let mut lines = BufReader::new(child.stdout.take().expect("piped"));
    let read = loop {
        line.clear();
        match lines.read_line(&mut line) {
            Ok(0) => break Ok(()),
            Ok(_) => {}
            Err(e) => break Err(e.to_string()),
        }
        let mut parts = line.trim_end().splitn(3, '|');
        let (Some(kind), Some(Ok(idx)), Some(Some(data))) = (
            parts.next(),
            parts.next().map(str::parse::<u64>),
            parts.next().map(unhex),
        ) else {
            continue;
        };
        match kind {
            "w" => out.cwd = folder(&data),
            "s" => {
                if let Some(ms) = message(&data, 1).and_then(time) {
                    times.insert(idx, ms);
                }
            }
            _ => out.responses.extend(response(idx, &data, &times)),
        }
    };
    drop(lines);
    let status = child.wait().map_err(|e| e.to_string())?;
    read?;
    if !status.success() {
        return Err(format!("sqlite3 failed ({status})"));
    }
    Ok(out)
}

/// `db` as SQLite names files. Without a `-wal` file nobody has written
/// since it was last closed, and a read-only SQLite cannot open it as it is:
/// it would have to make one. `immutable` reads it without. With one, SQLite's
/// own readers' file (`-shm`) is shared with Antigravity, as it expects.
fn uri(db: &Path) -> OsString {
    let mut uri = OsString::from("file:");
    for b in db.as_os_str().as_bytes() {
        match b {
            b'%' | b'?' | b'#' => uri.push(format!("%{b:02x}")),
            _ => uri.push(OsStr::from_bytes(&[*b])),
        }
    }
    let written = fs::metadata(wal(db)).is_ok_and(|m| m.len() > 0);
    uri.push(if written { "?mode=ro" } else { "?immutable=1" });
    uri
}

/// Where SQLite writes first.
pub fn wal(db: &Path) -> PathBuf {
    let mut wal = db.as_os_str().to_owned();
    wal.push("-wal");
    wal.into()
}

fn response(idx: u64, data: &[u8], times: &HashMap<u64, i64>) -> Option<Response> {
    let chat = message(data, 1)?;
    let usage = message(chat, 4)?;
    let id = message(usage, 7).or_else(|| message(usage, 11))?;
    // Packed, or one number when there is a single step.
    let steps: Vec<u64> = fields(data)
        .filter(|(n, _)| *n == 2)
        .flat_map(|(_, v)| match v {
            Value::Number(n) => vec![n],
            Value::Bytes(mut b) => std::iter::from_fn(|| varint(&mut b)).collect(),
        })
        .collect();
    let ms = steps.iter().filter_map(|s| times.get(s)).min()?;
    let n = |field| number(usage, field);
    Some(Response {
        idx,
        id: String::from_utf8_lossy(id).into_owned(),
        ms: *ms,
        model: message(chat, 19).map_or_else(
            || "unknown".to_owned(),
            |m| String::from_utf8_lossy(m).into_owned(),
        ),
        tokens: [n(2), n(3), n(4), 0, n(5), n(9)],
    })
}

/// `/work/demo` for a workspace at `file:///work/demo`.
fn folder(data: &[u8]) -> Option<String> {
    let uri = std::str::from_utf8(message(message(data, 1)?, 1)?).ok()?;
    let mut rest = uri.strip_prefix("file://")?.bytes();
    let mut path = Vec::new();
    while let Some(b) = rest.next() {
        path.push(match b {
            b'%' => digit(rest.next()?)? << 4 | digit(rest.next()?)?,
            b => b,
        });
    }
    String::from_utf8(path).ok()
}

fn time(stamp: &[u8]) -> Option<i64> {
    let secs = i64::try_from(number(stamp, 1)).ok().filter(|s| *s > 0)?;
    Some(secs * 1000 + (number(stamp, 2) / 1_000_000) as i64)
}

// Just enough protobuf to walk to a field.

enum Value<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

/// The fields of a message, up to its end or the first byte that is not
/// protobuf (a blob cut short).
fn fields(mut b: &[u8]) -> impl Iterator<Item = (u64, Value<'_>)> {
    std::iter::from_fn(move || {
        loop {
            let tag = varint(&mut b)?;
            let skip = match tag & 7 {
                0 => return Some((tag >> 3, Value::Number(varint(&mut b)?))),
                1 => 8,
                2 => {
                    let len = usize::try_from(varint(&mut b)?).ok()?;
                    let (value, rest) = b.split_at_checked(len)?;
                    b = rest;
                    return Some((tag >> 3, Value::Bytes(value)));
                }
                5 => 4,
                _ => return None,
            };
            b = b.get(skip..)?;
        }
    })
}

fn message(b: &[u8], field: u64) -> Option<&[u8]> {
    fields(b).find_map(|(n, v)| match v {
        Value::Bytes(v) if n == field => Some(v),
        _ => None,
    })
}

/// A number, 0 when missing, as protobuf leaves out zeros.
fn number(b: &[u8], field: u64) -> u64 {
    fields(b)
        .find_map(|(n, v)| match v {
            Value::Number(v) if n == field => Some(v),
            _ => None,
        })
        .unwrap_or(0)
}

fn varint(b: &mut &[u8]) -> Option<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = b.split_first()?;
        *b = rest;
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}

fn digit(b: u8) -> Option<u8> {
    char::from(b).to_digit(16).map(|d| d as u8)
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    text.as_bytes()
        .chunks(2)
        .map(|pair| match pair {
            [a, b] => Some(digit(*a)? << 4 | digit(*b)?),
            _ => None,
        })
        .collect()
}
