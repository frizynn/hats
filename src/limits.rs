//! Last known plan limits per account, only from what the harnesses already
//! give: the `rate_limits` of Claude Code's status line input (kept in
//! `limits.json` by the status line wrapper) and the `rate_limits` of Codex's
//! `token_count` events in each account's rollouts.
//!
//! `limits.json`, version 1:
//!
//! ```json
//! {"v":1,"accounts":[{"harness":"claude","account":"0123456789abcdef","label":"work","observedAt":1767323045678,"windows":[{"name":"five_hour","usedPercent":23.5,"resetsAt":1767330000}]}]}
//! ```
//!
//! `limitedUntil` (Unix seconds), when present, says a turn of that account
//! ended with a rate limit error: it counts as full until then, or until its
//! status line reports other numbers.
//!
//! `loginRefusedAt` (Unix seconds), when present, says the provider refused
//! the account's login when its limits were last asked for (expired or
//! revoked): it has to sign in again. The next reading that works clears it.
//!
//! Besides `five_hour` and `seven_day`, a window named `seven_day_<model>`
//! (such as `seven_day_fable`) is a weekly limit of one model only. It is
//! shown but never switches accounts: other models still run there.
//!
//! `gifts`, when present, are the limit resets the provider gave the account
//! and when each must be used by (see `Gift`).
//!
//! Antigravity's are in `limits-antigravity.json`, in the same format: a hats
//! from before it would not read a file that names it. A window named
//! `five_hour:<models>` or `seven_day:<models>` (such as `seven_day:Claude and
//! GPT`) is the limit of those models, apart from the ones without a name.
//!
//! Every change of a `seven_day` window is also appended to `history.jsonl`
//! (see `history`), which the estimate reads.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::account::{Account, Harness, newest_rollout};
use crate::history;
use crate::store::Store;

pub const FILE_NAME: &str = "limits.json";
const ANTIGRAVITY_FILE: &str = "limits-antigravity.json";
const VERSION: u32 = 1;
/// While the limits stay the same, refresh `observedAt` at most this often:
/// readers learn the data is current without a write on every repaint.
const REFRESH: Duration = Duration::from_secs(60);
/// Gifts read longer ago than this may have been used since (polls run every
/// minute, but the provider often answers 429).
pub const GIFTS_FRESH: Duration = Duration::from_secs(5 * 60);
/// Codex writes a `token_count` event after every response; the newest one
/// sits near the end of the rollout.
const ROLLOUT_TAIL: u64 = 256 * 1024;
/// How long an account that hit its limit counts as full when the error does
/// not say until when: Claude Code's `StopFailure` input carries only the
/// error kind and its message. Past it, the 5-hour window has surely reset; a
/// spent weekly limit fails again and is learned again.
pub const LIMIT_HOLD: Duration = Duration::from_secs(5 * 3600);

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct LimitWindow {
    /// `five_hour` or `seven_day`.
    pub name: String,
    #[serde(rename = "usedPercent")]
    pub used_percent: f64,
    /// Unix seconds.
    #[serde(rename = "resetsAt")]
    pub resets_at: i64,
}

/// Limit resets the provider gave an account, such as `One full limit reset
/// (November 2026)`: it clears the limits named in `clears` when claimed in
/// Claude Code, until `ends_at`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Gift {
    /// The provider's id for it, which claiming it names.
    #[serde(default)]
    pub id: String,
    pub label: String,
    pub left: u32,
    pub total: u32,
    /// Unix seconds; 0 when the provider gives no end.
    #[serde(rename = "endsAt")]
    pub ends_at: i64,
    /// Windows it clears: `five_hour`, `seven_day`, `seven_day_overage_included`.
    pub clears: Vec<String>,
    /// Whether the provider would honor it now.
    #[serde(rename = "usableNow")]
    pub usable_now: bool,
    /// Use of each window it clears when last read, as the provider counts
    /// it; empty when the provider did not say.
    #[serde(
        default,
        rename = "percentUsed",
        skip_serializing_if = "HashMap::is_empty"
    )]
    pub percent_used: HashMap<String, f64>,
}

