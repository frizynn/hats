//! What `hats list` and the interactive view show, laid out for a width:
//! one block per harness with a header in words, column titles and one or
//! two lines per account.

use std::time::SystemTime;

use crate::account::Harness;
use crate::auto::Status;
use crate::config::{HarnessConfig, Mode, Strategy};
use crate::estimate::Fleet;
use crate::limits::{LIMIT_HOLD, LimitWindow, Reading, groups, is_scoped, unix_secs};
use crate::policy::{self, Reason};
use crate::registry::Change;

/// Marks the account in use.
pub const MARK: &str = "●";
/// A reading older than this is drawn dim: no session of that account has
/// repainted its status line since, so the numbers may have moved.
const STALE_SECS: i64 = 60 * 60;
/// One window besides its bar: ` 100% Tue 21:00`.
const WINDOW_TEXT: usize = 15;
/// `12 min ago`, `3 days ago`.
const AGE_WIDTH: usize = 10;
const GAP: &str = "  ";

/// How a piece of text looks; plain text output ignores it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Plain,
    Dim,
    Strong,
    /// The harness name and the mark.
    Title,
    Good,
    Warn,
    Bad,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Cell {
    pub text: String,
    pub tone: Tone,
}

pub type Row = Vec<Cell>;

fn cell(text: impl Into<String>, tone: Tone) -> Cell {
    Cell {
        text: text.into(),
        tone,
    }
}

/// The row as plain text, without trailing spaces.
pub fn plain(row: &Row) -> String {
    let text: String = row.iter().map(|c| c.text.as_str()).collect();
    text.trim_end().to_owned()
}

/// Whether to name keys (interactive view) or commands (`hats list`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hints {
    Keys,
    Commands,
}

/// One harness: its header rows and, per account, its rows.
pub struct Block {
    pub header: Vec<Row>,
    pub accounts: Vec<Vec<Row>>,
}

impl Block {
    /// Adds the estimate under the sentence on auto mode, above the titles.
    pub fn with_estimate(mut self, fleet: Option<&Fleet>, width: usize, now: SystemTime) -> Self {
        if let Some(f) = fleet {
            let tone = if f.runs_out.is_some() {
                Tone::Warn
            } else {
                Tone::Plain
            };
            let at = self.header.len().saturating_sub(1);
            let rows: Vec<Row> = wrap(&estimate_sentence(f, now), width)
                .map(|line| vec![cell(line, tone)])
                .collect();
            self.header.splice(at..at, rows);
        }
        self
    }
}

/// Column widths, shared by the blocks on one screen so they line up.
pub struct Layout {
    width: usize,
    label: usize,
    /// The identity column, when it fits on the account's line; otherwise it
    /// goes on a second line.
    who: Option<usize>,
    bar: usize,
    /// Who it is goes under the account when it has no column; the
    /// interactive view shows it apart instead.
    second_line: bool,
    /// Windows of one model, such as `seven_day_fable`: a column each.
    models: Vec<String>,
}

impl Layout {
    pub fn new<'a>(
        groups: impl IntoIterator<Item = (Harness, &'a HarnessConfig, &'a [Status])>,
        width: usize,
    ) -> Self {
        let (mut label, mut who) = ("ACCOUNT".len(), "SIGNED IN AS".len());
        let mut models: Vec<String> = Vec::new();
        for (harness, config, statuses) in groups {
            for s in statuses {
                for group in s.reading.iter().flat_map(|r| self::groups(&r.windows)) {
                    label = label.max(GROUP_INDENT.len() + group.chars().count());
                }
                for w in s.reading.iter().flat_map(|r| &r.windows) {
                    if is_scoped(&w.name) && !models.contains(&w.name) {
                        models.push(w.name.clone());
                    }
                }
                let off = if is_off(config, s) { OFF.len() } else { 0 };
                label = label.max(s.account.label.chars().count() + off);
                who = who.max(self::who(s, harness).chars().count());
            }
        }
        models.sort();
        let model_cols: usize = models.iter().map(|m| model_width(m) + GAP.len()).sum();
        // Marker, label, two windows, the models, age, and the gaps between them.
        let fixed =
            2 + label + 3 * GAP.len() + 2 * WINDOW_TEXT + GAP.len() + AGE_WIDTH + model_cols;
        let bars = |room: usize| room / 2;
        let wide = fixed + who + GAP.len();
        if width >= wide + 2 * 6 {
            Self {
                width,
                label,
                who: Some(who),
                bar: bars(width - wide).min(10),
                second_line: true,
                models,
            }
        } else {
            Self {
                width,
                label,
                who: None,
                bar: bars(width.saturating_sub(fixed)).clamp(3, 10),
                second_line: true,
                models,
            }
        }
    }

    /// One line per account: who it is shows elsewhere when it has no column.
    pub fn one_line(mut self) -> Self {
        self.second_line = false;
        self
    }

    fn window(&self) -> usize {
        self.bar + WINDOW_TEXT
    }
}

