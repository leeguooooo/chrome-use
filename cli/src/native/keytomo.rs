//! `auth login --keytomo`: the values of a sign-in the owner allowed in
//! KeyTomo, read from its local agent.
//!
//! The daemon asks the agent itself. The password goes from the agent into
//! this process and from here into the page: it is never in an argument, an
//! environment variable, a child process or the CLI's reply. The agent checks
//! the signature of the program that asks and hands out one item for the
//! exact site the owner confirmed; this side reads that site from the browser.

use serde_json::{json, Value};

/// Requests and answers are single lines of JSON.
const LONGEST: u64 = 1 << 20;

/// One daemon is one task unless the caller names it (`KEYTOMO_TASK`): the
/// agent hands out a password once per task and site.
pub fn default_task() -> &'static str {
    static TASK: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TASK.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

/// The error of a refused or failed sign-in: `keytomo <code>: …`. The CLI
/// turns the code into its exit status ([`exit_code`]).
pub fn refused(code: &str, message: &str) -> String {
    format!("keytomo {code}: {message}")
}

/// The exit status for an error made by [`refused`], as documented for
/// `keytomo` itself.
pub fn exit_code(error: &str) -> Option<i32> {
    let code = error.strip_prefix("keytomo ")?.split(':').next()?;
    Some(match code {
        "bad_request" => 2,
        "not_setup" => 10,
        "locked" => 11,
        "unreachable" => 12,
        "no_grant" => 20,
        "expired" => 21,
        "revoked" => 22,
        "stale" => 23,
        "site_mismatch" => 24,
        "caller_denied" => 25,
        "rate_limited" => 26,
        "held" => 27,
        "canceled" => 30,
        "waiting" => 31,
        "unsupported" => 40,
        _ => 1,
    })
}

/// Launch arguments that change how the browser looks or runs, not what it
/// loads, whom it trusts or who may read it. Anything else could reroute the
/// site, add an extension or open a debugging port.
const HARMLESS_ARGS: &[&str] = &[
    "--accept-lang",
    "--disable-dev-shm-usage",
    "--disable-gpu",
    "--force-color-profile",
    "--force-device-scale-factor",
    "--force-prefers-reduced-motion",
    "--headless",
    "--hide-scrollbars",
    "--incognito",
    "--lang",
    "--mute-audio",
    "--no-default-browser-check",
    "--no-first-run",
    "--no-sandbox",
    "--start-fullscreen",
    "--start-maximized",
    "--window-position",
    "--window-size",
];

/// The first of `args` that is not known to be harmless.
pub fn doubtful_arg(args: &[String]) -> Option<&str> {
    args.iter()
        .map(|a| a.trim())
        .find(|a| !HARMLESS_ARGS.contains(&a.split('=').next().unwrap_or(a)))
}

/// Whether `url` is a page that asks a signed-in user for the password again,
/// or changes it. The owner allowed signing in, not that. A guess from the
/// address: a site that words it otherwise is not recognised.
pub fn asks_again(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return true;
    };
    let words: Vec<String> = parsed
        .path()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .map(str::to_ascii_lowercase)
        .collect();
    let has = |list: &[&str]| words.iter().any(|w| list.contains(&w.as_str()));
    has(&[
        "sudo",
        "reauth",
        "reauthenticate",
        "reauthentication",
        "stepup",
    ]) || (has(&[
        "settings",
        "security",
        "preferences",
        "profile",
        "change",
        "reset",
        "delete",
    ]) && !super::login_wall::login_ish(&parsed))
}