impl Gift {
    /// Whether it can still be claimed: some left and not past its end.
    pub fn live(&self, now: i64) -> bool {
        self.left > 0 && !self.id.is_empty() && (self.ends_at == 0 || self.ends_at > now)
    }

    /// Whether using it now would clear anything: some window it clears is
    /// in use, or the provider did not say. A Fable reset on an account that
    /// has not used Fable would be spent for nothing.
    pub fn clears_something(&self) -> bool {
        self.percent_used.is_empty()
            || self
                .clears
                .iter()
                .any(|c| self.percent_used.get(c).is_some_and(|p| *p > 0.0))
    }

    /// Whether it clears the weekly limit of every model.
    pub fn clears_weekly(&self) -> bool {
        self.clears.iter().any(|c| c == "seven_day")
    }
}

/// Whether `name` is the window of one model only, such as `seven_day_fable`.
pub fn is_scoped(name: &str) -> bool {
    name.starts_with("seven_day_")
}

/// The models of a window with a limit of their own: `Claude and GPT` for
/// `seven_day:Claude and GPT`.
pub fn group_of(name: &str) -> Option<&str> {
    name.split_once(':').map(|(_, group)| group)
}

/// The groups of models among `windows`, each once.
pub fn groups(windows: &[LimitWindow]) -> Vec<&str> {
    let mut groups: Vec<&str> = windows.iter().filter_map(|w| group_of(&w.name)).collect();
    groups.sort_unstable();
    groups.dedup();
    groups
}

fn file_name(harness: Harness) -> &'static str {
    match harness {
        Harness::Antigravity => ANTIGRAVITY_FILE,
        _ => FILE_NAME,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    /// Unix milliseconds.
    pub observed_at: u64,
    pub windows: Vec<LimitWindow>,
    /// Unix seconds until which a rate limit error counts the account as full.
    pub limited_until: Option<i64>,
    /// The plan the reading names (Codex only), such as `Pro`.
    pub plan: Option<String>,
    /// Unix seconds when the provider refused the login, until a reading works.
    pub login_refused_at: Option<i64>,
    pub gifts: Vec<Gift>,
    /// Unix milliseconds when the provider last listed `gifts`; 0 when never.
    /// The status line refreshes the windows but not the gifts, so the
    /// windows can be fresh while the gifts are not.
    pub gifts_at: u64,
}

impl Reading {
    /// Whether `gifts` were read recently enough to act on: a reset used in
    /// Claude Code shows up only on the next reading that lists them.
    pub fn gifts_fresh(&self, now: SystemTime) -> bool {
        self.gifts_at + GIFTS_FRESH.as_millis() as u64 > unix_millis(now)
    }

    /// Whether a rate limit error still counts the account as full.
    pub fn limited(&self, now: SystemTime) -> bool {
        self.limited_until
            .is_some_and(|until| until > unix_secs(now))
    }

    /// Highest use across the windows of every model, counting a window that
    /// already reset as empty: an old reading still says when its limit came
    /// back.
    pub fn binding_used(&self, now: SystemTime) -> f64 {
        if self.limited(now) {
            return 100.0;
        }
        let now = unix_secs(now);
        self.windows
            .iter()
            .filter(|w| !is_scoped(&w.name) && group_of(&w.name).is_none())
            .map(|w| {
                if w.resets_at <= now {
                    0.0
                } else {
                    w.used_percent
                }
            })
            .fold(0.0, f64::max)
    }
}

#[derive(Serialize, Deserialize, Default)]
struct LimitsFile {
    v: u32,
    accounts: Vec<AccountLimits>,
}

