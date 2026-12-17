//! How long the Claude accounts, or Antigravity's one, last at the pace they
//! are spent,
//! and each account's own pace this week. Weekly limits only: a 5-hour limit
//! comes back within hours and auto switching moves around it.
//!
//! The pace of all accounts comes from `history.jsonl`: everything the weekly
//! windows rose over the last week (from 0 after a reset), divided by the
//! time the history covers. With less than `MIN_HISTORY` of it, the pace is
//! what the current weekly windows hold over a week: a floor, since use from
//! before an account's last reset is not in its window.

use std::time::SystemTime;

use crate::account::Harness;
use crate::auto::Status;
use crate::config::HarnessConfig;
use crate::history;
use crate::history::Sample;
use crate::limits::{Gift, LimitWindow, unix_secs};
use crate::store::Store;

const HOUR: i64 = 3600;
pub const WEEK: i64 = 7 * 24 * HOUR;
/// Less history than this is not enough to measure a pace.
const MIN_HISTORY: i64 = 24 * HOUR;
/// Two readings of one window may disagree on its reset by about a second.
const SAME_WINDOW: i64 = HOUR;
/// Percent a window holds right after a free reset, at most.
const CLEARED: f64 = 1.0;
const STEP: i64 = 15 * 60;

/// What the accounts spend together, and how long they last.
#[derive(Debug, Clone, PartialEq)]
pub struct Fleet {
    /// Percent of one account's weekly limit spent per hour, all accounts.
    pub per_hour: f64,
    /// Seconds of history the pace comes from; `None` when it is the floor
    /// read from the current windows.
    pub measured_over: Option<i64>,
    /// The harness has one login: said in percent of its limit, not in
    /// accounts.
    pub one_login: bool,
    /// Accounts auto switching can use.
    pub accounts: usize,
    /// Room left under the threshold now, in accounts.
    pub room: f64,
    /// Unix seconds when every usable account would sit at the threshold,
    /// within a week; `None` when it lasts the week.
    pub runs_out: Option<i64>,
    /// Unused gifts that clear the weekly limit.
    pub full_gifts: u32,
    /// `runs_out` when those gifts are used as accounts fill.
    pub runs_out_with_gifts: Option<i64>,
    /// The accounts with an unused full reset, the one that gains the most
    /// first.
    pub best_resets: Vec<(String, Gain)>,
    /// Room left under the threshold, in accounts, every `STEP` from now
    /// over the next week: hours from now and room.
    pub curve: Vec<(f64, f64)>,
}

impl Fleet {
    /// Accounts a week at this pace.
    pub fn accounts_a_week(&self) -> f64 {
        self.per_hour * (WEEK / HOUR) as f64 / 100.0
    }
}

/// One account's pace in its current week.
#[derive(Debug, Clone, PartialEq)]
pub struct Pace {
    pub per_hour: f64,
    /// Where it ends its week at that pace, at most 100.
    pub at_reset: f64,
    /// Unix seconds when it reaches the threshold at that pace, before its reset.
    pub full_at: Option<i64>,
}

fn weekly(s: &Status) -> Option<&LimitWindow> {
    s.reading
        .as_ref()?
        .windows
        .iter()
        .find(|w| w.name == "seven_day")
}

/// The account's pace since its week began; `None` without a current weekly
/// window or under an hour into it.
pub fn pace(s: &Status, threshold: u8, now: SystemTime) -> Option<Pace> {
    let w = weekly(s)?;
    let now = unix_secs(now);
    let left = w.resets_at - now;
    let elapsed = WEEK - left;
    if left <= 0 || elapsed < HOUR {
        return None;
    }
    let per_hour = w.used_percent / (elapsed as f64 / HOUR as f64);
    let at_reset = (w.used_percent + per_hour * left as f64 / HOUR as f64).min(100.0);
    let threshold = f64::from(threshold);
    let full_at = (per_hour > 0.0 && w.used_percent < threshold && at_reset >= threshold)
        .then(|| now + ((threshold - w.used_percent) / per_hour * HOUR as f64) as i64);
    Some(Pace {
        per_hour,
        at_reset,
        full_at,
    })
}

