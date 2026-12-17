//! Antigravity (`agy`), Google's agent. It keeps one login for the whole
//! machine, so hats shows its account, limits and token use and has nothing
//! to switch.
//!
//! The limits come from `agy usage --json`, Antigravity's own command: hats
//! never reads its login. Who is signed in comes from the line Antigravity
//! logs when it starts.

use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use memchr::memmem;
use serde::Deserialize;

use crate::account::{Harness, Identity, Login, short_hash};
use crate::limits::{LimitWindow, open_private};
use crate::poll::parse_time;
use crate::process;
use crate::store::Store;

/// Antigravity answers in about 2 seconds (measured with 1.5.32).
const TIMEOUT: Duration = Duration::from_secs(15);
const LOG_PREFIX: &str = ".antigravity-";
/// `server_oauth.go:382] applyAuthResult: email=dana@example.com, authMethod=...`
const SIGNED_IN: &[u8] = b"applyAuthResult: email=";

/// What `agy usage` said.
#[derive(Debug)]
pub enum Answer {
    /// The limits and, when its log names it, the login they belong to.
    Limits(Vec<LimitWindow>, Option<Login>),
    SignedOut,
}

/// The login of the newest log that names one, or `None` before login.
pub fn login(dir: &Path) -> Option<Login> {
    // `cli-20261217_013906.log`: the newest has the greatest name.
    let mut logs: Vec<_> = fs::read_dir(dir.join("log"))
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "log"))
        .collect();
    logs.sort();
    logs.iter()
        .rev()
        .find_map(|log| login_in(&fs::read(log).ok()?))
}

/// The last login a log names. The id is a hash: the mail is only shown.
fn login_in(log: &[u8]) -> Option<Login> {
    let from = memmem::rfind(log, SIGNED_IN)? + SIGNED_IN.len();
    let len = log[from..]
        .iter()
        .position(|b| matches!(b, b',' | b' ' | b'\n'))?;
    let email = std::str::from_utf8(&log[from..from + len]).ok()?;
    email.contains('@').then(|| Login {
        id: short_hash(&format!("antigravity:{email}")),
        identity: Identity {
            email: Some(email.to_owned()),
            ..Identity::default()
        },
    })
}

/// Asks Antigravity for the limits; `None` when it is not installed.
pub fn usage(store: &Store) -> Option<Result<Answer, String>> {
    // Its own log, so a question a minute leaves nothing in Antigravity's
    // folder. It names the mail, so it goes away at once.
    remove_left_logs(&store.state);
    let log = store
        .state
        .join(format!("{LOG_PREFIX}{}.log", std::process::id()));
    // Made here to be private from the start.
    if let Err(e) = open_private(&log, true) {
        return Some(Err(format!("could not write {}: {e}", log.display())));
    }
    let child = Command::new(Harness::Antigravity.program())
        .arg("--log-file")
        .arg(&log)
        .args(["usage", "--json"])
        .current_dir(&store.home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(child) => child,
        Err(e) => {
            let _ = fs::remove_file(&log);
            return (e.kind() != std::io::ErrorKind::NotFound)
                .then(|| Err(format!("could not start agy: {e}")));
        }
    };
    let started = Instant::now();
    // The answer is under 3 KB: it fits in the pipe while this waits.
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if started.elapsed() > TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(format!("no answer from agy in {} s", TIMEOUT.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(e) => break Err(e.to_string()),
        }
    };
    let signed_in = fs::read(&log).ok().and_then(|l| login_in(&l));
    let _ = fs::remove_file(&log);
    Some(status.and_then(|status| {
        let (mut out, mut err) = (Vec::new(), String::new());
        if let Some(mut pipe) = child.stdout.take() {
            pipe.read_to_end(&mut out).map_err(|e| e.to_string())?;
        }
        if let Some(mut pipe) = child.stderr.take() {
            let _ = pipe.read_to_string(&mut err);
        }
        if status.success() {
            return Ok(Answer::Limits(windows(&out)?, signed_in));
        }
        if err.contains("sign in") {
            return Ok(Answer::SignedOut);
        }
        let why = err.lines().next().unwrap_or_default();
        Err(format!("agy usage failed ({status}): {why}"))
    }))
}

/// The logs of questions cut short (Ctrl+C while waiting).
fn remove_left_logs(state: &Path) {
    for file in fs::read_dir(state).into_iter().flatten().flatten() {
        let name = file.file_name();
        let pid = name.to_str().and_then(|n| {
            n.strip_prefix(LOG_PREFIX)?
                .strip_suffix(".log")?
                .parse()
                .ok()
        });
        if pid.is_some_and(|pid| !process::alive(pid)) {
            let _ = fs::remove_file(file.path());
        }
    }
}

