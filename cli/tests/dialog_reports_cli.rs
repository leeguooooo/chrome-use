//! Dialog reports (`dialogsHandled`) on replies the CLI answers with output
//! of its own, through the real binary and a stub daemon (no browser): the
//! reply that asked for an interactive confirmation, `teach stop`,
//! `close --all`, a site command run through OpenCLI, and a `test` suite.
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

/// A `close` that reports an alert.
fn closing(cmd: &Value) -> Value {
    match cmd["action"].as_str() {
        Some("close") => json!({ "success": true, "data": {
            "closed": true,
            "dialogsHandled": [alert("At close")],
        } }),
        _ => json!({ "success": true, "data": {} }),
    }
}

/// [`closing`], but the close fails after the alert.
fn failing_close(cmd: &Value) -> Value {
    match cmd["action"].as_str() {
        Some("close") => json!({
            "success": false,
            "error": "the browser did not answer",
            "data": { "dialogsHandled": [alert("At close")] },
        }),
        _ => json!({ "success": true, "data": {} }),
    }
}

/// `close --all` sends `close` to every session and prints a summary of its
/// own. The daemon exits after its reply, so no later reply can report the
/// dialogs that one took: the summary lists them with the session's name,
/// whether the close worked or not, and text output prints them.
#[test]
fn close_all_reports_the_dialogs_of_the_sessions_it_closes() {
    let replies: [(fn(&Value) -> Value, i32); 2] = [(closing, 0), (failing_close, 1)];
    for (reply, code) in replies {
        let stub = Stub::start_with("dialogs-close", reply);
        // `close --all` closes the sessions whose daemon process is alive.
        std::fs::write(
            stub.sock_dir().join("dialogs-close.pid"),
            std::process::id().to_string(),
        )
        .unwrap();
        let out = stub.run(&["close", "--all"]);
        let text = text(&out);
        assert_eq!(out.status.code(), Some(code), "{text}");
        let summary: Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {text}"));
        let dialogs = &summary["data"]["dialogsHandled"];
        assert_eq!(dialogs[0]["message"], "At close", "{text}");
        assert_eq!(dialogs[0]["session"], "dialogs-close", "{text}");
        let plain = stub
            .command(&[])
            .args(["--session", "dialogs-close", "close", "--all"])
            .output()
            .expect("run chrome-use");
        assert!(
            line_of(&plain, "alert dialog accepted: \"At close\"").is_some(),
            "{}",
            common::text(&plain)
        );
    }
}

/// The daemon for the OpenCLI tests: a chrome-use adapter run (`site`) that
/// fails after an alert, and a `get url` that reports one.
fn site_daemon(cmd: &Value) -> Value {
    match cmd["action"].as_str() {
        Some("site") => json!({
            "success": false,
            "error": "adapter failed",
            "data": { "dialogsHandled": [alert("From the adapter")] },
        }),
        Some("url") => json!({ "success": true, "data": {
            "url": "https://shop.test/",
            "dialogsHandled": [alert("From get url")],
        } }),
        _ => json!({ "success": true, "data": {} }),
    }
}

