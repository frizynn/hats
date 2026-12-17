//! Each account's weekly use over time, so the estimate can say how
//! much the accounts spend together in a week. `limits.json` holds only the
//! last reading; this keeps every change of a `seven_day` window.
//!
//! `history.jsonl`, one line per change:
//!
//! ```json
//! {"at":1794442674,"account":"0123456789abcdef","label":"work","used":31.0,"resetsAt":1794862799}
//! ```
//!
//! Claude Code's accounts are in `history.jsonl` and Antigravity's in
//! `history-antigravity.jsonl`: each estimate adds up its own file.
//!
//! Lines older than `KEEP` are dropped once the file passes `TRIM_AT`.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::account::Harness;
use crate::limits::{LimitWindow, open_private, unix_secs};
use crate::store::Store;

pub const FILE_NAME: &str = "history.jsonl";
const ANTIGRAVITY_FILE: &str = "history-antigravity.jsonl";
/// Eight days: a full week back, plus the day before it for its baseline.
const KEEP: i64 = 8 * 86_400;
const TRIM_AT: u64 = 512 * 1024;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Sample {
    /// Unix seconds.
    pub at: i64,
    pub account: String,
    pub label: String,
    pub used: f64,
    #[serde(rename = "resetsAt")]
    pub resets_at: i64,
}

fn file_name(harness: Harness) -> &'static str {
    match harness {
        Harness::Antigravity => ANTIGRAVITY_FILE,
        _ => FILE_NAME,
    }
}

pub fn append(
    store: &Store,
    harness: Harness,
    id: &str,
    label: &str,
    weekly: &LimitWindow,
    now: SystemTime,
) -> io::Result<()> {
    let path = store.state.join(file_name(harness));
    let sample = Sample {
        at: unix_secs(now),
        account: id.to_owned(),
        label: label.to_owned(),
        used: weekly.used_percent,
        resets_at: weekly.resets_at,
    };
    let mut line = serde_json::to_vec(&sample).expect("plain struct always serializes");
    line.push(b'\n');
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&path)?
        .write_all(&line)?;
    if fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > TRIM_AT {
        let keep: Vec<u8> = read(store, harness, sample.at - KEEP)
            .iter()
            .flat_map(|s| {
                let mut l = serde_json::to_vec(s).expect("plain struct always serializes");
                l.push(b'\n');
                l
            })
            .collect();
        let tmp = path.with_extension("jsonl.tmp");
        open_private(&tmp, true)?.write_all(&keep)?;
        fs::rename(&tmp, &path)?;
    }
    Ok(())
}

/// The samples taken at `since` (Unix seconds) or later, oldest first.
pub fn read(store: &Store, harness: Harness, since: i64) -> Vec<Sample> {
    let Ok(text) = fs::read_to_string(store.state.join(file_name(harness))) else {
        return Vec::new();
    };
    let mut samples: Vec<Sample> = text
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .filter(|s: &Sample| s.at >= since)
        .collect();
    samples.sort_by_key(|s| s.at);
    samples
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn trimming_keeps_the_last_days_and_the_file_private() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store {
            home: dir.path().join("home"),
            data: dir.path().join("data"),
            state: dir.path().join("state"),
            config: dir.path().join("config.toml"),
        };
        store.ensure_state().unwrap();
        let path = store.state.join(FILE_NAME);
        let old = r#"{"at":1,"account":"a","label":"a","used":1.0,"resetsAt":2}"#;
        fs::write(&path, format!("{old}\n").repeat(10_000)).unwrap();
        let weekly = LimitWindow {
            name: "seven_day".to_owned(),
            used_percent: 5.0,
            resets_at: 3,
        };
        append(
            &store,
            Harness::Claude,
            "a",
            "a",
            &weekly,
            SystemTime::now(),
        )
        .unwrap();
        assert_eq!(read(&store, Harness::Claude, 0).len(), 1);
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