#[derive(Serialize, Deserialize)]
struct AccountLimits {
    harness: Harness,
    account: String,
    label: String,
    #[serde(rename = "observedAt")]
    observed_at: u64,
    windows: Vec<LimitWindow>,
    #[serde(
        rename = "limitedUntil",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    limited_until: Option<i64>,
    #[serde(
        rename = "loginRefusedAt",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    login_refused_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    gifts: Vec<Gift>,
    #[serde(rename = "giftsAt", default, skip_serializing_if = "is_zero")]
    gifts_at: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl AccountLimits {
    fn new(account: &Account, id: &str, observed_at: u64, windows: Vec<LimitWindow>) -> Self {
        Self {
            harness: account.harness,
            account: id.to_owned(),
            label: account.label.clone(),
            observed_at,
            windows,
            limited_until: None,
            login_refused_at: None,
            gifts: Vec::new(),
            gifts_at: 0,
        }
    }
}

pub fn unix_secs(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64
}

pub fn unix_millis(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

/// The stored readings of `harness` by account id.
pub fn stored_readings(store: &Store, harness: Harness) -> HashMap<String, Reading> {
    let Ok(bytes) = fs::read(store.state.join(file_name(harness))) else {
        return HashMap::new();
    };
    let file: LimitsFile = serde_json::from_slice(&bytes).unwrap_or_default();
    file.accounts
        .into_iter()
        .filter(|a| a.harness == harness)
        .map(|a| {
            let reading = Reading {
                observed_at: a.observed_at,
                windows: a.windows,
                limited_until: a.limited_until,
                plan: None,
                login_refused_at: a.login_refused_at,
                gifts: a.gifts,
                gifts_at: a.gifts_at,
            };
            (a.account, reading)
        })
        .collect()
}

/// Stores the reading of one account, which also says its login works.
/// Numbers that differ from the stored ones replace what a rate limit error
/// taught; the same numbers only say they are still current.
///
/// A reading without a window the stored one has (the status line knows only
/// `five_hour` and `seven_day`) keeps that window until it resets, and
/// `gifts` of `None` keeps the stored ones.
pub fn save(
    store: &Store,
    account: &Account,
    id: &str,
    mut windows: Vec<LimitWindow>,
    gifts: Option<Vec<Gift>>,
    now: SystemTime,
) -> io::Result<()> {
    let observed_at = unix_millis(now);
    let mut weekly_changed = None;
    update(store, account.harness, id, |entry| {
        if let Some(old) = entry.as_ref() {
            let kept: Vec<_> = old
                .windows
                .iter()
                .filter(|o| o.resets_at > unix_secs(now))
                .filter(|o| !windows.iter().any(|w| w.name == o.name))
                .cloned()
                .collect();
            windows.extend(kept);
        }
        let listed = gifts.is_some();
        let gifts_at = if listed {
            observed_at
        } else {
            entry.as_ref().map_or(0, |o| o.gifts_at)
        };
        let gifts = gifts
            .clone()
            .or_else(|| entry.as_ref().map(|o| o.gifts.clone()))
            .unwrap_or_default();
        let weekly = |ws: &[LimitWindow]| ws.iter().find(|w| w.name == "seven_day").cloned();
        let new_weekly = weekly(&windows);
        if new_weekly.is_some() && new_weekly != entry.as_ref().and_then(|o| weekly(&o.windows)) {
            weekly_changed = new_weekly;
        }
        match entry {
            Some(old)
                if same_windows(&old.windows, &windows)
                    && old.gifts == gifts
                    && old.label == account.label =>
            {
                let refused = old.login_refused_at.take().is_some();
                if !refused && !listed && observed_at < old.observed_at + REFRESH.as_millis() as u64
                {
                    return false;
                }
                old.observed_at = observed_at;
                old.gifts_at = gifts_at;
                true
            }
            _ => {
                let mut fresh = AccountLimits::new(account, id, observed_at, windows.clone());
                fresh.gifts = gifts;
                fresh.gifts_at = gifts_at;
                *entry = Some(fresh);
                true
            }
        }
    })?;
    if let Some(w) = weekly_changed.filter(|_| account.harness != Harness::Codex) {
        history::append(store, account.harness, id, &account.label, &w, now)?;
    }
    Ok(())
}

/// The same windows, in any order.
fn same_windows(a: &[LimitWindow], b: &[LimitWindow]) -> bool {
    a.len() == b.len() && a.iter().all(|w| b.contains(w))
}

/// Stores a reading taken elsewhere at `observed_at` (Unix milliseconds),
/// unless the stored one is as new or newer. Returns whether it was stored.
pub fn seed(
    store: &Store,
    account: &Account,
    id: &str,
    observed_at: u64,
    windows: Vec<LimitWindow>,
) -> io::Result<bool> {
    let mut stored = false;
    update(store, account.harness, id, |entry| {
        if entry.as_ref().is_some_and(|e| e.observed_at >= observed_at) {
            return false;
        }
        *entry = Some(AccountLimits::new(account, id, observed_at, windows));
        stored = true;
        true
    })?;
    Ok(stored)
}

/// A turn of the account ended with a rate limit error: it counts as full
/// until its full window resets, when the last numbers say when, else for
/// `LIMIT_HOLD`.
pub fn mark_limited(store: &Store, account: &Account, id: &str, now: SystemTime) -> io::Result<()> {
    let now_secs = unix_secs(now);
    update(store, account.harness, id, |entry| {
        let entry = entry
            .get_or_insert_with(|| AccountLimits::new(account, id, unix_millis(now), Vec::new()));
        let full_until = entry
            .windows
            .iter()
            // A model's own limit leaves the account's other models working.
            .filter(|w| !is_scoped(&w.name))
            .filter(|w| w.used_percent >= 100.0 && w.resets_at > now_secs)
            .map(|w| w.resets_at)
            .max();
        entry.limited_until = Some(full_until.unwrap_or(now_secs + LIMIT_HOLD.as_secs() as i64));
        true
    })
}

/// The provider refused the account's login: it shows as expired, and auto
/// switching leaves it alone, until a reading works again. Keeps the first
/// refusal's time.
pub fn mark_refused(store: &Store, account: &Account, id: &str, now: SystemTime) -> io::Result<()> {
    update(store, account.harness, id, |entry| {
        let entry = entry
            .get_or_insert_with(|| AccountLimits::new(account, id, unix_millis(now), Vec::new()));
        if entry.login_refused_at.is_some() {
            return false;
        }
        entry.login_refused_at = Some(unix_secs(now));
        true
    })
}

/// A reset of the account may have been used: its gifts are not offered again
/// until the provider lists them.
pub fn doubt_gifts(store: &Store, account: &Account, id: &str) -> io::Result<()> {
    update(store, account.harness, id, |entry| {
        entry
            .as_mut()
            .is_some_and(|e| std::mem::take(&mut e.gifts_at) != 0)
    })
}

/// The account signed in again: its login is no longer the refused one.
pub fn clear_refused(store: &Store, account: &Account, id: &str) -> io::Result<()> {
    update(store, account.harness, id, |entry| {
        entry
            .as_mut()
            .is_some_and(|e| e.login_refused_at.take().is_some())
    })
}

/// Read-modify-write of one account's entry. Sessions of different accounts
/// repaint at the same time, so it runs under a lock and the file is replaced
/// by rename; `change` returns whether there is anything to write.
fn update(
    store: &Store,
    harness: Harness,
    id: &str,
    change: impl FnOnce(&mut Option<AccountLimits>) -> bool,
) -> io::Result<()> {
    store.ensure_state()?;
    let path = store.state.join(file_name(harness));
    let lock = open_private(&store.state.join(".limits.lock"), false)?;
    lock.lock()?;

    let mut file: LimitsFile = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => LimitsFile::default(),
    };
    let at = file
        .accounts
        .iter()
        .position(|a| a.harness == harness && a.account == id);
    let mut entry = at.map(|i| file.accounts.remove(i));
    if !change(&mut entry) {
        return Ok(());
    }
    if let Some(entry) = entry {
        file.accounts
            .insert(at.unwrap_or(file.accounts.len()), entry);
    }
    file.v = VERSION;

    let tmp = path.with_extension("json.tmp");
    let mut out = open_private(&tmp, true)?;
    out.write_all(&serde_json::to_vec(&file).expect("plain struct always serializes"))?;
    fs::rename(&tmp, &path)
}

pub fn open_private(path: &Path, truncate: bool) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(truncate)
        .mode(0o600)
        .open(path)
}

