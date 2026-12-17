use std::fs;
use std::time::SystemTime;

use ratatui::backend::TestBackend;

use super::accounts::Prompt;
use super::*;
use crate::account::Account;
use crate::limits::{self, LimitWindow, unix_secs};

/// A terminal with a dark background, as the view sees it once asked.
const DARK: Theme = Theme {
    color: true,
    selection: Some(Color::Rgb(62, 64, 69)),
};

fn sandbox() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let store = Store {
        home: root.join("home"),
        data: root.join("data"),
        state: root.join("state"),
        config: root.join("config/hats/config.toml"),
    };
    (dir, store)
}

/// A Claude account, signed in with limits when `used` is given.
fn account(store: &Store, label: &str, used: Option<f64>) -> Account {
    let account = Account::managed(Harness::Claude, label, store).unwrap();
    account.create(store).unwrap();
    if let Some(used) = used {
        let identity = format!(
            r#"{{"oauthAccount":{{"accountUuid":"{label}","organizationUuid":"o","emailAddress":"{label}@example.com","organizationType":"claude_team","organizationName":"Acme"}}}}"#
        );
        fs::write(account.dir.join(".claude.json"), identity).unwrap();
        // Tests keep logins in files: their HOME is not the user's.
        let login = format!(r#"{{"claudeAiOauth":{{"accessToken":"t-{label}"}}}}"#);
        fs::write(account.dir.join(".credentials.json"), login).unwrap();
        let id = account.provider_id(store).unwrap().unwrap();
        let now = SystemTime::now();
        let window = |name: &str, used_percent| LimitWindow {
            name: name.to_owned(),
            used_percent,
            resets_at: unix_secs(now) + 3600,
        };
        let windows = vec![window("five_hour", used), window("seven_day", 12.0)];
        limits::save(store, &account, &id, windows, None, now).unwrap();
    }
    account
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn shift(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::SHIFT)
}

fn keys(app: &mut App, text: &str) {
    for c in text.chars() {
        app.on_key(key(KeyCode::Char(c)));
    }
}

fn render(app: &mut App, width: u16, height: u16) -> Terminal<TestBackend> {
    let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
    term.draw(|frame| app.draw(frame)).unwrap();
    term
}

fn text(app: &mut App) -> String {
    text_at(app, 100, 30)
}

fn text_at(app: &mut App, width: u16, height: u16) -> String {
    let term = render(app, width, height);
    let buffer = term.backend().buffer();
    let area = buffer.area;
    (0..area.height)
        .map(|y| {
            let row: String = (0..area.width).map(|x| buffer[(x, y)].symbol()).collect();
            row.trim_end().to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn line_with<'t>(screen: &'t str, needle: &str) -> &'t str {
    screen
        .lines()
        .find(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("no line with {needle:?} in\n{screen}"))
}

fn config(store: &Store) -> Config {
    Config::load(&store.config).unwrap()
}

#[test]
fn tabs_change_with_tab_and_digits_and_the_foot_shows_their_keys() {
    let (_dir, store) = sandbox();
    account(&store, "work", Some(42.0));
    let mut app = App::new(&store, DARK);
    let screen = text(&mut app);
    assert!(screen.starts_with(" 1 Accounts  2 Usage  3 Settings  4 Activity"));
    assert!(screen.lines().last().unwrap().contains("space disable"));

    app.on_key(key(KeyCode::Tab));
    assert_eq!(app.tab, Tab::Usage);
    app.on_key(key(KeyCode::BackTab));
    assert_eq!(app.tab, Tab::Accounts);
    app.on_key(key(KeyCode::BackTab));
    assert_eq!(app.tab, Tab::Activity);
    app.on_key(key(KeyCode::Char('3')));
    assert_eq!(app.tab, Tab::Settings);
    let foot = text(&mut app).lines().last().unwrap().to_owned();
    assert!(
        foot.contains("setting") && !foot.contains("login"),
        "{foot}"
    );
    assert_eq!(app.on_key(key(KeyCode::Char('3'))), Step::Idle);
    assert_eq!(app.on_key(key(KeyCode::Char('q'))), Step::Quit);
    assert_eq!(app.closed_by, Some("q"));
}

#[test]
fn esc_cancels_what_is_open_and_only_q_closes() {
    let (_dir, store) = sandbox();
    account(&store, "work", Some(42.0));
    let mut app = App::new(&store, DARK);
    for tab in Tab::ALL {
        app.show(tab);
        assert_eq!(app.on_key(key(KeyCode::Esc)), Step::Idle, "{tab:?}");
        assert_eq!(app.tab, tab);
    }

    setting(&mut app, Harness::Claude, "threshold");
    app.on_key(key(KeyCode::Enter));
    keys(&mut app, "5");
    assert_eq!(app.on_key(key(KeyCode::Esc)), Step::Redraw);
    assert_eq!(app.settings.edit, None);
    assert_eq!(app.on_key(key(KeyCode::Esc)), Step::Idle);

    app.show(Tab::Accounts);
    app.on_key(key(KeyCode::Char('a')));
    assert_eq!(app.on_key(key(KeyCode::Esc)), Step::Redraw);
    assert_eq!(app.accounts.prompt, None);
    app.select_label(Some("work"));
    app.on_key(key(KeyCode::Char('d')));
    assert_eq!(app.on_key(key(KeyCode::Esc)), Step::Redraw);
    assert_eq!(app.accounts.prompt, None);
    assert_eq!(app.on_key(key(KeyCode::Esc)), Step::Idle);

    assert_eq!(app.closed_by, None);
    assert_eq!(app.on_key(key(KeyCode::Char('q'))), Step::Quit);
    assert_eq!(app.closed_by, Some("q"));
    assert_eq!(config(&store), Config::default(), "nothing saved");
}

#[test]
fn accounts_show_one_line_each_and_the_selected_ones_details() {
    let (_dir, store) = sandbox();
    let work = account(&store, "work", Some(42.0));
    account(&store, "personal", None);
    let id = work.provider_id(&store).unwrap().unwrap();
    auto::choose(&store, &work, &id, SystemTime::now()).unwrap();

    let mut app = App::new(&store, DARK);
    let screen = text(&mut app);
    assert!(
        line_with(&screen, "Claude Code 2").contains("every session runs on ● work"),
        "{screen}"
    );
    assert!(screen.contains("Auto: at 90 % of either limit"));
    let row = line_with(&screen, "▌ ● work");
    for part in ["▰▰", " 42% ", " 12% ", "just now"] {
        assert!(row.contains(part), "{part:?} in {row}");
    }
    assert!(line_with(&screen, "personal").contains("not signed in: press l to sign in"));
    // The details of the selected account, under the list.
    assert!(line_with(&screen, "Mail").contains("work@example.com"));
    assert!(line_with(&screen, "Organization").contains("Acme"));
    assert!(line_with(&screen, "Resets").contains("5-hour 42 % until"));
    assert!(line_with(&screen, "Last change").contains("default → work: you chose it"));
    assert!(!screen.contains("CODEX"), "one harness at a time");

    app.on_key(key(KeyCode::Right));
    let screen = text(&mut app);
    assert!(screen.contains("No codex accounts yet"), "{screen}");
    assert!(screen.lines().last().unwrap().contains("←→ claude"));
}

#[test]
fn a_model_limit_and_gifted_resets_show_and_outlive_the_status_line() {
    let (_dir, store) = sandbox();
    let work = account(&store, "work", Some(42.0));
    let id = work.provider_id(&store).unwrap().unwrap();
    auto::choose(&store, &work, &id, SystemTime::now()).unwrap();
    let now = SystemTime::now();
    let at = |hours: i64| unix_secs(now) + hours * 3600;
    let window = |name: &str, used_percent, resets_at| LimitWindow {
        name: name.to_owned(),
        used_percent,
        resets_at,
    };
    let gift = limits::Gift {
        id: "full-reset-2611".to_owned(),
        label: "One full limit reset".to_owned(),
        left: 1,
        total: 1,
        ends_at: at(24 * 20),
        clears: vec!["five_hour".to_owned(), "seven_day".to_owned()],
        usable_now: true,
        percent_used: Default::default(),
    };
    // What a poll reads from the provider.
    let polled = vec![
        window("five_hour", 42.0, at(1)),
        window("seven_day", 50.0, at(24 * 3)),
        window("seven_day_fable", 99.0, at(24 * 3)),
    ];
    limits::save(&store, &work, &id, polled, Some(vec![gift]), now).unwrap();
    // The status line knows only two windows and no gifts.
    let repaint = vec![
        window("five_hour", 43.0, at(1)),
        window("seven_day", 50.0, at(24 * 3)),
    ];
    limits::save(&store, &work, &id, repaint, None, now).unwrap();

    let mut app = App::new(&store, DARK);
    let screen = text_at(&mut app, 160, 50);
    assert!(line_with(&screen, "ACCOUNT").contains("FABLE"), "{screen}");
    assert!(line_with(&screen, "▌ ● work").contains(" 99%"), "{screen}");
    assert!(line_with(&screen, "Model limit").contains("Fable weekly 99 % until"));
    assert!(line_with(&screen, "Free resets").contains("1 full reset (use by"));
    assert!(
        line_with(&screen, "Pace").contains("% a day this week"),
        "{screen}"
    );
    // The estimate sits at the bottom, with its chart over the next 7 days.
    assert!(
        line_with(&screen, "Next 7 days").starts_with("─"),
        "{screen}"
    );
    assert!(line_with(&screen, "Spends").contains("accounts a week"));
    assert!(line_with(&screen, "Lasts").contains("the whole week"));
    assert!(line_with(&screen, "  now ").contains("Thu") || screen.contains(" now "));
    // A full Fable limit alone does not count the account as full.
    let statuses = auto::statuses(&store, Harness::Claude, &config(&store).claude).unwrap();
    let work = statuses.iter().find(|s| s.account.label == "work").unwrap();
    assert_eq!(work.used(now), Some(50.0));
}

#[test]
fn a_free_reset_asks_twice_and_any_other_key_keeps_it() {
    let (_dir, store) = sandbox();
    let work = account(&store, "work", Some(42.0));
    let id = work.provider_id(&store).unwrap().unwrap();
    let now = SystemTime::now();
    let gift = |id: &str, clears: &[&str]| limits::Gift {
        id: id.to_owned(),
        label: id.to_owned(),
        left: 1,
        total: 1,
        ends_at: unix_secs(now) + 86_400 * 20,
        clears: clears.iter().map(|c| (*c).to_owned()).collect(),
        usable_now: true,
        percent_used: Default::default(),
    };
    let windows = vec![LimitWindow {
        name: "seven_day".to_owned(),
        used_percent: 97.0,
        resets_at: unix_secs(now) + 3600,
    }];
    let gifts = vec![
        gift("full", &["five_hour", "seven_day"]),
        gift("fable", &["five_hour", "seven_day_overage_included"]),
    ];
    limits::save(&store, &work, &id, windows, Some(gifts), now).unwrap();

    let mut app = App::new(&store, DARK);
    assert!(
        text(&mut app)
            .lines()
            .last()
            .unwrap()
            .contains("f free reset")
    );
    app.on_key(key(KeyCode::Char('f')));
    // Each one on its own line, whole on a narrow screen.
    let screen = text_at(&mut app, 80, 24);
    assert!(screen.contains("Which free reset of 'work'?"), "{screen}");
    assert!(screen.contains("\n1 full reset (use by"), "{screen}");
    assert!(screen.contains("\n2 Fable reset (use by"), "{screen}");
    app.on_key(key(KeyCode::Char('1')));
    assert!(text_at(&mut app, 80, 24).contains("y/n"));
    let screen = text_at(&mut app, 160, 40);
    assert!(line_with(&screen, "Use work's full reset now?").contains("5-hour and weekly"));
    app.on_key(key(KeyCode::Char('y')));
    let screen = text_at(&mut app, 160, 40);
    assert!(line_with(&screen, "Sure? This spends it for good").contains("keeps 0 resets"));
    // Anything but y at the last step keeps it, and nothing was sent.
    app.on_key(key(KeyCode::Char('n')));
    let screen = text_at(&mut app, 160, 40);
    assert!(screen.contains("Kept work's full reset."), "{screen}");
    assert!(!screen.contains("Sure?"));
}

#[test]
fn f_shows_only_on_an_account_with_a_reset_to_use() {
    let (_dir, store) = sandbox();
    account(&store, "work", Some(42.0));
    let mut app = App::new(&store, DARK);
    let screen = text(&mut app);
    assert!(
        !screen.lines().last().unwrap().contains("free reset"),
        "{screen}"
    );
    app.on_key(key(KeyCode::Char('f')));
    assert!(text(&mut app).contains("'work' has no free reset to use now."));
}

#[test]
fn f_hides_a_reset_that_would_clear_nothing() {
    let (_dir, store) = sandbox();
    let work = account(&store, "work", Some(42.0));
    let id = work.provider_id(&store).unwrap().unwrap();
    let now = SystemTime::now();
    // A Fable reset on an account that used neither Fable nor its 5 hours,
    // as the provider lists it (measured 2026-12-02).
    let fable = limits::Gift {
        id: "fable".to_owned(),
        label: "fable".to_owned(),
        left: 1,
        total: 1,
        ends_at: unix_secs(now) + 86_400 * 20,
        clears: vec![
            "five_hour".to_owned(),
            "seven_day_overage_included".to_owned(),
        ],
        usable_now: true,
        percent_used: [
            ("five_hour".to_owned(), 0.0),
            ("seven_day".to_owned(), 97.0),
            ("seven_day_overage_included".to_owned(), 0.0),
        ]
        .into(),
    };
    let windows = vec![LimitWindow {
        name: "seven_day".to_owned(),
        used_percent: 97.0,
        resets_at: unix_secs(now) + 3600,
    }];
    limits::save(&store, &work, &id, windows, Some(vec![fable]), now).unwrap();

    let mut app = App::new(&store, DARK);
    let screen = text_at(&mut app, 160, 40);
    assert!(
        !screen.lines().last().unwrap().contains("free reset"),
        "{screen}"
    );
    assert!(
        line_with(&screen, "Free resets").contains("nothing to clear now"),
        "{screen}"
    );
    app.on_key(key(KeyCode::Char('f')));
    assert!(text(&mut app).contains("'work' has no free reset to use now."));
}

#[test]
fn f_waits_when_the_resets_were_not_checked_lately() {
    let (_dir, store) = sandbox();
    let work = account(&store, "work", Some(42.0));
    let id = work.provider_id(&store).unwrap().unwrap();
    let now = SystemTime::now();
    let then = now - std::time::Duration::from_secs(6 * 60);
    let gift = limits::Gift {
        id: "full".to_owned(),
        label: "full".to_owned(),
        left: 1,
        total: 1,
        ends_at: unix_secs(now) + 86_400 * 20,
        clears: vec!["five_hour".to_owned(), "seven_day".to_owned()],
        usable_now: true,
        percent_used: Default::default(),
    };
    let weekly = |used: f64| {
        vec![LimitWindow {
            name: "seven_day".to_owned(),
            used_percent: used,
            resets_at: unix_secs(now) + 86_400,
        }]
    };
    // A poll listed the reset 6 minutes ago; since then only the status line
    // read the windows, as when the provider answers 429.
    limits::save(&store, &work, &id, weekly(90.0), Some(vec![gift]), then).unwrap();
    limits::save(&store, &work, &id, weekly(95.0), None, now).unwrap();

    let mut app = App::new(&store, DARK);
    let screen = text_at(&mut app, 200, 40);
    assert!(
        !screen.lines().last().unwrap().contains("free reset"),
        "{screen}"
    );
    assert!(
        line_with(&screen, "Free resets").contains("f waits for a newer check"),
        "{screen}"
    );
    app.on_key(key(KeyCode::Char('f')));
    assert!(text(&mut app).contains("were not checked in the last minutes"));
}

#[test]
fn the_selected_row_keeps_its_colors_on_a_background() {
    let (_dir, store) = sandbox();
    account(&store, "work", Some(95.0));
    account(&store, "side", Some(10.0));
    let mut app = App::new(&store, DARK);
    app.select_label(Some("work"));
    // Wide, so who it is has its column, dim on the other rows.
    let term = render(&mut app, 140, 30);
    let buffer = term.backend().buffer();
    let y = (0..30)
        .find(|&y| {
            (0..140)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .contains(" work ")
        })
        .unwrap();
    let cells: Vec<_> = (0..140).map(|x| &buffer[(x, y)]).collect();
    assert!(
        cells.iter().all(|c| !c.modifier.contains(Modifier::DIM)),
        "nothing dim on the selected row"
    );
    assert!(
        cells.iter().all(|c| c.bg == Color::Rgb(62, 64, 69)),
        "the whole row"
    );
    assert!(
        cells
            .iter()
            .all(|c| !c.modifier.contains(Modifier::REVERSED))
    );
    assert!(cells.iter().all(|c| c.modifier.contains(Modifier::BOLD)));
    assert!(
        cells.iter().any(|c| c.fg == Color::Red),
        "the bar past 90 % stays red"
    );
    assert_eq!(cells[0].fg, Color::Cyan, "the mark");

    // A terminal that did not say its background: mark and bold only.
    let mut app = App::new(
        &store,
        Theme {
            selection: None,
            ..DARK
        },
    );
    let term = render(&mut app, 100, 30);
    assert!(
        term.backend()
            .buffer()
            .content()
            .iter()
            .all(|c| c.bg == Color::Reset)
    );
}

#[test]
fn space_disables_and_enables_an_account_and_enter_still_uses_it() {
    let (_dir, store) = sandbox();
    account(&store, "work", Some(10.0));
    account(&store, "side", Some(10.0));
    let mut app = App::new(&store, DARK);
    app.select_label(Some("side"));

    app.on_key(key(KeyCode::Char(' ')));
    assert_eq!(config(&store).claude.disabled, ["side"]);
    let screen = text(&mut app);
    assert!(
        line_with(&screen, "▌   side").contains("side disabled"),
        "{screen}"
    );
    assert!(line_with(&screen, "Auto switch").contains("disabled: never moves here"));
    assert!(screen.lines().last().unwrap().contains("space enable"));

    // Every other account disabled: auto mode says it cannot move.
    app.select_label(Some("work"));
    app.on_key(key(KeyCode::Char(' ')));
    assert!(
        text(&mut app).contains("Nothing to move to"),
        "{}",
        text(&mut app)
    );

    app.select_label(Some("side"));
    app.on_key(key(KeyCode::Enter));
    assert_eq!(store.current(Harness::Claude).unwrap().label, "side");
    let message = app.message.as_ref().unwrap();
    assert!(
        message.error && message.text.contains("'side' is disabled"),
        "{}",
        message.text
    );

    app.on_key(key(KeyCode::Char(' ')));
    assert_eq!(config(&store).claude.disabled, ["work"]);
}

#[test]
fn space_on_the_account_in_use_moves_to_another() {
    let (_dir, store) = sandbox();
    let work = account(&store, "work", Some(10.0));
    account(&store, "side", Some(20.0));
    let id = work.provider_id(&store).unwrap().unwrap();
    auto::choose(&store, &work, &id, SystemTime::now()).unwrap();
    // Auto mode is the default.
    let mut app = App::new(&store, DARK);
    app.select_label(Some("work"));

    app.on_key(key(KeyCode::Char(' ')));
    assert_eq!(store.current(Harness::Claude).unwrap().label, "side");
    let message = app.message.as_ref().unwrap();
    assert!(message.text.contains("moved to 'side'"), "{}", message.text);
}

#[test]
fn shift_arrows_reorder_and_save_the_order() {
    let (_dir, store) = sandbox();
    for label in ["a", "x", "y"] {
        account(&store, label, None);
    }
    let mut app = App::new(&store, DARK);
    let labels = |app: &App| -> Vec<String> {
        app.groups[0]
            .statuses
            .iter()
            .map(|s| s.account.label.clone())
            .collect()
    };
    // Claude Code's own directory holds no login of its own: not listed.
    assert_eq!(labels(&app), ["a", "x", "y"]);
    app.select_label(Some("x"));
    app.on_key(shift(KeyCode::Up));
    assert_eq!(config(&store).claude.order, ["x", "a", "y"]);
    assert_eq!(labels(&app), ["x", "a", "y"]);
    assert_eq!(app.selected_status().unwrap().account.label, "x");
    app.on_key(key(KeyCode::Char('J')));
    assert_eq!(config(&store).claude.order, ["a", "x", "y"]);
    app.on_key(shift(KeyCode::Down));
    assert_eq!(config(&store).claude.order, ["a", "y", "x"]);
    app.on_key(shift(KeyCode::Down));
    assert_eq!(config(&store).claude.order, ["a", "y", "x"], "already last");
}

#[test]
fn the_cli_actions_and_their_prompts() {
    let (_dir, store) = sandbox();
    account(&store, "work", Some(10.0));
    account(&store, "personal", None);
    let mut app = App::new(&store, DARK);
    let child = |action, label: &str| {
        Step::Run(Child {
            action,
            harness: Harness::Claude,
            label: label.to_owned(),
        })
    };
    app.select_label(Some("personal"));
    app.on_key(key(KeyCode::Enter));
    assert!(app.message.as_ref().unwrap().text.contains("not signed in"));
    app.select_label(Some("work"));
    assert_eq!(
        app.on_key(key(KeyCode::Char('l'))),
        child(Action::Login, "work")
    );
    app.on_key(key(KeyCode::Char('d')));
    assert_eq!(app.accounts.prompt, Some(Prompt::Remove("work".to_owned())));
    assert!(text(&mut app).contains("Remove 'work'? It signs out"));
    assert_eq!(app.on_key(key(KeyCode::Char('n'))), Step::Redraw);
    app.on_key(key(KeyCode::Char('d')));
    assert_eq!(
        app.on_key(key(KeyCode::Char('y'))),
        child(Action::Remove, "work")
    );
    app.on_key(key(KeyCode::Char('a')));
    // A prompt takes every key: digits and q do not change tab or quit.
    keys(&mut app, "q2x");
    app.on_key(key(KeyCode::Backspace));
    assert!(text(&mut app).contains("New claude account label: q2"));
    assert_eq!(app.tab, Tab::Accounts);
    assert_eq!(app.on_key(key(KeyCode::Enter)), child(Action::Add, "q2"));
}

/// Selects the row of `key` in the Settings tab.
fn setting(app: &mut App, harness: Harness, name: &str) {
    app.show(Tab::Settings);
    let all = super::settings::keys();
    app.settings.row = all.iter().position(|k| *k == (harness, name)).unwrap();
}

#[test]
fn settings_change_in_place_and_are_saved_at_once() {
    let (_dir, store) = sandbox();
    account(&store, "work", None);
    let mut app = App::new(&store, DARK);
    let screen = {
        app.on_key(key(KeyCode::Char('3')));
        text_at(&mut app, 140, 40)
    };
    assert!(line_with(&screen, "mode").contains("‹ auto ›"), "{screen}");
    assert!(line_with(&screen, "close_idle").contains("32h"));
    assert!(
        line_with(&screen, "close_idle").contains("close a `hats run` session unused"),
        "each with its help when wide: {screen}"
    );
    assert!(screen.contains("CODEX"));
    assert!(line_with(&screen, "config").contains("config/hats/config.toml"));
    assert!(line_with(&screen, "hats setup").contains("not applied"));

    app.on_key(key(KeyCode::Right));
    assert_eq!(config(&store).claude.mode, crate::config::Mode::Manual);
    assert!(
        app.message
            .as_ref()
            .unwrap()
            .text
            .contains("Saved claude.mode = manual")
    );

    setting(&mut app, Harness::Claude, "threshold");
    app.on_key(key(KeyCode::Right));
    assert_eq!(config(&store).claude.threshold, 91);
    app.on_key(shift(KeyCode::Left));
    assert_eq!(config(&store).claude.threshold, 86);
    // Enter opens the value to type; enter again saves it.
    app.on_key(key(KeyCode::Enter));
    app.on_key(key(KeyCode::Backspace));
    app.on_key(key(KeyCode::Backspace));
    keys(&mut app, "75");
    assert_eq!(app.settings.edit.as_deref(), Some("75"));
    assert!(line_with(&text(&mut app), "threshold").contains("75"));
    app.on_key(key(KeyCode::Enter));
    assert_eq!(config(&store).claude.threshold, 75);
    assert!(text(&mut app).contains("Auto: at 75 %") || app.tab == Tab::Settings);

    setting(&mut app, Harness::Claude, "close_idle");
    app.on_key(key(KeyCode::Right));
    assert_eq!(config(&store).close_idle.unwrap().as_secs(), 33 * 3600);
    app.on_key(key(KeyCode::Enter));
    for _ in 0..3 {
        app.on_key(key(KeyCode::Backspace));
    }
    keys(&mut app, "90m");
    app.on_key(key(KeyCode::Enter));
    assert_eq!(config(&store).close_idle.unwrap().as_secs(), 90 * 60);
    assert!(
        app.message
            .as_ref()
            .unwrap()
            .text
            .contains("close_idle = 90m")
    );

    setting(&mut app, Harness::Codex, "strategy");
    app.on_key(key(KeyCode::Left));
    assert_eq!(config(&store).codex.strategy, crate::config::Strategy::Next);
    assert_eq!(
        config(&store).claude.strategy,
        crate::config::Strategy::Headroom
    );
    let text = fs::read_to_string(&store.config).unwrap();
    assert!(text.contains("# Percent of the 5-hour"), "comments kept");
}

#[test]
fn digits_change_tab_even_on_a_number_and_enter_opens_its_edit() {
    let (_dir, store) = sandbox();
    account(&store, "work", None);
    let mut app = App::new(&store, DARK);
    for name in ["threshold", "close_idle"] {
        setting(&mut app, Harness::Claude, name);
        app.on_key(key(KeyCode::Char('4')));
        assert_eq!(app.tab, Tab::Activity, "on {name}");
        assert_eq!(app.settings.edit, None, "on {name}");
    }
    assert_eq!(
        config(&store),
        Config::default(),
        "nothing typed into a value"
    );

    // In the edit that enter opens, digits are the value.
    setting(&mut app, Harness::Claude, "threshold");
    app.on_key(key(KeyCode::Enter));
    app.on_key(key(KeyCode::Backspace));
    app.on_key(key(KeyCode::Backspace));
    keys(&mut app, "42");
    assert_eq!(app.tab, Tab::Settings);
    app.on_key(key(KeyCode::Enter));
    assert_eq!(config(&store).claude.threshold, 42);
}

#[test]
fn an_invalid_value_is_refused_with_its_reason_and_left_to_fix() {
    let (_dir, store) = sandbox();
    account(&store, "work", None);
    let mut app = App::new(&store, DARK);
    setting(&mut app, Harness::Claude, "threshold");
    app.on_key(key(KeyCode::Enter));
    app.on_key(key(KeyCode::Backspace));
    app.on_key(key(KeyCode::Backspace));
    keys(&mut app, "150");
    app.on_key(key(KeyCode::Enter));
    let message = app.message.as_ref().unwrap();
    assert!(message.error, "{}", message.text);
    assert!(
        message.text.contains("from 1 to 100, got '150'"),
        "{}",
        message.text
    );
    assert_eq!(
        app.settings.edit.as_deref(),
        Some("150"),
        "still open to fix"
    );
    assert!(text(&mut app).contains("Not saved: threshold must be"));
    assert!(!store.config.exists(), "nothing written");

    // Esc leaves the old value.
    app.on_key(key(KeyCode::Esc));
    assert_eq!(app.settings.edit, None);
    assert_eq!(app.tab, Tab::Settings);

    setting(&mut app, Harness::Claude, "close_idle");
    app.on_key(key(KeyCode::Enter));
    keys(&mut app, "x");
    app.on_key(key(KeyCode::Enter));
    assert!(
        app.message
            .as_ref()
            .unwrap()
            .text
            .contains("close_idle must be")
    );
    app.on_key(key(KeyCode::Esc));

    setting(&mut app, Harness::Claude, "disabled");
    app.on_key(key(KeyCode::Enter));
    keys(&mut app, "../x");
    app.on_key(key(KeyCode::Enter));
    assert!(app.message.as_ref().unwrap().text.contains("invalid label"));
    assert_eq!(config(&store), Config::default());
}

#[test]
fn usage_scans_on_its_own_thread_and_sums_per_account() {
    let (_dir, store) = sandbox();
    let work = account(&store, "work", Some(10.0));
    let id = work.provider_id(&store).unwrap().unwrap();
    // A session of 'work' today with one priced request.
    let now = SystemTime::now();
    let at = registry::utc_millis(now);
    store.ensure_state().unwrap();
    fs::write(
        store.registry(),
        format!(
            r#"{{"v":1,"at":"{at}","harness":"claude","account":"{id}","label":"work","configDir":"{}","session":"s1"}}"#,
            work.dir.display()
        ) + "\n",
    )
    .unwrap();
    let project = store.home.join(".claude/projects/-src-demo");
    fs::create_dir_all(&project).unwrap();
    fs::write(
        project.join("s1.jsonl"),
        format!(
            r#"{{"parentUuid":null,"isSidechain":false,"message":{{"model":"claude-opus-5-5","id":"m1","type":"message","role":"assistant","content":[],"stop_reason":null,"usage":{{"input_tokens":1000000,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":0}}}},"requestId":"r1","type":"assistant","uuid":"u1","timestamp":"{at}","cwd":"/src/demo","sessionId":"s1","version":"2.1.0"}}"#
        ) + "\n",
    )
    .unwrap();

    let mut app = App::new(&store, DARK);
    app.on_key(key(KeyCode::Char('2')));
    assert!(text(&mut app).contains("scanning…"));
    app.usage.wait();
    let screen = text_at(&mut app, 140, 40);
    assert!(screen.contains("not what a plan charges"), "{screen}");
    // One million input tokens of Opus 5.5 at $4.
    assert!(line_with(&screen, "Total").contains("$4.00"), "{screen}");
    assert!(line_with(&screen, "claude work").contains("$4.00"));
    assert!(line_with(&screen, "Opus 5.5").contains("$4.00"));
    assert!(line_with(&screen, "demo").contains("$4.00"));

    app.on_key(key(KeyCode::Right));
    let screen = text_at(&mut app, 140, 40);
    assert!(screen.contains("‹ claude work ›"), "{screen}");
    assert!(!screen.contains("BY ACCOUNT"), "one account needs no split");
    assert!(
        screen.lines().last().unwrap().contains("esc all"),
        "{screen}"
    );
    // Esc drops the filter, and only the filter.
    assert_eq!(app.on_key(key(KeyCode::Esc)), Step::Redraw);
    let screen = text_at(&mut app, 140, 40);
    assert!(screen.contains("‹ all accounts ›"), "{screen}");
    assert!(!screen.lines().last().unwrap().contains("esc"), "{screen}");
    assert_eq!(app.on_key(key(KeyCode::Esc)), Step::Idle);
}

#[test]
fn activity_lists_changes_and_closes_newest_first() {
    let (_dir, store) = sandbox();
    let work = account(&store, "work", Some(10.0));
    let id = work.provider_id(&store).unwrap().unwrap();
    auto::choose(
        &store,
        &work,
        &id,
        SystemTime::now() - Duration::from_secs(600),
    )
    .unwrap();
    let close = format!(
        r#"{{"v":1,"at":"{}","harness":"claude","session":"s","label":"work","idle":"32h","cwd":"/src/app"}}"#,
        registry::utc_millis(SystemTime::now())
    );
    fs::write(store.state.join("closes.jsonl"), close + "\nnot json\n").unwrap();
    let mut app = App::new(&store, DARK);
    app.on_key(key(KeyCode::Char('4')));
    let screen = text(&mut app);
    let lines: Vec<&str> = screen.lines().skip(2).take(2).collect();
    assert!(
        lines[0].contains("closed a session on work after 32h unused · app"),
        "{screen}"
    );
    assert!(
        lines[1].contains("default → work: you chose it"),
        "{screen}"
    );
}

#[test]
fn every_tab_fits_80_columns_and_24_rows() {
    let (_dir, store) = sandbox();
    account(&store, "work", Some(42.0));
    account(&store, "personal", None);
    let mut app = App::new(&store, DARK);
    for tab in ["1", "2", "3", "4"] {
        keys(&mut app, tab);
        let screen = text_at(&mut app, 80, 24);
        let foot = screen.lines().last().unwrap();
        // The foot is whole: its last key is not cut.
        assert!(
            ["remove", "scan again", "type a value", "newest/oldest"]
                .iter()
                .any(|end| foot.ends_with(end)),
            "{foot}"
        );
    }
}

#[test]
fn no_color_draws_without_colors() {
    let (_dir, store) = sandbox();
    account(&store, "work", Some(95.0));
    let colors = |theme: Theme| {
        let mut app = App::new(&store, theme);
        let term = render(&mut app, 100, 30);
        term.backend()
            .buffer()
            .content()
            .iter()
            .filter(|cell| cell.fg != Color::Reset || cell.bg != Color::Reset)
            .count()
    };
    assert!(colors(DARK) > 0);
    assert_eq!(colors(Theme::PLAIN), 0);
}

#[test]
fn an_expired_login_shows_on_its_row_and_in_its_details() {
    let (_dir, store) = sandbox();
    let work = account(&store, "work", Some(10.0));
    let side = account(&store, "side", Some(0.0));
    let id = work.provider_id(&store).unwrap().unwrap();
    auto::choose(&store, &work, &id, SystemTime::now()).unwrap();
    let side_id = side.provider_id(&store).unwrap().unwrap();
    limits::mark_refused(&store, &side, &side_id, SystemTime::now()).unwrap();

    let mut app = App::new(&store, DARK);
    app.select_label(Some("side"));
    let screen = text(&mut app);
    let row = line_with(&screen, "side  ");
    assert!(
        row.contains("login expired: press l to sign in again"),
        "{screen}"
    );
    assert!(!row.contains('%'), "{row}");
    assert!(
        line_with(&screen, "Login").contains("press l to sign in again"),
        "{screen}"
    );
    // `work` has nowhere else to go.
    assert!(screen.contains("Nothing to move to"), "{screen}");

    // Red, like a spent account.
    let term = render(&mut app, 100, 30);
    let buffer = term.backend().buffer();
    let y = (0..30)
        .find(|&y| {
            (0..100)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .contains("login expired: press l")
        })
        .unwrap();
    assert!((0..100).any(|x| buffer[(x, y)].fg == Color::Red));
    let y = (0..30)
        .find(|&y| {
            (0..100)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .contains(" Login ")
        })
        .unwrap();
    assert!(
        (0..100).any(|x| buffer[(x, y)].fg == Color::Red),
        "details too"
    );

    // Signed in again with l: no longer shown as expired.
    let login = || Child {
        action: Action::Login,
        harness: Harness::Claude,
        label: "side".to_owned(),
    };
    assert_eq!(app.on_key(key(KeyCode::Char('l'))), Step::Run(login()));
    app.finish(&login(), Ok(()));
    let screen = text(&mut app);
    assert!(!screen.contains("expired"), "{screen}");
    assert!(app.message.as_ref().unwrap().text.contains("is signed in"));
}

#[test]
fn antigravity_has_its_own_place_once_used_and_nothing_to_switch() {
    let (_dir, store) = sandbox();
    account(&store, "work", Some(42.0));
    let mut app = App::new(&store, DARK);
    assert!(!text(&mut app).contains("Antigravity"));
    // Without it, the arrows go between the other two.
    app.on_key(key(KeyCode::Left));
    assert_eq!(app.harness(), Harness::Codex);
    app.on_key(key(KeyCode::Right));
    assert_eq!(app.harness(), Harness::Claude);

    let agy = Account::default_for(Harness::Antigravity, &store);
    fs::create_dir_all(agy.dir.join("log")).unwrap();
    fs::write(
        agy.dir.join("log/cli-1.log"),
        "applyAuthResult: email=dana@example.com, x",
    )
    .unwrap();
    let id = agy.provider_id(&store).unwrap().unwrap();
    let now = SystemTime::now();
    let window = |name: &str, used_percent| LimitWindow {
        name: name.to_owned(),
        used_percent,
        resets_at: unix_secs(now) + 3600,
    };
    let windows = vec![
        window("five_hour", 24.0),
        window("seven_day", 17.0),
        window("five_hour:Claude and GPT", 5.0),
        window("seven_day:Claude and GPT", 6.0),
    ];
    limits::save(&store, &agy, &id, windows, None, now).unwrap();
    app.reload();
    app.on_key(key(KeyCode::Left));
    assert_eq!(app.harness(), Harness::Antigravity);
    let screen = text(&mut app);
    assert!(
        line_with(&screen, "● default  ").contains("24%"),
        "{screen}"
    );
    assert!(line_with(&screen, "Mail").contains("dana@example.com"));
    let apart = line_with(&screen, "Claude and GPT:");
    assert!(apart.contains("5 %") && apart.contains("6 %"), "{apart}");
    assert!(!screen.contains("Auto switch"), "{screen}");
    // Its week began just over six days ago: 17 % in that time.
    let tall = text_at(&mut app, 110, 40);
    assert!(line_with(&tall, "Next 7 days").starts_with("─"), "{tall}");
    assert!(line_with(&tall, "Spends").contains("2 % of the weekly limit a day"));
    assert!(line_with(&tall, "Room now").contains("83 %"));
    assert!(tall.contains("100│") && tall.contains("now"), "{tall}");
    let foot = screen.lines().last().unwrap();
    assert!(foot.contains("claude") && !foot.contains("login"), "{foot}");
    for c in ['l', 'a', 'd', ' '] {
        assert_eq!(app.on_key(key(KeyCode::Char(c))), Step::Redraw);
        assert!(text(&mut app).contains("run `agy`"));
    }
}