/// Before the models with limits of their own, under their account.
const GROUP_INDENT: &str = "  ";

/// `FABLE` for `seven_day_fable`.
fn model_title(name: &str) -> String {
    name.trim_start_matches("seven_day_").to_uppercase()
}

/// A model's column: its title, or ` 100%`.
fn model_width(name: &str) -> usize {
    model_title(name).len().max(5)
}

/// Follows the label of an account auto switching never moves to.
const OFF: &str = " disabled";

/// Whether `s` is turned off for auto switching.
pub fn is_off(config: &HarnessConfig, s: &Status) -> bool {
    config.disabled.contains(&s.account.label)
}

/// Where the login is and who it is: `~/.claude · dana@example.com · Max`.
pub fn who(s: &Status, harness: Harness) -> String {
    let home = s.account.is_default.then(|| home_dir(harness).to_owned());
    let id = &s.identity;
    [
        home,
        id.email.clone(),
        id.plan.clone(),
        id.organization.clone(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ")
}

/// The harness's own directory, which the account named `default` uses.
pub fn home_dir(harness: Harness) -> &'static str {
    match harness {
        Harness::Claude => "~/.claude",
        Harness::Codex => "~/.codex",
        Harness::Antigravity => "~/.gemini/antigravity-cli",
    }
}

pub fn title(harness: Harness) -> &'static str {
    match harness {
        Harness::Claude => "CLAUDE CODE",
        Harness::Codex => "CODEX",
        Harness::Antigravity => "ANTIGRAVITY",
    }
}

/// The estimate as short facts: a name, its value and how it looks.
/// ` · best first: sesgo4 ~94 %, sesgo1 ~10 % (back by itself 18:00)`.
fn best_resets(f: &Fleet, now: SystemTime) -> String {
    if f.best_resets.is_empty() {
        return String::new();
    }
    let ranked: Vec<String> = f
        .best_resets
        .iter()
        .map(|(label, g)| format!("{label} {}", g.text(|at| clock(at, now))))
        .collect();
    format!(" · best first: {}", ranked.join(", "))
}

pub fn estimate_facts(f: &Fleet, now: SystemTime) -> Vec<(&'static str, String, Tone)> {
    let basis = match f.measured_over {
        Some(secs) if secs >= 2 * 86_400 => format!("measured over {} days", secs / 86_400),
        Some(secs) => format!("measured over {} h", secs / 3600),
        None => "at least; measured after a day of history".to_owned(),
    };
    let mut facts = if f.one_login {
        let basis = f
            .measured_over
            .map_or("since its week began", |_| basis.as_str());
        vec![
            (
                "Spends",
                format!(
                    "{:.0} % of the weekly limit a day ({basis})",
                    f.per_hour * 24.0
                ),
                Tone::Plain,
            ),
            (
                "Room now",
                format!("{:.0} % of the weekly limit", f.room * 100.0),
                Tone::Plain,
            ),
        ]
    } else {
        vec![
            (
                "Spends",
                format!("{:.1} accounts a week ({basis})", f.accounts_a_week()),
                Tone::Plain,
            ),
            (
                "Room now",
                format!("{:.1} of {} accounts", f.room, f.accounts),
                Tone::Plain,
            ),
        ]
    };
    facts.push(match f.runs_out {
        None => (
            "Lasts",
            "the whole week at this pace".to_owned(),
            Tone::Good,
        ),
        Some(out) => {
            let gifts = match (f.full_gifts, f.runs_out_with_gifts) {
                (0, _) => String::new(),
                (_, Some(t)) => format!(" · free resets stretch it to {}", clock(t, now)),
                (_, None) => " · free resets cover the rest of the week".to_owned(),
            };
            (
                "Lasts",
                format!("until {}{gifts}", clock(out, now)),
                Tone::Warn,
            )
        }
    });
    if f.full_gifts > 0 {
        facts.push((
            "Free resets",
            format!(
                "{} full {} unused{}",
                f.full_gifts,
                if f.full_gifts == 1 { "reset" } else { "resets" },
                best_resets(f, now)
            ),
            Tone::Plain,
        ));
    }
    facts
}