/// Percent spent by all accounts over the last week of `samples`, and the
/// seconds it covers.
pub fn spent(samples: &[Sample], now: i64) -> (f64, i64) {
    let since = now - WEEK;
    let first = samples.iter().map(|s| s.at).min().unwrap_or(now).max(since);
    let mut ids: Vec<&str> = samples.iter().map(|s| s.account.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    let mut total = 0.0;
    for id in ids {
        let mine: Vec<&Sample> = samples.iter().filter(|s| s.account == id).collect();
        // An idle session can report old numbers between newer ones, so only
        // what passes the window's highest reading is new use.
        let (mut window, mut peak) = (mine[0].resets_at, mine[0].used);
        for s in &mine[1..] {
            let rise = if s.resets_at >= window + SAME_WINDOW {
                window = s.resets_at;
                peak = s.used;
                s.used
            } else if s.resets_at <= window - SAME_WINDOW {
                continue;
            } else if s.used <= CLEARED {
                // A free reset emptied it before its time.
                peak = s.used;
                0.0
            } else {
                let rise = (s.used - peak).max(0.0);
                peak = peak.max(s.used);
                rise
            };
            if s.at >= since {
                total += rise;
            }
        }
    }
    (total, now - first)
}

struct Seat {
    used: f64,
    resets_at: i64,
    gifts: u32,
}

fn room(seats: &[Seat], threshold: f64) -> f64 {
    seats
        .iter()
        .map(|s| (threshold - s.used).max(0.0))
        .sum::<f64>()
        / 100.0
}

/// Steps the accounts forward, spending `per_hour` on the one with the most
/// room as auto switching does, and returns when none has room left.
fn run_out(seats: Vec<Seat>, per_hour: f64, threshold: f64, gifts: bool, now: i64) -> Option<i64> {
    simulate(seats, per_hour, threshold, gifts, now, &mut Vec::new())
}

/// `run_out`, recording the room left at every step in `curve`.
fn simulate(
    mut seats: Vec<Seat>,
    per_hour: f64,
    threshold: f64,
    gifts: bool,
    now: i64,
    curve: &mut Vec<(f64, f64)>,
) -> Option<i64> {
    let per_step = per_hour * STEP as f64 / HOUR as f64;
    let mut t = now;
    curve.push((0.0, room(&seats, threshold)));
    let mut out = None;
    while t < now + WEEK {
        t += STEP;
        for s in &mut seats {
            if s.resets_at <= t {
                s.used = 0.0;
                s.resets_at += WEEK;
            }
        }
        let mut need = per_step;
        while need > 1e-9 {
            if gifts
                && seats.iter().all(|s| s.used >= threshold)
                // The one whose week comes back last gains the most.
                && let Some(s) = seats
                    .iter_mut()
                    .filter(|s| s.gifts > 0)
                    .max_by_key(|s| s.resets_at)
            {
                s.gifts -= 1;
                s.used = 0.0;
            }
            let best = seats
                .iter_mut()
                .filter(|s| s.used < threshold)
                .max_by(|a, b| (threshold - a.used).total_cmp(&(threshold - b.used)));
            let Some(best) = best else {
                out = out.or(Some(t));
                break;
            };
            let take = need.min(threshold - best.used);
            best.used += take;
            need -= take;
        }
        curve.push(((t - now) as f64 / HOUR as f64, room(&seats, threshold)));
    }
    out
}

/// What using a reset now gives back before its limits come back by
/// themselves.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Gain {
    /// Percent of the weekly limit it clears that this pace could spend
    /// before that limit comes back anyway.
    pub percent: f64,
    /// Percent of that limit in use now: what it clears.
    pub clears: f64,
    /// Unix seconds when that limit comes back anyway.
    pub back_at: i64,
}