/// The grant to use on `site`: the one `item` names (id or title), else the
/// only one the owner allowed there for `project`.
pub fn choose<'a>(
    grants: &'a [Value],
    site: &str,
    item: Option<&str>,
    project: Option<&str>,
) -> Result<&'a Value, String> {
    let here: Vec<&Value> = grants
        .iter()
        .filter(|g| g["site"] == site)
        // Allowed for any project, or for this one.
        .filter(|g| match g["project"].as_str() {
            None | Some("") => true,
            of => of == project,
        })
        .filter(|g| {
            item.is_none_or(|want| {
                g["item"]
                    .as_str()
                    .is_some_and(|id| id.eq_ignore_ascii_case(want))
                    || g["title"] == want
            })
        })
        .collect();
    let mut active: Vec<&Value> = here
        .iter()
        .copied()
        .filter(|g| g["state"] == "active")
        .collect();
    // One login allowed twice, for any project and for this one, is one choice.
    let mut seen = std::collections::HashSet::new();
    active.retain(|g| seen.insert(g["item"].to_string()));
    match active.as_slice() {
        [one] => return Ok(one),
        [] => {}
        many => {
            let list: Vec<String> = many
                .iter()
                .map(|g| {
                    format!(
                        "  --item {}  {}",
                        g["item"].as_str().unwrap_or(""),
                        g["title"].as_str().unwrap_or("")
                    )
                })
                .collect();
            return Err(refused(
                "bad_request",
                &format!(
                    "{} accounts are allowed on {site}; pick one with --item:\n{}",
                    many.len(),
                    list.join("\n")
                ),
            ));
        }
    }
    // The agent lists grants oldest first. A later revocation supersedes
    // an earlier rejected password when no matching grant is active.
    let latest = here.iter().max_by_key(|g| g["createdAt"].as_str());
    Err(match latest.and_then(|g| g["state"].as_str()) {
        Some("revoked") => refused(
            "revoked",
            &format!("the owner revoked permission for {site}. Ask for a new grant in KeyTomo."),
        ),
        Some("stale") => refused(
            "stale",
            &format!(
                "{site} rejected this password before. The owner has to confirm again in KeyTomo."
            ),
        ),
        Some("expired") => refused(
            "expired",
            &format!("the permission for {site} has expired. The owner can renew it in KeyTomo."),
        ),
        _ if grants
            .iter()
            .any(|g| g["site"] == site && g["state"] == "active") =>
        {
            refused(
                "no_grant",
                &format!(
                    "the owner's permission for {site} is not for this project or this login. Ask \
                     for one for the current project with `keytomo grant request`. Do not \
                     change the project name to fit."
                ),
            )
        }
        _ => refused(
            "no_grant",
            &format!(
                "the owner has not allowed a sign-in on {site}. Ask for it with `keytomo grant \
                 request --site {site} --item <id>` (`keytomo accounts --site {site}` lists ids)."
            ),
        ),
    })
}

/// What to report to the agent. Only a site that kept the form and said why
/// counts as a rejected password: the agent then stops handing it out.
pub fn outcome(result: &Result<Value, String>, code_phase: bool) -> &'static str {
    match result {
        Ok(data) if data["signedIn"] == true => "signed_in",
        // The site took the password and asks for something else.
        Ok(data) if data["needs"].is_string() => "accepted",
        Err(e)
            if !code_phase
                && e.contains("the sign-in form is still on the page")
                && e.contains("The page says:") =>
        {
            "rejected"
        }
        _ => "unknown",
    }
}

#[cfg(unix)]
fn socket_path() -> Option<std::path::PathBuf> {
    #[cfg(test)]
    if let Some(path) = std::env::var_os("CU_TEST_KEYTOMO_SOCKET") {
        return Some(path.into());
    }
    if !cfg!(target_os = "macos") {
        return None;
    }
    Some(dirs::home_dir()?.join("Library/Application Support/KeyTomo/agent.sock"))
}

/// One question to the agent. An answer that is not `ok` is an error made by
/// [`refused`]; nothing is asked twice.
#[cfg(unix)]
pub async fn ask(mut message: Value) -> Result<Value, String> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let Some(path) = socket_path() else {
        return Err(refused(
            "unsupported",
            "KeyTomo's agent runs on macOS only.",
        ));
    };
    message["v"] = json!(1);
    let exchange = async {
        let mut stream = tokio::net::UnixStream::connect(&path).await?;
        stream.write_all(format!("{message}\n").as_bytes()).await?;
        let mut line = String::new();
        BufReader::new(stream.take(LONGEST))
            .read_line(&mut line)
            .await?;
        Ok::<String, std::io::Error>(line)
    };
    let line =
        match tokio::time::timeout(std::time::Duration::from_secs(10), exchange).await {
            Ok(Ok(line)) => line,
            _ => return Err(refused(
                "unreachable",
                "KeyTomo's agent does not answer. Turn on AI sign-in access in KeyTomo's settings.",
            )),
        };
    // Never quoted in an error: the line may hold the password.
    let reply: Value = serde_json::from_str(&line)
        .map_err(|_| refused("internal", "KeyTomo's agent gave an unreadable answer."))?;
    if reply["ok"] == true {
        return Ok(reply);
    }
    Err(refused(
        reply["code"].as_str().unwrap_or("internal"),
        reply["message"].as_str().unwrap_or("KeyTomo refused."),
    ))
}