#[derive(Deserialize)]
struct CodexEvent {
    payload: CodexPayload,
}

#[derive(Deserialize)]
struct CodexPayload {
    rate_limits: Option<CodexRateLimits>,
}

#[derive(Deserialize)]
struct CodexRateLimits {
    primary: Option<CodexWindow>,
    secondary: Option<CodexWindow>,
    plan_type: Option<String>,
}

#[derive(Deserialize)]
struct CodexWindow {
    used_percent: f64,
    window_minutes: u64,
    resets_at: i64,
}

/// The newest `rate_limits` in the account's newest rollout.
pub fn codex_reading(sessions: &Path) -> io::Result<Option<Reading>> {
    let Some(path) = newest_rollout(sessions)? else {
        return Ok(None);
    };
    let mut file = File::open(&path)?;
    let len = file.metadata()?.len();
    let observed_at = unix_millis(file.metadata()?.modified()?);
    file.seek(SeekFrom::Start(len.saturating_sub(ROLLOUT_TAIL)))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    for line in tail.rsplit(|b| *b == b'\n') {
        if !contains(line, b"\"rate_limits\"") {
            continue;
        }
        let Ok(event) = serde_json::from_slice::<CodexEvent>(line) else {
            continue;
        };
        let Some(limits) = event.payload.rate_limits else {
            continue;
        };
        let plan = limits.plan_type.as_deref().map(crate::account::plan_name);
        let windows = [limits.primary, limits.secondary]
            .into_iter()
            .flatten()
            .map(|w| LimitWindow {
                name: window_name(w.window_minutes),
                used_percent: w.used_percent,
                resets_at: w.resets_at,
            })
            .collect();
        return Ok(Some(Reading {
            observed_at,
            windows,
            limited_until: None,
            plan,
            login_refused_at: None,
            gifts: Vec::new(),
            gifts_at: 0,
        }));
    }
    Ok(None)
}