impl Gain {
    /// Whether most of what it clears would come back by itself before this
    /// pace could spend it.
    pub fn mostly_wasted(&self) -> bool {
        self.percent < self.clears / 2.0 || self.percent < 1.0
    }

    /// `~10 % (back by itself 18:00)`, or `nothing weekly` when it clears
    /// none of a weekly limit.
    pub fn text(&self, clock: impl Fn(i64) -> String) -> String {
        if self.clears < 1.0 {
            "nothing weekly".to_owned()
        } else if self.mostly_wasted() {
            format!(
                "~{:.0} % (back by itself {})",
                self.percent,
                clock(self.back_at)
            )
        } else {
            format!("~{:.0} %", self.percent)
        }
    }
}

/// What `gift` gives back if used now on an account with `windows`, spent at
/// `per_hour`: for each weekly limit it clears, what it holds, capped by what
/// the pace spends before that limit comes back by itself. Counting only up
/// to that time is right whether or not using it moves the weekly date
/// (assumed; the provider does not say). 5-hour limits come back within
/// hours, so they gain nothing here. `None` when it clears no weekly limit.
pub fn gain(gift: &Gift, windows: &[LimitWindow], per_hour: f64, now: i64) -> Option<Gain> {
    gift.clears
        .iter()
        .filter_map(|c| {
            // The provider names Fable's weekly limit `seven_day_overage_included`
            // in gifts and reads it as `seven_day_fable` (same percent, measured
            // on 4 accounts 2026-12-02).
            let name = match c.as_str() {
                "seven_day" => "seven_day",
                "seven_day_overage_included" => "seven_day_fable",
                _ => return None,
            };
            let window = windows.iter().find(|w| w.name == name);
            let back_at = window
                .map(|w| w.resets_at)
                .filter(|&at| at > now)
                .unwrap_or(now + WEEK);
            let held = match window {
                Some(w) if w.resets_at <= now => 0.0,
                _ => gift
                    .percent_used
                    .get(c)
                    .copied()
                    .or(window.map(|w| w.used_percent))
                    .unwrap_or(0.0),
            };
            let spendable = per_hour * (back_at - now) as f64 / HOUR as f64;
            Some(Gain {
                percent: held.min(spendable),
                clears: held,
                back_at,
            })
        })
        .max_by(|a, b| a.percent.total_cmp(&b.percent))
}

fn full_gifts(gifts: &[Gift], now: i64) -> u32 {
    gifts
        .iter()
        .filter(|g| g.clears_weekly() && (g.ends_at == 0 || g.ends_at > now))
        .map(|g| g.left)
        .sum()
}

