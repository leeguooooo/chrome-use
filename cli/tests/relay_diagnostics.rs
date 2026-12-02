//! Exercise offline CLI diagnostics without a real browser, user profile or daemon.
#![cfg(any(target_os = "macos", target_os = "linux"))]
use serde_json::{json, Value};
use std::{
    fs,
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

fn shim(path: &Path, content: &str) {
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn offline_profiles_report_process_host_and_listener_separately() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let bin = home.join("bin");
    let relay = home.join("relay");
    fs::create_dir(&bin).unwrap();
    fs::create_dir(&relay).unwrap();
    // No system commands on PATH; even the window request is a local no-op.
    shim(&bin.join("pgrep"), "#!/bin/sh\n[ \"$TEST_PROCESS\" = unknown ] && exit 2\ncase \"$2\" in launchd|chrome-use) echo 1;; 'Google Chrome'|chrome) [ \"$TEST_PROCESS\" = running ] || exit 1; echo 42;; *) exit 1;; esac\n");
    for name in ["open", "google-chrome"] {
        shim(
            &bin.join(name),
            "#!/bin/sh\necho request >> \"$HOME/window-requests\"\n",
        );
    }
    #[cfg(target_os = "macos")]
    let root = home.join("Library/Application Support/Google/Chrome");
    #[cfg(target_os = "linux")]
    let root = home.join(".config/google-chrome");
    fs::create_dir_all(root.join("Default")).unwrap();
    fs::write(root.join("Local State"), json!({"profile":{"info_cache":{"Default":{"name":"Work","user_name":"work@example.invalid"}}}}).to_string()).unwrap();
    fs::write(root.join("Default/Preferences"), json!({"extensions":{"settings":{"knfcmbamhjmaonkfnjhldjedeobeafmk":{"manifest":{"version":"0.0.1"}}}}}).to_string()).unwrap();
    let cli = |process: &str, args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_chrome-use"))
            .env_clear()
            .env("HOME", home)
            .env("PATH", &bin)
            .env("TEST_PROCESS", process)
            .env("CHROME_USE_RELAY_DIR", &relay)
            .env("AGENT_BROWSER_SOCKET_DIR", home.join("sockets"))
            .env("CHROME_USE_NO_UPDATE_CHECK", "1")
            .env("CHROME_USE_NO_BROWSER_SCAN", "1")
            .args(args)
            .output()
            .unwrap();
        let json: Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
        assert_eq!(
            out.status.success(),
            json["success"].as_bool().unwrap(),
            "{json}"
        );
        json
    };
    for (process, expected) in [
        ("closed", "notRunning"),
        ("running", "running"),
        ("unknown", "unknown"),
    ] {
        let status = cli(process, &["status", "--browser", "Work", "--json"]);
        let extension = &status["data"]["extension"];
        assert_eq!(extension["browserProcess"], expected);
        assert_eq!(extension["hostInstalled"], false);
        assert_eq!(extension["relayUp"], false);
        assert_eq!(extension["pairing"], "unverified");
        let list = cli(process, &["browsers", "--json"]);
        assert_eq!(list["data"]["browserProcess"], expected);
        assert_eq!(list["data"]["browsers"][0]["hasExtension"], true);
    }
    // A closed local port explicitly refuses the connection. A surviving sidecar alone
    // must not make either browsers or connect return a successful connection.
    fs::write(
        relay.join("relay-ext-profile-fixture"),
        r#"{"id":"fixture","email":"work@example.invalid"}"#,
    )
    .unwrap();
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_addr = closed.local_addr().unwrap();
    drop(closed);
    fs::write(
        relay.join("relay-cdp-url-fixture"),
        format!("ws://{closed_addr}/stale"),
    )
    .unwrap();
    let list = cli("running", &["browsers", "--json"]);
    let row = &list["data"]["browsers"][0];
    assert_eq!(row["connected"], false);
    assert_eq!(row["relayAccepts"], false);
    let timeout = cli(
        "running",
        &["connect", "--browser", "Work", "--wait", "0", "--json"],
    );
    assert_eq!(timeout["success"], false, "{timeout}");
    assert_eq!(timeout["data"]["windowRequested"], true, "{timeout}");
    assert_eq!(timeout["data"]["profile"]["connected"], false);
    let reason = timeout["error"].as_str().unwrap();
    assert!(
        reason.contains("extension install --all-profiles") && reason.contains("fully quit Chrome"),
        "{reason}"
    );
    let status = cli("running", &["status", "--browser", "Work", "--json"]);
    let extension = &status["data"]["extension"];
    assert_eq!(extension["hostLauncherHealthy"], true);
    assert_eq!(extension["selectedProfile"]["relayAccepts"], false);
    assert_eq!(extension["pairing"], "unverified");

    // This socket accepts TCP but never completes a WebSocket handshake.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = relay.join("relay-cdp-url-fixture");
    fs::write(
        &endpoint,
        format!("ws://{}/relay", silent.local_addr().unwrap()),
    )
    .unwrap();
    let before = fs::read_to_string(home.join("window-requests")).unwrap();
    let inventory = cli("closed", &["browsers", "--json"]);
    assert_eq!(inventory["data"]["browserProcess"], "notRunning");
    let row = &inventory["data"]["browsers"][0];
    assert_eq!(row["relayAccepts"], true);
    assert_eq!(row["connected"], true); // compatibility field for TCP inventory
    assert_eq!(row["pairing"], "unverified");
    for wait in ["0", "1"] {
        let started = Instant::now();
        let result = cli(
            "running",
            &["connect", "--browser", "Work", "--wait", wait, "--json"],
        );
        // Allow subprocess startup overhead while catching a full 10 s health probe.
        let limit = Duration::from_secs(wait.parse::<u64>().unwrap()) + Duration::from_millis(1500);
        assert!(
            started.elapsed() < limit,
            "wait {wait}: {:?}",
            started.elapsed()
        );
        assert_eq!(result["success"], false);
        assert_eq!(result["data"]["windowRequested"], false);
        assert_eq!(result["data"]["action"], "wait-relay");
    }

    // A recorded address that cannot be probed is not an observed refusal.
    fs::write(&endpoint, "ws://[").unwrap();
    let unknown = cli(
        "running",
        &["connect", "--browser", "Work", "--wait", "0", "--json"],
    );
    assert_eq!(unknown["success"], false);
    assert_eq!(unknown["data"]["relayAccepts"], Value::Null);
    assert_eq!(unknown["data"]["windowRequested"], false);
    assert_eq!(unknown["data"]["action"], "wait-relay");
    assert_eq!(
        fs::read_to_string(home.join("window-requests")).unwrap(),
        before
    );

    let healthy = TcpListener::bind("127.0.0.1:0").unwrap();
    fs::write(
        &endpoint,
        format!("ws://{}/relay", healthy.local_addr().unwrap()),
    )
    .unwrap();
    let server = std::thread::spawn(move || {
        // One passive connection precedes the diagnostic request.
        for stream in healthy.incoming().take(2) {
            if let Ok(mut ws) = tokio_tungstenite::tungstenite::accept(stream.unwrap()) {
                let request: Value =
                    serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
                assert_eq!(request["method"], "ABExt.state");
                ws.send(tokio_tungstenite::tungstenite::Message::Text(
                    json!({"id":request["id"],"result":{"connected":true}}).to_string(),
                ))
                .unwrap();
                return;
            }
        }
        panic!("no WebSocket diagnostic");
    });
    let live = cli(
        "unknown",
        &["connect", "--browser", "Work", "--wait", "0", "--json"],
    );
    assert_eq!(live["success"], true, "{live}");
    assert_eq!(live["data"]["alreadyConnected"], true);
    assert_eq!(live["data"]["windowRequested"], false);
    server.join().unwrap();
    assert_eq!(
        fs::read_to_string(home.join("window-requests")).unwrap(),
        before
    );
}