/// The estimate on one line, for `hats list`.
pub fn estimate_sentence(f: &Fleet, now: SystemTime) -> String {
    let facts: Vec<String> = estimate_facts(f, now)
        .into_iter()
        .map(|(name, value, _)| format!("{} {value}", name.to_lowercase()))
        .collect();
    format!("Next 7 days: {}", facts.join(" · "))
}

/// What auto mode does, in one sentence.
pub fn mode_sentence(harness: Harness, c: &HarnessConfig) -> String {
    if !harness.switches() {
        return "One login, nothing to switch. The account's line is for Gemini models; others have limits of their own.".to_owned();
    }
    match c.mode {
        Mode::Manual => "Manual: it changes only when you choose another account.".to_owned(),
        Mode::Auto => format!(
            "Auto: at {} % of either limit, it moves to {}.",
            c.threshold,
            match c.strategy {
                Strategy::Headroom => "the account with the most room",
                Strategy::Next => "the next account with room",
            }
        ),
    }
}

/// What the marked account is to the harness.
pub fn in_use(harness: Harness) -> &'static str {
    match harness {
        Harness::Claude => "every session runs on",
        Harness::Codex => "new sessions start in",
        Harness::Antigravity => "every session runs on",
    }
}

pub fn block(
    harness: Harness,
    config: &HarnessConfig,
    statuses: &[Status],
    current: Option<&str>,
    layout: &Layout,
    now: SystemTime,
    hints: Hints,
) -> Block {
    let width = layout.width;
    let mut header = vec![vec![
        cell(title(harness), Tone::Title),
        cell(format!(" · {} ", in_use(harness)), Tone::Plain),
        cell(MARK, Tone::Title),
        cell(format!(" {}", current.unwrap_or("default")), Tone::Strong),
    ]];
    header.extend(
        wrap(&mode_sentence(harness, config), width).map(|line| vec![cell(line, Tone::Plain)]),
    );
    let mut titles = format!("  {:<w$}{GAP}", "ACCOUNT", w = layout.label);
    if let Some(w) = layout.who {
        titles += &format!("{:<w$}{GAP}", "SIGNED IN AS");
    }
    let w = layout.window();
    titles += &format!("{:<w$}{GAP}{:<w$}{GAP}", "5-HOUR LIMIT", "WEEKLY LIMIT");
    for m in &layout.models {
        titles += &format!("{:<w$}{GAP}", model_title(m), w = model_width(m));
    }
    titles += "UPDATED";
    header.push(vec![cell(titles, Tone::Dim)]);

    let accounts = statuses
        .iter()
        .map(|s| {
            let is_current = current == Some(s.account.label.as_str());
            let mut line = vec![
                if is_current {
                    cell(format!("{MARK} "), Tone::Title)
                } else {
                    cell("  ", Tone::Plain)
                },
                cell(
                    s.account.label.clone(),
                    if is_current {
                        Tone::Strong
                    } else {
                        Tone::Plain
                    },
                ),
            ];
            let off = if is_off(config, s) { OFF } else { "" };
            line.push(cell(off, Tone::Warn));
            let pad = layout.label - s.account.label.chars().count() - off.len();
            line.push(cell(format!("{:pad$}{GAP}", ""), Tone::Plain));
            let who = who(s, harness);
            if let Some(w) = layout.who {
                line.push(cell(format!("{who:<w$}{GAP}"), Tone::Dim));
            }
            line.extend(state(s, harness, config, layout, now, hints));
            let mut rows = vec![line];
            if layout.who.is_none() && layout.second_line && !who.is_empty() {
                // Under the label and a step in, so it reads as part of it.
                rows.push(vec![cell(
                    format!("    {}", fit(&who, width.saturating_sub(4))),
                    Tone::Dim,
                )]);
            }
            if layout.second_line
                && let Some(r) = limits_shown(s, now)
            {
                for group in groups(&r.windows) {
                    let name = format!("{GROUP_INDENT}{group}");
                    let mut row = vec![cell(
                        format!("  {name:<w$}{GAP}", w = layout.label),
                        Tone::Plain,
                    )];
                    if let Some(w) = layout.who {
                        row.push(cell(format!("{:<w$}{GAP}", ""), Tone::Plain));
                    }
                    let suffix = format!(":{group}");
                    row.extend(windows(r, &suffix, config, layout, now));
                    rows.push(row);
                }
            }
            rows
        })
        .collect();
    Block { header, accounts }
}