/// The estimate for the accounts in `statuses` that auto switching can use;
/// `None` without any such account or weekly reading.
pub fn fleet(
    harness: Harness,
    statuses: &[Status],
    config: &HarnessConfig,
    samples: &[Sample],
    now: SystemTime,
) -> Option<Fleet> {
    let now_t = now;
    let now = unix_secs(now);
    let threshold = f64::from(config.threshold);
    let usable: Vec<&Status> = statuses
        .iter()
        .filter(|s| s.id.is_some() && !s.login_refused())
        .filter(|s| !config.disabled.contains(&s.account.label))
        .collect();
    if usable.is_empty() {
        return None;
    }
    let seats: Vec<Seat> = usable
        .iter()
        .map(|s| {
            let gifts = full_gifts(
                &s.reading
                    .as_ref()
                    .map(|r| r.gifts.clone())
                    .unwrap_or_default(),
                now,
            );
            match weekly(s).filter(|w| w.resets_at > now) {
                Some(w) => Seat {
                    used: w.used_percent,
                    resets_at: w.resets_at,
                    gifts,
                },
                // A window that reset, or none yet: empty for a whole week.
                None => Seat {
                    used: 0.0,
                    resets_at: now + WEEK,
                    gifts,
                },
            }
        })
        .collect();
    if statuses.iter().all(|s| weekly(s).is_none()) {
        return None;
    }
    let (total, covered) = spent(samples, now);
    let (per_hour, measured_over) = if covered >= MIN_HISTORY {
        (total / (covered as f64 / HOUR as f64), Some(covered))
    } else if !harness.switches() {
        // Its week began with its first use, so the window holds it all.
        let pace = statuses
            .iter()
            .find_map(|s| pace(s, config.threshold, now_t))?;
        (pace.per_hour, None)
    } else {
        let held: f64 = statuses
            .iter()
            .filter_map(weekly)
            .filter(|w| w.resets_at > now)
            .map(|w| w.used_percent)
            .sum();
        (held / (WEEK / HOUR) as f64, None)
    };
    let mut best_resets: Vec<(String, Gain)> = usable
        .iter()
        .filter_map(|s| {
            let r = s.reading.as_ref().filter(|r| r.gifts_fresh(now_t))?;
            let gain = r
                .gifts
                .iter()
                .filter(|g| g.clears_weekly() && g.live(now) && g.usable_now)
                .filter_map(|g| gain(g, &r.windows, per_hour, now))
                .max_by(|a, b| a.percent.total_cmp(&b.percent))?;
            Some((s.account.label.clone(), gain))
        })
        .collect();
    best_resets.sort_by(|a, b| b.1.percent.total_cmp(&a.1.percent));
    let room = room(&seats, threshold);
    let full_gifts = seats.iter().map(|s| s.gifts).sum();
    let copy = |s: &Seat| Seat {
        used: s.used,
        resets_at: s.resets_at,
        gifts: s.gifts,
    };
    let mut curve = Vec::new();
    let runs_out = simulate(
        seats.iter().map(copy).collect(),
        per_hour,
        threshold,
        false,
        now,
        &mut curve,
    );
    let runs_out_with_gifts = runs_out.and(run_out(seats, per_hour, threshold, true, now));
    Some(Fleet {
        per_hour,
        measured_over,
        one_login: !harness.switches(),
        accounts: usable.len(),
        room,
        runs_out,
        full_gifts,
        runs_out_with_gifts,
        best_resets,
        curve,
    })
}

