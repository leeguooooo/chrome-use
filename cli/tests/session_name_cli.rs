//! Run the real argument parser with an isolated socket and no Chrome.
#![cfg(unix)]
mod common;

use common::{text, Stub};
use serde_json::Value;
use std::fs;
use std::process::Output;

fn run(stub: &Stub, args: &[&str]) -> Output {
    stub.command(&[
        ("CHROME_USE_NO_UPDATE_CHECK", "1"),
        ("CHROME_USE_LANG", "en"),
    ])
    .args(args)
    .output()
    .unwrap()
}

fn ok(stub: &Stub, args: &[&str]) -> Value {
    let out = run(stub, args);
    assert!(out.status.success(), "{args:?}: {}", text(&out));
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn global_values_never_become_titles_or_switch_the_session() {
    for session in ["alpha", "name"] {
        let stub = Stub::start(session);
        let title = stub.sock_dir().join(format!("{session}.title"));
        let marker = stub.sock_dir().join(format!("{session}.launched"));
        fs::write(&title, "Saved").unwrap();
        fs::write(&marker, "launch").unwrap();

        let read = ok(&stub, &["session", "name", "--session", session, "--json"]);
        assert_eq!(read["name"], "Saved");
        for flag in ["--no-choosebrowser", "--remember"] {
            let reply = ok(
                &stub,
                &["--session", session, "--json", "session", "name", flag],
            );
            assert_eq!(reply["name"], "Saved");
        }
        for option in [
            ["--json", "true"],
            ["--profile", "demo"],
            ["--cdp", "9222"],
            ["--headers", r#"{"X-Demo":"fixture"}"#],
        ] {
            let args = [
                "--session",
                session,
                "--json",
                "session",
                "name",
                option[0],
                option[1],
            ];
            let reply = ok(&stub, &args);
            assert_eq!(reply["name"], "Saved", "{args:?}");
            assert_eq!(reply["label"], "✦ Saved");
            assert_eq!(fs::read_to_string(&title).unwrap(), "Saved");
            assert!(marker.exists());
            assert!(stub.sent("renameGroup").is_empty());
        }
    }
}

#[test]
fn multiword_names_and_literal_options_round_trip() {
    let stub = Stub::start("alpha");
    let set = ok(
        &stub,
        &[
            "session",
            "name",
            "查",
            "--session",
            "alpha",
            "订单",
            "--json",
        ],
    );
    assert_eq!(set["name"], "查 订单");
    assert_eq!(set["label"], "✦ 查 订单");
    assert_eq!(stub.sent("renameGroup")[0]["to"], "✦ 查 订单");

    let set = ok(
        &stub,
        &[
            "--session",
            "alpha",
            "--json",
            "session",
            "name",
            "--",
            "--clear",
            "--help",
        ],
    );
    assert_eq!(set["name"], "--clear --help");
    let literal = stub.ok(&["session", "name", "--", "--no-choosebrowser", "--remember"]);
    let reply: Value = serde_json::from_slice(&literal.stdout).unwrap();
    assert_eq!(reply["name"], "--no-choosebrowser --remember");
    let cleared = ok(
        &stub,
        &["session", "name", "--clear", "--session", "alpha", "--json"],
    );
    assert_eq!(cleared["label"], "✦ alpha");
    assert!(!stub.sock_dir().join("alpha.title").exists());
}

#[test]
fn invalid_options_and_failed_clears_report_errors_without_renaming() {
    let stub = Stub::start("alpha");
    let title = stub.sock_dir().join("alpha.title");
    fs::write(&title, "Saved").unwrap();
    for args in [["--jsno", "true"], ["--lang", "zh"], ["--clear", "new"]] {
        let out = stub.run(&["session", "name", args[0], args[1]]);
        assert!(!out.status.success(), "{}", text(&out));
        let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(reply["success"], false);
        assert_eq!(fs::read_to_string(&title).unwrap(), "Saved");
    }
    fs::remove_file(&title).unwrap();
    fs::create_dir(&title).unwrap();
    let out = stub.run(&["session", "name", "--clear"]);
    assert!(!out.status.success());
    let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reply["success"], false);
    assert!(stub.sent("renameGroup").is_empty());
}

#[test]
fn clearing_a_personal_name_preserves_the_other_sessions_project_label() {
    let stub = Stub::start("alpha");
    let dir = stub.sock_dir();
    fs::create_dir_all(dir.join("groups")).unwrap();
    fs::write(
        dir.join("groups/fixture.json"),
        r#"{"version":1,"root":"fixture","title":"Project"}"#,
    )
    .unwrap();
    for (session, title) in [("alpha", "First"), ("beta", "Second")] {
        fs::write(dir.join(format!("{session}.group")), "fixture").unwrap();
        ok(
            &stub,
            &["--session", session, "session", "name", title, "--json"],
        );
    }
    stub.clear();
    let query = ["--session", "alpha", "--json", "session", "name"];
    let clear = ["--session", "alpha", "--json", "session", "name", "--clear"];
    for args in [&clear[..], &query[..]] {
        let reply = ok(&stub, args);
        assert_eq!(reply.get("name"), Some(&Value::Null));
        assert_eq!(reply["label"], "✦ Second");
    }
    for args in [
        &["--session", "alpha", "session", "name"][..],
        &["--session", "alpha", "session", "name", "--clear"],
    ] {
        let out = run(&stub, args);
        assert!(out.status.success());
        assert!(text(&out).contains("✦ Second"), "{}", text(&out));
    }
    assert!(!dir.join("alpha.title").exists());
    assert_eq!(
        fs::read_to_string(dir.join("beta.title")).unwrap(),
        "Second"
    );
    assert!(stub.sent("renameGroup").is_empty());
}