/// The numbers on the account's line, when it shows numbers.
fn limits_shown(s: &Status, now: SystemTime) -> Option<&Reading> {
    s.reading
        .as_ref()
        .filter(|r| s.id.is_some() && !s.login_refused() && !r.limited(now))
}

/// The 5-hour and weekly windows whose names end in `suffix`: none for the
/// account's own, `:<models>` for models with limits apart.
fn windows(
    r: &Reading,
    suffix: &str,
    config: &HarnessConfig,
    layout: &Layout,
    now: SystemTime,
) -> Row {
    let mut row = Row::new();
    for name in ["five_hour", "seven_day"] {
        let name = format!("{name}{suffix}");
        match r.windows.iter().find(|w| w.name == name) {
            Some(w) => row.extend(window(
                w,
                layout.bar,
                config.threshold,
                is_stale(r, now),
                now,
            )),
            None => row.push(cell(
                format!("{:<w$}", "  –", w = layout.window()),
                Tone::Dim,
            )),
        }
        row.push(cell(GAP, Tone::Plain));
    }
    row
}

fn is_stale(r: &Reading, now: SystemTime) -> bool {
    unix_secs(now) - (r.observed_at / 1000) as i64 > STALE_SECS
}

/// The limits, or why there are none.
fn state(
    s: &Status,
    harness: Harness,
    config: &HarnessConfig,
    layout: &Layout,
    now: SystemTime,
    hints: Hints,
) -> Row {
    let Some(_) = &s.id else {
        return vec![cell(
            format!("not signed in: {}", sign_in(s, harness, hints, "")),
            Tone::Warn,
        )];
    };
    if s.login_refused() {
        return vec![cell(
            format!("login expired: {}", sign_in(s, harness, hints, " again")),
            Tone::Bad,
        )];
    }
    let Some(r) = s.reading.as_ref().filter(|_| s.used(now).is_some()) else {
        return vec![cell("no data yet: appears within a minute", Tone::Dim)];
    };
    if r.limited(now) {
        let until = r.limited_until.expect("limited");
        let hit = until - LIMIT_HOLD.as_secs() as i64;
        return vec![cell(
            format!(
                "hit its limit at {}: counted as full until {}",
                clock(hit, now),
                clock(until, now)
            ),
            Tone::Bad,
        )];
    }
    let stale = is_stale(r, now);
    let mut row = windows(r, "", config, layout, now);
    for m in &layout.models {
        let w = model_width(m);
        match r.windows.iter().find(|x| &x.name == m) {
            Some(x) => {
                let used = used_now(x, now);
                row.push(cell(
                    format!("{:>w$}", format!("{used:.0}%")),
                    if stale || x.resets_at <= unix_secs(now) {
                        Tone::Dim
                    } else {
                        level(used, config.threshold)
                    },
                ));
            }
            None => row.push(cell(format!("{:>w$}", "–"), Tone::Dim)),
        }
        row.push(cell(GAP, Tone::Plain));
    }
    row.push(cell(
        age(r, now),
        if stale { Tone::Dim } else { Tone::Plain },
    ));
    row
}

/// How to sign in to `s`: the key in the interactive view, the command
/// elsewhere.
fn sign_in(s: &Status, harness: Harness, hints: Hints, again: &str) -> String {
    if !harness.switches() {
        return format!("run `{}` to sign in{again}", harness.program());
    }
    match hints {
        Hints::Keys => format!("press l to sign in{again}"),
        Hints::Commands => format!("hats{} login {}", flag(harness), s.account.label),
    }
}

fn window(w: &LimitWindow, bar_cells: usize, threshold: u8, stale: bool, now: SystemTime) -> Row {
    let used = used_now(w, now);
    let reset = w.resets_at <= unix_secs(now);
    let quiet = stale || reset;
    vec![
        cell(
            bar(used, bar_cells),
            if quiet {
                Tone::Dim
            } else {
                level(used, threshold)
            },
        ),
        cell(
            format!(" {used:>3.0}% {:<9}", reset_label(w.resets_at, now)),
            if quiet { Tone::Dim } else { Tone::Plain },
        ),
    ]
}

/// Red past the threshold; yellow within the margin under it, where the
/// account can no longer be picked to switch to; green below.
fn level(used: f64, threshold: u8) -> Tone {
    let threshold = f64::from(threshold);
    if used >= threshold {
        Tone::Bad
    } else if used > threshold - policy::MARGIN {
        Tone::Warn
    } else {
        Tone::Good
    }
}