fn window_name(minutes: u64) -> String {
    match minutes {
        300 => "five_hour".to_owned(),
        10_080 => "seven_day".to_owned(),
        other => format!("{other}_minutes"),
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_model_limit_does_not_hold_the_account_and_doubt_hides_its_gifts() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store {
            home: dir.path().join("home"),
            data: dir.path().join("data"),
            state: dir.path().join("state"),
            config: dir.path().join("config.toml"),
        };
        let account = Account::default_for(Harness::Claude, &store);
        let now = SystemTime::now();
        let windows = [("five_hour", 0.0), ("seven_day_fable", 100.0)]
            .map(|(name, used_percent)| LimitWindow {
                name: name.to_owned(),
                used_percent,
                resets_at: unix_secs(now) + 4 * 86_400,
            })
            .to_vec();
        save(&store, &account, "a", windows, Some(Vec::new()), now).unwrap();
        mark_limited(&store, &account, "a", now).unwrap();
        let reading = &stored_readings(&store, Harness::Claude)["a"];
        assert_eq!(
            reading.limited_until,
            Some(unix_secs(now) + LIMIT_HOLD.as_secs() as i64)
        );
        assert!(reading.gifts_fresh(now));
        doubt_gifts(&store, &account, "a").unwrap();
        assert!(!stored_readings(&store, Harness::Claude)["a"].gifts_fresh(now));
    }
}