/// The estimate from the stored history; not for Codex, whose history is
/// not kept.
pub fn read(
    store: &Store,
    harness: Harness,
    statuses: &[Status],
    config: &HarnessConfig,
    now: SystemTime,
) -> Option<Fleet> {
    if harness == Harness::Codex {
        return None;
    }
    let samples = history::read(store, harness, unix_secs(now) - WEEK - 86_400);
    fleet(harness, statuses, config, &samples, now)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(at: i64, account: &str, used: f64, resets_at: i64) -> Sample {
        Sample {
            at,
            account: account.to_owned(),
            label: account.to_owned(),
            used,
            resets_at,
        }
    }

    #[test]
    fn spent_adds_rises_and_restarts_from_zero_after_a_reset() {
        let now = 10 * WEEK;
        let samples = [
            sample(now - 3 * 86_400, "a", 50.0, now + 86_400),
            sample(now - 2 * 86_400, "a", 70.0, now + 86_401),
            sample(now - 86_400, "b", 90.0, now - 3600),
            // b reset: its new week holds 10.
            sample(now - 3600, "b", 10.0, now - 3600 + WEEK),
        ];
        let (total, covered) = spent(&samples, now);
        assert_eq!(total, 20.0 + 10.0);
        assert_eq!(covered, 3 * 86_400);
    }

    #[test]
    fn spent_ignores_old_numbers_between_newer_ones() {
        let now = 10 * WEEK;
        let (old, new) = (now - 2 * 86_400, now + 5 * 86_400);
        let mut samples = vec![sample(now - 30 * 3600, "a", 20.0, old)];
        for i in 0..20 {
            let at = now - 20 * 3600 + i * 600;
            samples.push(sample(at, "a", 35.0, new));
            samples.push(sample(at + 60, "a", 30.0, new));
            samples.push(sample(at + 120, "a", 20.0, old));
        }
        assert_eq!(spent(&samples, now).0, 35.0);
        // A free reset empties the window; what comes after is new.
        samples.push(sample(now - 7200, "a", 0.0, new));
        samples.push(sample(now - 3600, "a", 4.0, new));
        assert_eq!(spent(&samples, now).0, 39.0);
    }

    #[test]
    fn runs_out_when_the_pace_beats_the_room() {
        let now = 0;
        let seats = || {
            vec![
                Seat {
                    used: 50.0,
                    resets_at: now + 5 * 86_400,
                    gifts: 1,
                },
                Seat {
                    used: 90.0,
                    resets_at: now + 6 * 86_400,
                    gifts: 0,
                },
            ]
        };
        // 47 + 7 points of room at 1 per hour: out after 54 h, within a step.
        let out = run_out(seats(), 1.0, 97.0, false, now).unwrap();
        assert!((54 * 3600..=54 * 3600 + STEP).contains(&out), "{out}");
        // A gift adds 97 more points, past the first reset at 120 h.
        assert!(run_out(seats(), 1.0, 97.0, true, now).is_none_or(|t| t > 120 * 3600));
        // A slow pace lasts the week.
        assert_eq!(run_out(seats(), 0.2, 97.0, false, now), None);
    }

    fn window(name: &str, used: f64, resets_at: i64) -> LimitWindow {
        LimitWindow {
            name: name.to_owned(),
            used_percent: used,
            resets_at,
        }
    }

    fn gift(clears: &[&str], used: &[(&str, f64)]) -> Gift {
        Gift {
            id: "g".to_owned(),
            label: "g".to_owned(),
            left: 1,
            total: 1,
            ends_at: 0,
            clears: clears.iter().map(|c| (*c).to_owned()).collect(),
            usable_now: true,
            percent_used: used.iter().map(|(k, v)| ((*k).to_owned(), *v)).collect(),
        }
    }

    #[test]
    fn a_reset_gains_only_what_the_pace_spends_before_the_week_comes_back() {
        let now = 1_000_000;
        let full = gift(
            &["five_hour", "seven_day"],
            &[("five_hour", 0.0), ("seven_day", 97.0)],
        );
        // At 7 % an hour: back in 1.5 h gains about 10, back in 3 days all 97.
        let soon = gain(&full, &[window("seven_day", 97.0, now + 90 * 60)], 7.0, now).unwrap();
        assert!((soon.percent - 10.5).abs() < 0.01, "{soon:?}");
        assert!(soon.mostly_wasted());
        let late = gain(
            &full,
            &[window("seven_day", 97.0, now + 3 * 24 * HOUR)],
            7.0,
            now,
        )
        .unwrap();
        assert_eq!(late.percent, 97.0);
        assert!(!late.mostly_wasted());
        // Fable's reset reads Fable's own weekly limit.
        let fable = gift(
            &["five_hour", "seven_day_overage_included"],
            &[("five_hour", 47.0), ("seven_day_overage_included", 70.0)],
        );
        let g = gain(
            &fable,
            &[
                window("seven_day", 97.0, now + HOUR),
                window("seven_day_fable", 70.0, now + 2 * 24 * HOUR),
            ],
            7.0,
            now,
        )
        .unwrap();
        assert_eq!((g.percent, g.back_at), (70.0, now + 2 * 24 * HOUR));
        // Only a 5-hour limit to clear gains nothing weekly.
        assert!(gain(&gift(&["five_hour"], &[("five_hour", 47.0)]), &[], 7.0, now).is_none());
    }
}