/// An OpenCLI package stand-in in `home`'s `~/.chrome-use/opencli`: the
/// modules `opencli_runner.mjs` imports, a manifest, and the commands
/// `t/run`, `t/broken`, `t/feed` and `t/big`. The first three read the tab's
/// URL through chrome-use (`page.getCurrentUrl()`) twice: once before the
/// command, to see whether it must navigate first, and once in it;
/// `t/broken` then throws. `t/feed` also has a chrome-use adapter, whose
/// failure falls back to OpenCLI's command. `t/big` evaluates a 4 MiB
/// expression.
fn fake_opencli(home: &std::path::Path) {
    let pkg = home.join(".chrome-use/opencli/node_modules/@jackwener/opencli");
    let files: [(&str, &str); 8] = [
        (
            "package.json",
            r#"{ "name": "@jackwener/opencli", "version": "0.0.0", "type": "module" }"#,
        ),
        (
            "dist/src/browser/base-page.js",
            "export class BasePage {}\n",
        ),
        (
            "dist/src/browser/utils.js",
            "export const buildEvaluateExpression = (input) => String(input);\n",
        ),
        (
            "dist/src/registry-api.js",
            "const registry = new Map();\nexport const getRegistry = () => registry;\n",
        ),
        (
            "dist/src/pipeline/index.js",
            "export const executePipeline = async () => null;\n",
        ),
        (
            "dist/src/execution.js",
            "export const prepareCommandArgs = (cmd, kwargs) => kwargs;\n",
        ),
        (
            "dist/src/capabilityRouting.js",
            "export const shouldUseBrowserSession = () => true;\n",
        ),
        (
            "clis/t/run.js",
            r#"import { getRegistry } from '../../dist/src/registry-api.js';
const base = { site: 't', domain: 'shop.test', navigateBefore: 'https://shop.test/' };
const url = async (page) => ({ url: await page.getCurrentUrl() });
getRegistry().set('t/run', { ...base, name: 'run', func: url });
getRegistry().set('t/feed', { ...base, name: 'feed', func: url });
getRegistry().set('t/broken', { ...base, name: 'broken', func: async (page) => {
  await page.getCurrentUrl();
  throw new Error('the page changed');
} });
getRegistry().set('t/big', { site: 't', name: 'big', func: async (page) => ({
  result: await page.evaluate('x'.repeat(4 << 20)),
}) });
"#,
        ),
    ];
    for (path, body) in files {
        let file = pkg.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, body).unwrap();
    }
    let entry = |name: &str| {
        json!({ "site": "t", "name": name, "access": "read", "domain": "shop.test",
                "modulePath": "t/run.js", "args": [], "type": "js" })
    };
    std::fs::write(
        pkg.join("cli-manifest.json"),
        json!([entry("run"), entry("broken"), entry("feed")]).to_string(),
    )
    .unwrap();
    let adapter = home.join(".chrome-use/sites/t/feed.js");
    std::fs::create_dir_all(adapter.parent().unwrap()).unwrap();
    std::fs::write(
        adapter,
        "/* @meta\n{ \"name\": \"t/feed\", \"domain\": \"shop.test\", \"args\": {}, \"readOnly\": true }\n*/\n\nasync function(args) {\n  return [];\n}\n",
    )
    .unwrap();
}

/// The messages of the dialogs a JSON reply reports.
fn reported(reply: &Value) -> Vec<&str> {
    reply["data"]["dialogsHandled"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| d["message"].as_str())
        .collect()
}

/// A site command run through OpenCLI makes chrome-use calls of its own, and
/// their replies take the dialogs the page raised: the command's output
/// reports them, after it failed too, and after the dialogs of the
/// chrome-use adapter it fell back from. Needs Node.js, as OpenCLI does.
#[test]
fn opencli_site_commands_report_the_dialogs_of_their_calls() {
    if std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("node not found; skipping");
        return;
    }
    let stub = Stub::start_with("dialogs-opencli", site_daemon);
    fake_opencli(stub.home());
    let quiet = [("AGENT_BROWSER_SITES_NO_AUTO_UPDATE", "1")];
    for (spec, code, expected) in [
        ("t/run", 0, vec!["From get url", "From get url"]),
        ("t/broken", 1, vec!["From get url", "From get url"]),
        (
            "t/feed",
            0,
            vec!["From the adapter", "From get url", "From get url"],
        ),
    ] {
        let out = stub.run_env(&["site", spec], &quiet);
        let text = text(&out);
        assert_eq!(out.status.code(), Some(code), "{spec}: {text}");
        let reply: Value =
            serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{spec}: {e}: {text}"));
        assert_eq!(reported(&reply), expected, "{spec}: {text}");
    }
    let plain = stub
        .command(&quiet)
        .args(["--session", "dialogs-opencli", "site", "t/run"])
        .output()
        .expect("run chrome-use");
    assert!(
        line_of(&plain, "alert dialog accepted: \"From get url\"").is_some(),
        "{}",
        common::text(&plain)
    );
}

