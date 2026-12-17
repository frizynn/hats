//! Antigravity next to the other harnesses: its one account with the limits
//! of each group of models, read with a fake `agy`.

mod common;

use std::fs;

use common::{Sandbox, assert_success};
use serde_json::Value;

const SAYS: &str = r#"{"command":{"data":{"groups":[
  {"name":"Gemini Models","buckets":[
    {"id":"gemini-weekly","window":"weekly","remaining_fraction":0.83,"reset_time":"2100-01-01T00:00:00Z"},
    {"id":"gemini-5h","window":"5h","remaining_fraction":0.25,"reset_time":"2100-01-01T00:00:00Z"}]},
  {"name":"Claude and GPT models","buckets":[
    {"id":"3p-weekly","window":"weekly","remaining_fraction":1},
    {"id":"3p-5h","window":"5h","remaining_fraction":0.5,"reset_time":"2100-01-01T00:00:00Z"}]}]}}}"#;

fn installed(sb: &Sandbox) {
    let log = sb.home.join(".gemini/antigravity-cli/log");
    fs::create_dir_all(&log).unwrap();
    fs::write(
        log.join("cli-20260101_000000.log"),
        "I1 applyAuthResult: email=dana@example.com, authMethod=consumer\n",
    )
    .unwrap();
}

fn antigravity(sb: &Sandbox) -> Option<Value> {
    let doc: Value = serde_json::from_str(&sb.ok(&["list", "--json"])).unwrap();
    doc["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["harness"] == "antigravity")
        .cloned()
}

#[test]
fn a_poll_reads_each_groups_limits_and_leaves_the_mail_nowhere() {
    let sb = Sandbox::new();
    installed(&sb);
    fs::write(sb.home.join("agy-says"), SAYS).unwrap();
    assert_success(&sb.poll(), &["poll"]);

    let account = antigravity(&sb).unwrap();
    assert_eq!(account["email"], "dana@example.com");
    assert_eq!(account["current"], true);
    // The other models' limits do not fill the account.
    assert_eq!(account["usedPercent"], 75.0);
    assert_eq!(account["limits"]["windows"].as_array().unwrap().len(), 4);

    let list = sb.ok(&["list"]);
    let line = |what: &str| list.lines().find(|l| l.contains(what)).unwrap().to_owned();
    assert!(line("● default  ").contains("75%"), "{list}");
    assert!(line("Claude and GPT  ").contains("50%"), "{list}");

    // hats' own files: another one for Antigravity, so an older hats still
    // reads Claude Code's, and no mail in any.
    let state = sb.home.join(".local/state/hats");
    assert!(!state.join("limits.json").exists());
    for file in fs::read_dir(&state).unwrap().flatten() {
        let text = String::from_utf8_lossy(&fs::read(file.path()).unwrap()).into_owned();
        assert!(!text.contains("dana@"), "{:?}", file.path());
    }
}

#[test]
fn signed_out_says_how_to_sign_in_and_not_installed_shows_nothing() {
    let sb = Sandbox::new();
    assert_success(&sb.poll(), &["poll"]);
    assert_eq!(antigravity(&sb), None);

    installed(&sb);
    assert_success(&sb.poll(), &["poll"]);
    assert_eq!(antigravity(&sb).unwrap()["loginRefused"], true);
    let list = sb.ok(&["list"]);
    assert!(
        list.contains("login expired: run `agy` to sign in again"),
        "{list}"
    );

    fs::write(sb.home.join("agy-says"), SAYS).unwrap();
    assert_success(&sb.poll(), &["poll"]);
    assert_eq!(antigravity(&sb).unwrap()["loginRefused"], false);
}

#[test]
fn signing_out_hides_the_estimate_and_a_log_left_behind_goes() {
    let sb = Sandbox::new();
    installed(&sb);
    fs::write(sb.home.join("agy-says"), SAYS).unwrap();
    let state = sb.home.join(".local/state/hats");
    fs::create_dir_all(&state).unwrap();
    // Above any pid.
    let left = state.join(".antigravity-2000000000.log");
    fs::write(&left, "applyAuthResult: email=dana@example.com,").unwrap();
    assert_success(&sb.poll(), &["poll"]);
    assert!(!left.exists());

    fs::remove_file(sb.home.join("agy-says")).unwrap();
    assert_success(&sb.poll(), &["poll"]);
    let list = sb.ok(&["list"]);
    assert!(list.contains("login expired"), "{list}");
    assert!(!list.contains("room now"), "{list}");
}