#[derive(Deserialize)]
struct Output {
    command: CommandResult,
}

#[derive(Deserialize)]
struct CommandResult {
    data: Quota,
}

#[derive(Deserialize)]
struct Quota {
    groups: Vec<Group>,
}

/// Models that share limits: `Gemini Models`, `Claude and GPT models`.
#[derive(Deserialize)]
struct Group {
    name: String,
    #[serde(default)]
    buckets: Vec<Bucket>,
}

#[derive(Deserialize)]
struct Bucket {
    #[serde(default)]
    id: String,
    window: String,
    remaining_fraction: Option<f64>,
    /// Missing while nothing of the window is used.
    reset_time: Option<String>,
}

/// The Gemini limits as `five_hour` and `seven_day`; another group's as
/// `five_hour:<group>` and `seven_day:<group>`.
fn windows(answer: &[u8]) -> Result<Vec<LimitWindow>, String> {
    let output: Output =
        serde_json::from_slice(answer).map_err(|e| format!("agy usage said something new: {e}"))?;
    let mut windows = Vec::new();
    for group in output.command.data.groups {
        for b in group.buckets {
            let window = match b.window.as_str() {
                "5h" => "five_hour",
                "weekly" => "seven_day",
                _ => continue,
            };
            let resets_at = b.reset_time.as_deref().and_then(parse_time);
            let left = match (b.remaining_fraction, resets_at) {
                (Some(left), _) => left,
                // Go's JSON may leave out a zero: a window that will reset
                // and has nothing left.
                (None, Some(_)) => 0.0,
                (None, None) => continue,
            };
            windows.push(LimitWindow {
                name: if b.id.starts_with("gemini") {
                    window.to_owned()
                } else {
                    format!("{window}:{}", group_name(&group.name))
                },
                used_percent: ((1.0 - left) * 100.0).clamp(0.0, 100.0),
                resets_at: resets_at.unwrap_or(0),
            });
        }
    }
    if windows.is_empty() {
        return Err("agy usage listed no limits".to_owned());
    }
    Ok(windows)
}

/// `Claude and GPT` for `Claude and GPT models`.
fn group_name(name: &str) -> &str {
    name.strip_suffix(" models")
        .or_else(|| name.strip_suffix(" Models"))
        .unwrap_or(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_each_groups_limits_and_resets() {
        // Cut from a real answer of agy 1.5.32, 2026-12-17.
        let answer = br#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[
            {"name":"Gemini Models","buckets":[
              {"id":"gemini-weekly","window":"weekly","remaining_fraction":0.83,"reset_time":"2026-12-24T00:42:51Z"},
              {"id":"gemini-5h","window":"5h","reset_time":"2026-12-17T15:10:17Z"}]},
            {"name":"Claude and GPT models","buckets":[
              {"id":"3p-weekly","window":"weekly","remaining_fraction":1},
              {"id":"3p-5h","window":"5h","remaining_fraction":1}]}]}}}"#;
        let got: Vec<_> = windows(answer)
            .unwrap()
            .into_iter()
            .map(|w| (w.name, w.used_percent.round(), w.resets_at))
            .collect();
        assert_eq!(
            got,
            [
                ("seven_day".to_owned(), 17.0, 1_798_072_971),
                // Nothing left: the fraction is missing, the reset is not.
                ("five_hour".to_owned(), 100.0, 1_797_520_217),
                ("seven_day:Claude and GPT".to_owned(), 0.0, 0),
                ("five_hour:Claude and GPT".to_owned(), 0.0, 0),
            ]
        );
        assert!(windows(b"{}").is_err());
    }

    #[test]
    fn the_newest_log_that_names_a_login_says_who_it_is() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(login(tmp.path()), None);
        let log = tmp.path().join("log");
        fs::create_dir_all(&log).unwrap();
        let line = |mail: &str| format!("I1 applyAuthResult: email={mail}, authMethod=consumer\n");
        fs::write(log.join("cli-20260101_000000.log"), line("old@example.com")).unwrap();
        fs::write(log.join("cli-20260102_000000.log"), line("new@example.com")).unwrap();
        fs::write(log.join("cli-20260103_000000.log"), "not yet\n").unwrap();
        let login = login(tmp.path()).unwrap();
        assert_eq!(login.identity.email.as_deref(), Some("new@example.com"));
        assert_eq!(login.id, short_hash("antigravity:new@example.com"));
    }
}