/// The daemon for `chrome-use test`: `click #save` works after an alert,
/// another click fails after one, and every other command works (the `eval`
/// of an assert reads `true`).
fn suite_daemon(cmd: &Value) -> Value {
    match (cmd["action"].as_str(), cmd["selector"].as_str()) {
        (Some("click"), Some("#save")) => json!({ "success": true, "data": {
            "clicked": "#save",
            "dialogsHandled": [alert("Saved")],
        } }),
        (Some("click"), _) => json!({
            "success": false,
            "error": "the page went away",
            "data": { "dialogsHandled": [alert("Card declined")] },
        }),
        _ => json!({ "success": true, "data": { "result": true } }),
    }
}

/// `chrome-use test` runs each step as a command of its own and prints only
/// whether the case passed. It lists the dialogs each case's commands
/// reported, for a case that passed and for one that failed.
#[test]
fn a_test_suite_lists_the_dialogs_of_each_case() {
    let stub = Stub::start_with("dialogs-suite", suite_daemon);
    let suite = stub.home().join("suite.yaml");
    std::fs::write(
        &suite,
        "suite: dialogs\ncases:\n  - name: saves\n    steps:\n      - click: \"#save\"\n    assert:\n      - visible: \"#done\"\n  - name: pays\n    steps:\n      - click: \"#pay\"\n",
    )
    .unwrap();
    let out = stub
        .command(&[])
        .args(["--session", "dialogs-suite", "--download-path"])
        .arg(stub.home().join("artifacts"))
        .arg("test")
        .arg(&suite)
        .output()
        .expect("run chrome-use");
    let text = text(&out);
    assert_eq!(out.status.code(), Some(1), "{text}");
    for message in ["Saved", "Card declined"] {
        assert!(
            line_of(&out, &format!("alert dialog accepted: \"{message}\"")).is_some(),
            "{message}: {text}"
        );
    }
}

/// The OpenCLI runner writes a call's input (an `eval` script) to the
/// chrome-use it starts. A chrome-use that exits without reading it, as a
/// quick failure does, closes the pipe: the runner still reads its reply
/// instead of dying on the failed write (EPIPE).
#[cfg(unix)]
#[test]
fn the_opencli_runner_outlives_a_call_that_leaves_its_input_unread() {
    use std::os::unix::fs::PermissionsExt;
    if std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("node not found; skipping");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    fake_opencli(dir.path());
    let runner = dir.path().join("runner.mjs");
    std::fs::write(&runner, include_str!("../src/opencli_runner.mjs")).unwrap();
    let chrome_use = dir.path().join("chrome-use");
    std::fs::write(
        &chrome_use,
        "#!/bin/sh\necho '{\"success\": true, \"data\": {\"result\": 7}}'\n",
    )
    .unwrap();
    std::fs::set_permissions(&chrome_use, std::fs::Permissions::from_mode(0o755)).unwrap();
    let request = dir.path().join("request.json");
    let pkg = dir
        .path()
        .join(".chrome-use/opencli/node_modules/@jackwener/opencli");
    std::fs::write(
        &request,
        json!({ "pkgDir": pkg, "chromeUse": chrome_use, "session": "s", "site": "t",
                "name": "big", "modulePath": "t/run.js", "kwargs": {} })
        .to_string(),
    )
    .unwrap();
    let out = std::process::Command::new("node")
        .arg(&runner)
        .arg(&request)
        .output()
        .expect("run node");
    let text = text(&out);
    assert_eq!(out.status.code(), Some(0), "{text}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let reply: Value = serde_json::from_str(stdout.trim().lines().last().unwrap_or(""))
        .unwrap_or_else(|e| panic!("{e}: {text}"));
    assert_eq!(reply["success"], true, "{text}");
    assert_eq!(reply["data"]["result"], 7, "{text}");
}
