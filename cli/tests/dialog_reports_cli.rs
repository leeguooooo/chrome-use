//! Dialog reports (`dialogsHandled`) on replies the CLI answers with output
//! of its own, through the real binary and a stub daemon (no browser): the
//! reply that asked for an interactive confirmation, and `teach stop`.
#![cfg(unix)]
mod common;
use common::{text, Stub};
use serde_json::{json, Value};
use std::io::Write;
use std::process::{Output, Stdio};

fn alert(message: &str) -> Value {
    json!({ "type": "alert", "message": message, "url": "https://shop.test/" })
}

/// A click held for confirmation after an alert, and a reply to the answer
/// that reports one more.
fn gated(cmd: &Value) -> Value {
    match cmd["action"].as_str() {
        Some("click") => json!({ "success": true, "data": {
            "confirmation_required": true,
            "confirmation_id": "c1",
            "category": "payment",
            "description": "Click Pay",
            "dialogsHandled": [alert("Before asking")],
        } }),
        Some("confirm") => json!({ "success": true, "data": {
            "clicked": "#pay",
            "dialogsHandled": [alert("After the answer")],
        } }),
        Some("deny") => json!({ "success": true, "data": {
            "denied": true,
            "dialogsHandled": [alert("After the answer")],
        } }),
        _ => json!({ "success": true, "data": {} }),
    }
}

/// A terminal for the CLI's stdin, its input holding `answer`: the prompt
/// reads an answer only from a terminal. The first file is the terminal's
/// other end, to keep open until the CLI has exited.
fn terminal_with(answer: &str) -> (std::fs::File, std::fs::File) {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::FromRawFd;
    // SAFETY: POSIX pseudo-terminal calls on a descriptor owned here, which
    // the `File` closes; the name is copied before another call can reuse it.
    let (other_end, path) = unsafe {
        let fd = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
        assert!(fd >= 0, "posix_openpt: {}", std::io::Error::last_os_error());
        let other_end = std::fs::File::from_raw_fd(fd);
        assert_eq!(libc::grantpt(fd), 0, "grantpt");
        assert_eq!(libc::unlockpt(fd), 0, "unlockpt");
        let name = libc::ptsname(fd);
        assert!(!name.is_null(), "ptsname");
        let path = std::ffi::CStr::from_ptr(name)
            .to_string_lossy()
            .into_owned();
        (other_end, path)
    };
    let terminal = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(path)
        .unwrap();
    (&other_end).write_all(answer.as_bytes()).unwrap();
    (other_end, terminal)
}

/// Where the first stderr line containing `needle` is.
fn line_of(out: &Output, needle: &str) -> Option<usize> {
    String::from_utf8_lossy(&out.stderr)
        .lines()
        .position(|l| l.contains(needle))
}

/// With `--confirm-interactive` the reply that asked is not printed: the
/// reply to the answer is, and it reports the alert the first one did,
/// before its own. A refusal lists both before `Action denied`.
#[test]
fn an_interactive_confirmation_reports_the_dialogs_of_both_replies() {
    let stub = Stub::start_with("dialogs-confirm", gated);
    let run = |stdin: Stdio| {
        stub.command(&[])
            .args(["--session", stub.session(), "--confirm-interactive"])
            .args(["click", "#pay"])
            .stdin(stdin)
            .output()
            .expect("run chrome-use")
    };
    let (other_end, terminal) = terminal_with("y\n");
    let approved = run(Stdio::from(terminal));
    drop(other_end);
    let refused = run(Stdio::null());
    for (out, code, last) in [(&approved, 0, None), (&refused, 1, Some("Action denied"))] {
        let text = text(out);
        assert_eq!(out.status.code(), Some(code), "{text}");
        let before = line_of(out, "alert dialog accepted: \"Before asking\"");
        let after = line_of(out, "alert dialog accepted: \"After the answer\"");
        assert!(before.is_some() && before < after, "{text}");
        if let Some(last) = last {
            assert!(after < line_of(out, last), "{text}");
        }
    }
    assert_eq!(stub.sent("confirm").len(), 1);
    assert_eq!(stub.sent("deny").len(), 1);
}

/// The reply to `teach stop`: a recording of one click, after an alert.
fn recorded(cmd: &Value) -> Value {
    teach_stop_reply(cmd, true)
}

/// [`recorded`] with no step, which `teach stop` cannot compile.
fn nothing_recorded(cmd: &Value) -> Value {
    teach_stop_reply(cmd, false)
}

fn teach_stop_reply(cmd: &Value, clicked: bool) -> Value {
    if cmd["action"] != "teach_stop" {
        return json!({ "success": true, "data": {} });
    }
    let events = if clicked {
        json!([{ "t": "click", "ts": 1, "loc": {
            "role": "button",
            "name": "Submit",
            "css": "form > button",
            "stable": false,
            "nameUnique": true,
            "tag": "button",
        } }])
    } else {
        json!([])
    };
    json!({ "success": true, "data": {
        "name": "flow",
        "recording": { "startUrl": "https://shop.test/form", "events": events },
        "dialogsHandled": [alert("Saved")],
    } })
}

/// `teach stop` prints a summary of its own, or the program with `--print`.
/// With `--json` the summary carries the alert the reply reported, also
/// when the recording cannot be compiled, and `--print` lists it on stderr.
#[test]
fn teach_stop_keeps_the_dialogs_its_reply_reported() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("flow.json");
    let saved = Stub::start_with("dialogs-teach", recorded);
    let written = saved.run(&["teach", "stop", "--out", path.to_str().unwrap()]);
    let failed = Stub::start_with("dialogs-teach-empty", nothing_recorded).run(&["teach", "stop"]);
    for (out, code) in [(&written, 0), (&failed, 1)] {
        let text = text(out);
        assert_eq!(out.status.code(), Some(code), "{text}");
        let reply: Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {text}"));
        assert_eq!(
            reply["data"]["dialogsHandled"][0]["message"], "Saved",
            "{text}"
        );
    }
    let printed = saved.run(&["teach", "stop", "--print"]);
    let text = text(&printed);
    assert_eq!(printed.status.code(), Some(0), "{text}");
    assert!(
        line_of(&printed, "alert dialog accepted: \"Saved\"").is_some(),
        "{text}"
    );
}