/// `▰▰▰▱▱▱▱▱▱▱` for 30 % in 10 cells.
pub fn bar(percent: f64, cells: usize) -> String {
    let filled = ((percent.clamp(0.0, 100.0) / 100.0) * cells as f64).round() as usize;
    format!("{}{}", "▰".repeat(filled), "▱".repeat(cells - filled))
}

/// Used percent now: a window that already reset counts as empty.
pub fn used_now(w: &LimitWindow, now: SystemTime) -> f64 {
    if w.resets_at <= unix_secs(now) {
        0.0
    } else {
        w.used_percent
    }
}

/// When the window resets, in local time: `14:20` today, `Thu 09:00` within
/// a week; nothing once it passed or before it started, when it is empty.
pub fn reset_label(resets_at: i64, now: SystemTime) -> String {
    if resets_at <= unix_secs(now) {
        return String::new();
    }
    clock(resets_at, now)
}

/// A local time: `14:20` today, `Thu 09:00` on another day.
pub fn clock(secs: i64, now: SystemTime) -> String {
    let (Some(at), Some(today)) = (local(secs), local(unix_secs(now))) else {
        return String::new();
    };
    let hm = format!("{:02}:{:02}", at.tm_hour, at.tm_min);
    if at.tm_yday == today.tm_yday && at.tm_year == today.tm_year {
        hm
    } else {
        const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
        format!("{} {hm}", DAYS[at.tm_wday.rem_euclid(7) as usize])
    }
}

/// A local date: `10 Dec 2026`.
pub fn date(secs: i64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    local(secs).map_or_else(String::new, |t| {
        format!(
            "{} {} {}",
            t.tm_mday,
            MONTHS[t.tm_mon.rem_euclid(12) as usize],
            t.tm_year + 1900
        )
    })
}

/// How old a reading is: `just now`, `5 min ago`, `3 h ago`, `2 days ago`.
pub fn age(r: &Reading, now: SystemTime) -> String {
    ago(r.observed_at / 1000, now)
}

/// How long ago `secs` (Unix seconds) was, in words.
pub fn ago(secs: u64, now: SystemTime) -> String {
    let elapsed = (unix_secs(now) - secs as i64).max(0);
    match elapsed {
        0..60 => "just now".to_owned(),
        60..3600 => format!("{} min ago", elapsed / 60),
        3600..172_800 => format!("{} h ago", elapsed / 3600),
        _ => format!("{} days ago", elapsed / 86_400),
    }
}

/// A change of account in words: `17:52  default → work: default hit its limit`.
pub fn change(c: &Change, now: SystemTime) -> String {
    format!("{}  {}", clock(c.at, now), what_changed(c))
}

/// `default → work: default hit its limit`.
pub fn what_changed(c: &Change) -> String {
    let route = match &c.from {
        Some(from) => format!("{from} → {}", c.to),
        None => format!("→ {}", c.to),
    };
    let who = c.from.as_deref().unwrap_or("the account");
    let why = match c.reason {
        Reason::Manual => "you chose it".to_owned(),
        Reason::Threshold => format!("{who} passed the threshold"),
        Reason::Limit => format!("{who} hit its limit"),
        Reason::Disabled => format!("{who} was disabled"),
        Reason::Login => format!("{who}'s login expired"),
    };
    let what = if c.session { "a running session, " } else { "" };
    format!("{what}{route}: {why}")
}