#[cfg(not(unix))]
pub async fn ask(_message: Value) -> Result<Value, String> {
    Err(refused(
        "unsupported",
        "KeyTomo's agent runs on macOS only.",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(item: &str, site: &str, state: &str) -> Value {
        json!({ "item": item, "title": format!("title {item}"), "site": site, "state": state })
    }

    #[test]
    fn a_grant_is_used_on_its_exact_site_only() {
        let grants = [
            grant("a", "https://example.com", "active"),
            grant("b", "https://login.example.com", "active"),
        ];
        let pick = |site: &str, item| choose(&grants, site, item, None).map(|g| g["item"].clone());
        assert_eq!(pick("https://example.com", None).unwrap(), "a");
        assert_eq!(pick("https://login.example.com", Some("B")).unwrap(), "b");
        assert_eq!(
            pick("https://login.example.com", Some("title b")).unwrap(),
            "b"
        );
        for (site, item) in [
            ("https://www.example.com", None),
            ("https://example.com:8443", None),
            ("https://example.com", Some("b")),
        ] {
            assert_eq!(exit_code(&pick(site, item).unwrap_err()), Some(20));
        }
    }

    #[test]
    fn a_grant_for_another_project_is_not_used() {
        let mut shop = grant("a", "https://example.com", "active");
        shop["project"] = json!("shop");
        let any = grant("a", "https://example.com", "active");
        let site = "https://example.com";
        assert!(choose(&[shop.clone()], site, None, Some("shop")).is_ok());
        for other in [None, Some("blog")] {
            let e = choose(&[shop.clone()], site, None, other).unwrap_err();
            assert_eq!(exit_code(&e), Some(20));
            // Never how to pass for the other project.
            assert!(e.contains("grant request"), "{e}");
            assert!(!e.contains("KEYTOMO_PROJECT") && !e.contains("shop"), "{e}");
        }
        // The same login allowed twice is not a choice to make.
        assert!(choose(&[shop, any], site, None, Some("shop")).is_ok());
    }

    #[test]
    fn a_revocation_after_reapproval_supersedes_the_rejected_password() {
        let site = "https://example.com";
        let mut stale = grant("a", site, "stale");
        stale["createdAt"] = json!("2027-01-01T00:00:00Z");
        let mut revoked = grant("a", site, "revoked");
        revoked["createdAt"] = json!("2027-01-02T00:00:00Z");
        for rows in [
            [stale.clone(), revoked.clone()],
            [revoked.clone(), stale.clone()],
        ] {
            let err = choose(&rows, site, None, None).unwrap_err();
            assert_eq!(exit_code(&err), Some(22));
        }
        revoked["project"] = json!("another");
        let rows = [stale, revoked];
        let err = choose(&rows, site, None, None).unwrap_err();
        assert_eq!(exit_code(&err), Some(23));
    }

    #[test]
    fn a_grant_that_cannot_be_used_says_why() {
        for (state, code) in [("stale", 23), ("expired", 21), ("revoked", 22)] {
            let grants = [grant("a", "https://example.com", state)];
            let e = choose(&grants, "https://example.com", None, None).unwrap_err();
            assert_eq!(exit_code(&e), Some(code), "{e}");
        }
        let two = [
            grant("a", "https://example.com", "active"),
            grant("b", "https://example.com", "active"),
        ];
        let e = choose(&two, "https://example.com", None, None).unwrap_err();
        assert!(e.contains("--item a") && e.contains("--item b"), "{e}");
        assert_eq!(exit_code("auth login --bwu: no"), None);
    }

    #[test]
    fn only_a_refusal_the_site_explains_counts_as_rejected() {
        let said = Err(
            "the sign-in form is still on the page (x) 12s after it was submitted, so \
                        the site did not sign in. The page says: \"Wrong password\"."
                .to_string(),
        );
        assert_eq!(outcome(&said, false), "rejected");
        assert_eq!(outcome(&said, true), "unknown");
        let silent = Err("the sign-in form is still on the page (x) 12s".to_string());
        assert_eq!(outcome(&silent, false), "unknown");
        assert_eq!(
            outcome(&Ok(json!({ "signedIn": true })), false),
            "signed_in"
        );
        assert_eq!(
            outcome(&Ok(json!({ "needs": "a code" })), false),
            "accepted"
        );
    }

    #[test]
    fn a_page_that_asks_again_is_not_a_sign_in() {
        for url in [
            "https://example.com/sessions/sudo",
            "https://example.com/settings/security",
            "https://example.com/account/password/change",
            "https://example.com/login/reauth",
        ] {
            assert!(asks_again(url), "{url}");
        }
        for url in [
            "https://example.com/login",
            "https://example.com/",
            "https://example.com/security/login",
        ] {
            assert!(!asks_again(url), "{url}");
        }
    }

    #[test]
    fn only_launch_arguments_known_to_be_harmless_pass() {
        let args = |a: &str| vec!["--lang=en".to_string(), a.to_string()];
        for bad in [
            "--host-resolver-rules=MAP * 127.0.0.1",
            "--ignore-certificate-errors",
            "--proxy-server=x:1",
            "--load-extension=/tmp/x",
            "--remote-debugging-port=9222",
            "--remote-debugging-address=0.0.0.0",
            "--headless --load-extension=/tmp/x",
            "--some-future-flag",
            "https://example.com",
        ] {
            assert_eq!(doubtful_arg(&args(bad)), Some(bad));
        }
        assert_eq!(doubtful_arg(&args(" --window-size=1,1")), None);
    }
}