/// What `hats auto` says: whether and how it switches, where new sessions
/// start, the last change and that nothing has to stay open.
pub fn auto_report(
    harness: Harness,
    c: &HarnessConfig,
    current: &str,
    hooks_installed: bool,
    last: Option<&Change>,
    can_move: bool,
    now: SystemTime,
) -> Vec<String> {
    let name = harness.display_name();
    let to = match c.strategy {
        Strategy::Headroom => "the account with the most room",
        Strategy::Next => "the next account in order with room",
    };
    let mut lines = Vec::new();
    match c.mode {
        Mode::Auto => {
            lines.push(format!("{name}: automatic switching is on."));
            lines.push(match harness {
                Harness::Claude => format!(
                    "When the account in use reaches {} % of its 5-hour or weekly limit, Claude Code switches to {to}, the sessions already open too.",
                    c.threshold,
                ),
                Harness::Codex | Harness::Antigravity => format!(
                    "When the account in use reaches {} % of its 5-hour or weekly limit, new sessions started with `hats run --codex` start in {to}. Running Codex sessions keep their account.",
                    c.threshold
                ),
            });
        }
        Mode::Manual => {
            lines.push(format!("{name}: automatic switching is off."));
            lines.push(format!(
                "{} stay in '{current}' until you choose another with `hats{} use <label>`. `hats{} auto on` turns it on.",
                match harness {
                    Harness::Claude => "All sessions",
                    Harness::Codex | Harness::Antigravity => "New sessions",
                },
                flag(harness),
                flag(harness)
            ));
        }
    }
    if c.mode == Mode::Auto {
        lines.push(match harness {
            Harness::Claude => format!("In use now: '{current}'."),
            Harness::Codex | Harness::Antigravity => {
                format!("New sessions start in '{current}'.")
            }
        });
        if !can_move {
            lines.push(stuck(current));
        }
    }
    lines.push(match last {
        Some(c) => format!("Last change at {}: {}.", clock(c.at, now), what_changed(c)),
        None => "No change of account yet.".to_owned(),
    });
    if c.mode == Mode::Auto {
        lines.push(match (harness, hooks_installed) {
            (Harness::Claude, false) => {
                "Not active yet: run `hats setup` to install the hooks and the status line that switch.".to_owned()
            }
            (Harness::Claude, true) => {
                "Nothing needs to stay open: Claude Code's status line and hooks switch by themselves, and read every account's limits from the provider at most once a minute. To watch it, leave `hats` open.".to_owned()
            }
            (Harness::Codex | Harness::Antigravity, _) => {
                "Nothing needs to stay open: each new session checks when it starts. To watch it, leave `hats` open.".to_owned()
            }
        });
    }
    lines
}

/// What choosing `label` changes.
pub fn chosen(harness: Harness, label: &str) -> String {
    match harness {
        Harness::Claude => format!(
            "Claude Code now runs on '{label}', open sessions too: they take it within 30 seconds."
        ),
        Harness::Codex | Harness::Antigravity => {
            format!("New {} sessions use '{label}'.", harness.name())
        }
    }
}

/// Why auto mode cannot move off `current`.
pub fn stuck(current: &str) -> String {
    format!(
        "Nothing to move to: every other account is disabled, not signed in or its login expired, so it stays in '{current}'."
    )
}

fn flag(harness: Harness) -> &'static str {
    match harness {
        Harness::Claude | Harness::Antigravity => "",
        Harness::Codex => " --codex",
    }
}

/// `text` cut to `width` characters, with `…` when cut.
pub fn fit(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(width.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// Words of `text` in lines of at most `width` characters.
pub fn wrap(text: &str, width: usize) -> impl Iterator<Item = String> {
    let mut lines: Vec<String> = Vec::new();
    for word in text.split(' ') {
        match lines.last_mut() {
            Some(line) if line.chars().count() + 1 + word.chars().count() <= width => {
                line.push(' ');
                line.push_str(word);
            }
            _ => lines.push(word.to_owned()),
        }
    }
    lines.into_iter()
}

fn local(secs: i64) -> Option<libc::tm> {
    // `time_t` is 64 bits on every target hats builds for; naming
    // `libc::time_t` is deprecated on musl, so `localtime_r` takes the i64.
    let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
    // SAFETY: localtime_r writes into the provided struct and returns null on failure.
    let ok = unsafe { !libc::localtime_r(&secs, tm.as_mut_ptr()).is_null() };
    // SAFETY: initialized by localtime_r when ok.
    ok.then(|| unsafe { tm.assume_init() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bars() {
        assert_eq!(bar(0.0, 4), "▱▱▱▱");
        assert_eq!(bar(50.0, 4), "▰▰▱▱");
        assert_eq!(bar(140.0, 4), "▰▰▰▰");
    }

    #[test]
    fn ages_in_words() {
        let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        let at = |ago_secs: u64| ago(1_000_000 - ago_secs, now);
        assert_eq!(at(5), "just now");
        assert_eq!(at(125), "2 min ago");
        assert_eq!(at(3 * 3600), "3 h ago");
        assert_eq!(at(3 * 86_400), "3 days ago");
    }

    #[test]
    fn wraps_and_fits() {
        let lines: Vec<_> = wrap("aa bb cc", 5).collect();
        assert_eq!(lines, ["aa bb", "cc"]);
        assert_eq!(fit("abcdef", 4), "abc…");
        assert_eq!(fit("abc", 4), "abc");
    }
}
