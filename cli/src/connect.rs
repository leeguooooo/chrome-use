//! `chrome-use connect` — zero-confirmation control of the user's real,
//! logged-in Chrome via the `ab-connect` MV3 extension over Chrome **native
//! messaging** (no localhost port, no token; Chrome authenticates the extension
//! to this host by id).
//!
//! Two pieces live here:
//! - `run_connect` — `--install` writes the native-messaging host manifest (and
//!   a tiny launcher) so Chrome will spawn us; with no flag it reports status.
//! - `run_nm_host` — the hidden `__nm-host` mode Chrome launches: it speaks the
//!   native-messaging stdio framing (4-byte little-endian length + JSON).
//!
//! This step wires the transport end-to-end (Chrome ⇄ host). Bridging the host
//! to the daemon's relay + CdpClient is layered on next.

use std::io::Write;
use std::path::{Path, PathBuf};

/// Native-messaging host name; must match `HOST_NAME` in the extension and the
/// manifest filename. `com.agent_browser.connect` is the original name, used by
/// every shipped extension up to ab-connect 0.4.2.
pub const HOST_NAME: &str = "com.agent_browser.connect";

/// Alternate host name for the chrome-use rebrand era (ab-connect 0.5.0+). We
/// install AND recognize both names so the relay works regardless of which
/// extension version a user has — old (0.4.2) or new — with no forced
/// re-install. See [`install_native_host`] / [`host_installed`].
pub const HOST_NAME_ALT: &str = "com.leeguoo.chrome_use";

/// Every native-messaging host name this CLI installs and accepts.
pub const HOST_NAMES: &[&str] = &[HOST_NAME, HOST_NAME_ALT];

/// Stable id of the `ab-connect` extension, pinned by the `key` in its
/// manifest.json (and the signing key of the published `.crx`). Chrome only lets
/// that extension talk to this host, and the force-install policy references it.
pub const EXTENSION_ID: &str = "ciiljdlhdpfckdcfkphgmfalanpdejep";

/// The Chrome Web Store assigns its own id (the manifest "key" is stripped from
/// store uploads), so the published build has a different origin than the local
/// Load-unpacked one. Allow both to talk to the native-messaging host.
pub const STORE_EXTENSION_ID: &str = "knfcmbamhjmaonkfnjhldjedeobeafmk";

/// Update URL the force-install policy points at. MUST be the Chrome Web Store
/// endpoint: Chrome 149 tags any **off-Web-Store** force-installed extension
/// `[BLOCKED]` on an unmanaged browser (verified on macOS — chrome://policy shows
/// `[BLOCKED]…` / "Error, Warning"). Self-hosting a `.crx` therefore does NOT
/// work on consumer Chrome; the extension must be published to the Web Store, and
/// then this policy force-installs it silently (Web Store extensions are allowed).
pub const UPDATE_URL: &str = "https://clients2.google.com/service/update2/crx";

/// The published Chrome Web Store listing — the guaranteed one-click
/// "Add to Chrome" path. MUST use the **published Store id**
/// (`STORE_EXTENSION_ID`), not the dev/unpacked id (`EXTENSION_ID`), or the page
/// 404s — that exact mix-up shipped a wrong install link to a user. Single
/// source of truth: every user-facing "install the extension" URL uses this.
pub const STORE_URL: &str =
    "https://chromewebstore.google.com/detail/chrome-use/knfcmbamhjmaonkfnjhldjedeobeafmk";

/// Back-compat alias for callers that referenced the (now-merged) install URL.
pub const STORE_INSTALL_URL: &str = STORE_URL;

/// Stable identifiers for the generated Chrome configuration profile, so a
/// re-install replaces (rather than duplicates) it in System Settings.
/// Reverse-DNS of leeguoo.com, the product's home. Earlier releases shipped
/// pwtk-branded ids ([`OLD_PROFILE_IDS`]); the UUIDs are fresh too, so macOS
/// treats this as a new profile instead of an update to the stale one.
const PROFILE_ID: &str = "com.leeguoo.chrome-use.connect";
#[cfg_attr(target_os = "windows", allow(dead_code))]
const PROFILE_UUID: &str = "5EE60001-AB00-4CCE-9E10-AAAABBBBCC01";
#[cfg_attr(target_os = "windows", allow(dead_code))]
const PROFILE_PAYLOAD_UUID: &str = "5EE60001-AB01-4CCE-9E10-AAAABBBBCC02";

/// Configuration-profile identifiers shipped by earlier releases: the
/// agent-browser era and the pwtk-branded chrome-use era. The old payloads
/// force-installed the dev extension id from a self-hosted update URL, which
/// Chrome 149+ blocks on unmanaged machines — so an approved copy sits there
/// silently doing nothing. Setup detects them and tells the user to remove.
const OLD_PROFILE_IDS: &[&str] = &[
    "work.pwtk.agent-browser.ab-connect",
    "work.pwtk.chrome-use.ab-connect",
];

/// `chrome-use extension <install|uninstall|status>` (local; no daemon).
/// `args` is the cleaned argv including the leading "extension".
pub fn run_connect(args: &[String], json: bool) {
    let install = args.iter().any(|a| a == "--install" || a == "install");
    let uninstall = args.iter().any(|a| a == "--uninstall" || a == "uninstall");

    if uninstall {
        let removed = remove_host_manifests();
        let profile_removed = remove_force_install_profile();
        if json {
            report(
                json,
                true,
                &format!("removed {removed} native-host manifest(s)"),
            );
        } else {
            println!("✓ removed {removed} native-host manifest(s).");
            if profile_removed {
                println!("✓ removed ~/.chrome-use/ab-connect.mobileconfig");
            }
            if cfg!(target_os = "macos") {
                println!(
                    "  To fully remove the extension, delete the \"chrome-use connect\" profile\n\
                     in System Settings → Profiles (or run: profiles remove -identifier {PROFILE_ID}).\n\
                     That also takes Chrome out of \"managed by your organization\" mode, so the\n\
                     \"Use secure DNS\" setting is yours again (#187) — and Chrome uninstalls the\n\
                     extension the policy installed. To keep driving Chrome without the policy,\n\
                     re-add the extension per profile from {STORE_URL}."
                );
                let (approved, old_ids) = approved_config_profiles();
                let _ = approved;
                for id in old_ids {
                    println!("  Also remove the older one: profiles remove -identifier {id}");
                }
            }
        }
        return;
    }
    if install {
        run_install(args, json);
        return;
    }

    // Status.
    let manifests = installed_host_manifests();
    let installed = !manifests.is_empty();
    let extension_status = chrome_extension_status();
    let relay_url = relay_url();
    // Emitted and printed right next to `drivingProfileId`, so it must describe
    // THAT profile rather than whichever worker last wrote the generic sidecar.
    let live_extension_version = relay_ext_version_driving();
    let expected_extension_version = env!("AB_CONNECT_VERSION");
    let driving_profile = driving_profile();
    let profiles = chrome_profiles();
    let (health, connected_profiles) = relay_health_and_profiles();
    let mut health_warnings = duplicate_extension_warnings(&connected_profiles);
    if health.debugger_warns() {
        health_warnings.push(health.debugger.clone());
    }
    // Report the unlisted candidate profile without inferring worker state.
    let closed_profile = if health.transport_responsive {
        None
    } else {
        closed_relay_profile(None)
    };
    if let Some(profile) = &closed_profile {
        health_warnings.push(closed_relay_profile_message(profile, false));
    }
    let driving_install_type = driving_profile
        .as_ref()
        .and_then(|(id, _)| {
            connected_profiles
                .iter()
                .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(id.as_str()))
        })
        .and_then(|p| p.get("installType"))
        .and_then(|v| v.as_str());
    let policy = managed_policy_state();
    let (_, old_ids) = approved_config_profiles();
    // Only ask the Web Store when the numbers already disagree — the happy path
    // stays network-free, and the answer is what decides whether the user has
    // anything to update to at all (#186).
    let version_mismatch = [
        live_extension_version.as_deref(),
        extension_status.as_ref().and_then(|s| s.version.as_deref()),
    ]
    .into_iter()
    .flatten()
    .any(|v| v != expected_extension_version);
    let store_extension_version = version_mismatch.then(store_extension_version).flatten();
    if json {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "success": true,
                "data": {
                    "installed": installed,
                    // The extension itself, across profiles (`installed` is
                    // the native-messaging host): enabled | disabled | absent.
                    "extensionState": extension_presence(&profiles).as_str(),
                    "manifests": manifests.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
                    "manifest": manifests.first().map(|p| p.display().to_string()),
                    "hostNames": HOST_NAMES,
                    "extensionIds": {
                        "webStore": STORE_EXTENSION_ID,
                        "unpacked": EXTENSION_ID,
                    },
                    "extensionId": EXTENSION_ID,
                    "expectedExtensionVersion": expected_extension_version,
                    "bundledExtensionVersion": expected_extension_version,
                    "storeExtensionVersion": store_extension_version,
                    "liveExtensionVersion": live_extension_version,
                    "relayUp": relay_url.is_some(),
                    "relayUrl": relay_url,
                    "profileClosed": closed_profile.as_ref().map(|p| p.dir.clone()),
                    "chromeExtension": extension_status,
                    "drivingProfileId": driving_profile.as_ref().map(|(id, _)| id.clone()),
                    "drivingProfileEmail": driving_profile.as_ref().and_then(|(_, e)| e.clone()),
                    "profiles": profiles,
                    "connectedProfiles": connected_profiles,
                    "relayHealth": health,
                    "warnings": health_warnings,
                    "policy": {
                        "state": policy.as_str(),
                        "staleEntry": match &policy { PolicyState::Stale(e) => Some(e.clone()), _ => None },
                        "staleProfileIds": old_ids,
                        "profileId": PROFILE_ID,
                    },
                }
            }))
            .unwrap_or_default()
        );
    } else if installed {
        println!("✓ native-messaging host installed ({HOST_NAME}).");
        for path in &manifests {
            println!("  {}", path.display());
        }
        if extension_presence(&profiles) == ExtensionPresence::Disabled {
            println!(
                "✗ extension installed but disabled by Chrome in every profile that has it — \
                 see the profile list below for the reason and fix."
            );
        }
        println!("  Web Store extension id: {STORE_EXTENSION_ID}");
        println!("  unpacked/dev extension id: {EXTENSION_ID}");
        println!("  bundled extension version (ships with this CLI): {expected_extension_version}");
        // An outdated live extension used to print a plain ✓ next to a
        // different "expected" number, leaving the reader to diff two version
        // strings and with nothing to run (issue #183). Say which it is, and
        // how to fix it — but only call it outdated when a NEWER build is
        // actually published (#186): the bundled version regularly runs ahead
        // of the Web Store, and "Update" cannot install what isn't released.
        match &live_extension_version {
            Some(ver) => println!(
                "{}",
                ext_version_line_for_install(
                    ver,
                    expected_extension_version,
                    store_extension_version.as_deref(),
                    driving_install_type
                )
            ),
            None => {
                println!("  live extension version: unknown (relay has not reported hello yet)")
            }
        }
        if health.transport_responsive {
            println!("✓ extension relay (__nm-host): transport responsive");
        } else {
            println!("  extension relay (__nm-host): not currently connected");
        }
        if !health.debugger_warns() {
            println!("  {}", health.debugger);
        }
        for warning in &health_warnings {
            println!("WARN {warning}");
        }
        if let Some(notice) = health.host_notice() {
            println!("INFO {notice}");
        }
        if let Some(notice) = health.update_notice() {
            println!(
                "{} {}",
                if notice.blocked { "WARN" } else { "INFO" },
                notice.message
            );
            if let Some(fix) = notice.fix {
                println!("  fix: {fix}");
            }
        }
        // Which Chrome profile is the relay bound to (issue #60). With many
        // profiles, this disambiguates a "logged out" result (wrong profile vs.
        // genuinely not logged in).
        match &driving_profile {
            Some((id, Some(email))) => println!("✓ driving Chrome profile: {email} ({id})"),
            Some((id, None)) => println!(
                "✓ driving Chrome profile id: {id} \
                 (grant the extension the optional `identity` permission to also see the email)"
            ),
            None => println!(
                "  driving Chrome profile: unknown (extension predates profile reporting, or \
                 hasn't sent hello yet)"
            ),
        }
        if let Some(status) = extension_status {
            print_chrome_extension_status(
                &status,
                expected_extension_version,
                store_extension_version.as_deref(),
                policy == PolicyState::Active,
            );
        } else {
            println!("  Chrome profile extension status: not found in any Chrome profile");
        }
        // Per-profile coverage: with many profiles (one per account), the thing
        // that bites is "the extension is only in SOME of them".
        let zh = ui_zh();
        let with_ext = profiles.iter().filter(|p| p.extension.is_some()).count();
        if zh {
            println!(
                "\n  Chrome profile（找到 {} 个，{} 个已装扩展）：",
                profiles.len(),
                with_ext
            );
        } else {
            println!(
                "\n  Chrome profiles ({} found, {} with the extension):",
                profiles.len(),
                with_ext
            );
        }
        print_profile_extension_rows(&profiles, zh);
        match &policy {
            PolicyState::Active => {
                println!(
                    "{}",
                    if zh {
                        "  ✓ 静默安装策略：已生效（缺失的 profile 会在 Chrome 重启时装上）"
                    } else {
                        "  ✓ silent-install policy: active (missing profiles install on Chrome restart)"
                    }
                );
                // The policy is also why Chrome says "managed by your
                // organization", why the extension has no manual update/remove
                // button (#186), and why Secure DNS is locked (#187). Status is
                // where people come looking for that answer — so answer it here,
                // with the way out, instead of leaving a bare ✓.
                println!("{}", managed_mode_notice(zh));
            }
            PolicyState::Stale(entry) => {
                if zh {
                    println!(
                        "  ! 静默安装策略：已过期（{entry}）—— 虽已批准但被 Chrome 屏蔽。\n\
                         \x20   运行 `chrome-use extension install` 修复。"
                    );
                } else {
                    println!(
                        "  ! silent-install policy: STALE ({entry}) — approved but Chrome blocks it.\n\
                         \x20   Run `chrome-use extension install` to fix."
                    );
                }
            }
            PolicyState::Absent => {
                if with_ext < profiles.len() {
                    println!(
                        "{}",
                        if zh {
                            "  给缺失的 profile 装上扩展：chrome-use extension install"
                        } else {
                            "  Get the extension into the missing profiles: chrome-use extension install"
                        }
                    );
                }
            }
            PolicyState::Unknown => {}
        }
        if !old_ids.is_empty() {
            if zh {
                println!(
                    "  ! 检测到已批准的过期策略描述文件（{}）—— 在 系统设置 → 隐私与安全性\n\
                     \x20   → 描述文件 中删除，或 `profiles remove -identifier <id>`",
                    old_ids.join(", ")
                );
            } else {
                println!(
                    "  ! outdated policy profile(s) approved ({}) — remove in System Settings →\n\
                     \x20   Privacy & Security → Profiles, or `profiles remove -identifier <id>`",
                    old_ids.join(", ")
                );
            }
        }
    } else {
        print_status_without_host(&profiles, ui_zh());
    }
}

/// One line per Chrome profile: the extension's version, or why it can't be
/// used there. Classified like `chrome-use browsers`, so a disabled extension
/// reads as disabled here too instead of as a ✓.
fn print_profile_extension_rows(profiles: &[ChromeProfileInfo], zh: bool) {
    for p in profiles {
        match &p.extension {
            Some(ext) if extension_disabled(ext) => println!(
                "    ✗ {}  —  {} {}{}\n      {} {}",
                p.label(),
                ext.version.as_deref().unwrap_or("?"),
                if zh {
                    "已安装但被 Chrome 停用："
                } else {
                    "installed but disabled by Chrome: "
                },
                describe_disable_reasons(&ext.disable_reasons),
                if zh { "修复：" } else { "fix:" },
                disabled_extension_fix(ext)
            ),
            Some(ext) => println!(
                "    ✓ {}  —  {}",
                p.label(),
                ext.version.as_deref().unwrap_or("?")
            ),
            None => println!(
                "    ✗ {}  —  {}",
                p.label(),
                if zh { "未安装" } else { "missing" }
            ),
        }
    }
}

/// The headline when the native-messaging host is not registered. That is
/// only half the story: the extension itself may be installed, disabled or
/// missing in each profile, and the fix differs, so say which, then list the
/// profiles. (This used to print a bare "not installed" with a command that
/// does not exist, `chrome-use connect --install`.)
fn print_status_without_host(profiles: &[ChromeProfileInfo], zh: bool) {
    let presence = extension_presence(profiles);
    let register = if zh {
        "注册 native-messaging host：chrome-use extension install（或 chrome-use connect --browser <profile>，会顺带注册）"
    } else {
        "register the native-messaging host: chrome-use extension install (or chrome-use connect --browser <profile>, which registers it too)"
    };
    match presence {
        ExtensionPresence::Absent => {
            if zh {
                println!("✗ 扩展未安装（没有任何 Chrome profile 装了它），native-messaging host 也未注册。");
                println!("  修复：chrome-use extension install");
            } else {
                println!(
                    "✗ extension not installed in any Chrome profile, and the native-messaging host is not registered."
                );
                println!("  fix: chrome-use extension install");
            }
        }
        ExtensionPresence::Disabled => {
            if zh {
                println!("✗ 扩展已安装，但被 Chrome 停用（所有装了它的 profile 都是）；native-messaging host 也未注册。");
            } else {
                println!(
                    "✗ extension installed but disabled by Chrome (in every profile that has it); the native-messaging host is not registered either."
                );
            }
            for p in profiles {
                if let Some(ext) = p.extension.as_ref() {
                    println!(
                        "  {}: {}\n    fix: {}",
                        p.label(),
                        describe_disable_reasons(&ext.disable_reasons),
                        disabled_extension_fix(ext)
                    );
                }
            }
            println!("  {}{register}", if zh { "然后" } else { "then " });
        }
        ExtensionPresence::Enabled => {
            if zh {
                println!(
                    "✗ 扩展已安装，但 native-messaging host 未注册，所以它连不上 chrome-use。"
                );
            } else {
                println!(
                    "✗ extension installed, but the native-messaging host is not registered, so it cannot reach chrome-use."
                );
            }
            println!("  {}{register}", if zh { "修复：" } else { "fix: " });
        }
    }
    if !profiles.is_empty() {
        if zh {
            println!("\n  Chrome profile（找到 {} 个）：", profiles.len());
        } else {
            println!("\n  Chrome profiles ({} found):", profiles.len());
        }
        print_profile_extension_rows(profiles, zh);
    }
}

/// `extension install [--no-open] [--all-profiles] [--no-profile]` — the guided
/// setup. `--no-profile` never writes the macOS policy profile, so Chrome never
/// enters managed mode (#187); the Web Store route covers the install instead.
///
/// Everything that CAN be automatic is: the native-messaging host (user-level,
/// shared by every profile) is written outright, and the state of every Chrome
/// profile + the install policy is detected and reported. What remains is the
/// one action Chrome's security model reserves for the human, and the guide
/// makes that a single decision:
///   A) approve the policy profile once → Chrome silently installs the
///      extension into EVERY profile, current and future (macOS), or
///   B) `--all-profiles` → the Web Store page opens inside each missing
///      profile and the user clicks "Add to Chrome" in each.
fn run_install(args: &[String], json: bool) {
    let custom_dirs = match install_user_data_dirs(args) {
        Ok(dirs) => dirs,
        Err(e) => {
            report(json, false, &e);
            return;
        }
    };
    let host = install_native_host_with_dirs(&custom_dirs);
    if let Err(e) = &host {
        report(json, false, &format!("install failed: {e}"));
        return;
    }
    if let Err(e) = crate::upgrade::save_host_update_policy() {
        report(json, false, &e);
        return;
    }
    let host_paths = host.unwrap_or_default();

    #[cfg(target_os = "windows")]
    {
        let _ = args;
        run_install_windows(json, &host_paths);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let registered: Vec<_> = custom_dirs
            .explicit
            .iter()
            .chain(&custom_dirs.discovered)
            .filter(|dir| {
                HOST_NAMES.iter().all(|host| {
                    host_paths.contains(
                        &dir.join("NativeMessagingHosts")
                            .join(format!("{host}.json"))
                            .display()
                            .to_string(),
                    )
                })
            })
            .cloned()
            .collect();
        run_install_unix(args, json, host_paths, &registered);
        // With a real terminal (install.sh wires /dev/tty in), ask once whether
        // chrome-use may auto-restart Chrome to remove the debugging banner and
        // remember the answer for later agent-driven connects (#banner). No-op
        // in --json / piped / CI installs.
        if !json {
            crate::silence::offer_install_time_consent();
        }
    }
}

/// Windows `extension install`: the native-messaging host is registered in the
/// registry above; there's no macOS-style force-install policy, so guide the
/// user to add the extension from the Chrome Web Store once.
#[cfg(target_os = "windows")]
fn run_install_windows(json: bool, host_paths: &[String]) {
    let store_url = format!("https://chromewebstore.google.com/detail/{STORE_EXTENSION_ID}");
    if json {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "success": true,
                "data": {
                    "installed": host_paths,
                    "extensionId": STORE_EXTENSION_ID,
                    "storeUrl": store_url,
                    "platform": "windows",
                    "note": "native-messaging host registered in the Windows registry; \
                             add the extension from the Chrome Web Store (Windows has no \
                             managed-policy force-install path).",
                }
            }))
            .unwrap_or_default()
        );
        return;
    }
    let zh = ui_zh();
    if zh {
        println!("chrome-use 安装向导（Windows）\n");
        println!("[1/2] native-messaging host（注册到 Windows 注册表）");
        println!("  ✓ 已注册（{} 项浏览器注册表键）", host_paths.len());
        println!("\n[2/2] 安装扩展");
        println!("  Windows 没有 macOS 那套静默强制安装，请手动从 Chrome 应用商店安装一次：");
        println!("  {store_url}");
        println!("\n装好扩展后，回终端跑 `chrome-use open <url>` 就能驱动你的 Chrome。");
    } else {
        println!("chrome-use setup — connect your real Chrome (Windows)\n");
        println!("[1/2] native-messaging host (registered in the Windows registry)");
        println!(
            "  ✓ registered ({} browser registry {})",
            host_paths.len(),
            if host_paths.len() == 1 { "key" } else { "keys" }
        );
        println!("\n[2/2] install the extension");
        println!("  Windows has no silent force-install policy — add the extension once from the Chrome Web Store:");
        println!("  {store_url}");
        println!("\nThen run `chrome-use open <url>` to drive your Chrome.");
    }
}

/// macOS/Linux `extension install`: native host written, then force-install
/// policy (macOS) or per-profile Web Store opens are guided.
/// List every manifest written and name the custom data directories, so a
/// Chrome started with --user-data-dir can be seen to have been covered.
#[cfg(not(target_os = "windows"))]
fn print_host_registrations(host_paths: &[String], custom_dirs: &[PathBuf], zh: bool) {
    for path in host_paths {
        println!("    {path}");
    }
    for dir in custom_dirs {
        if zh {
            println!(
                "  ✓ 已为以 --user-data-dir 运行的 Chrome 注册：{}",
                dir.display()
            );
        } else {
            println!(
                "  ✓ registered for Chrome running with --user-data-dir: {}",
                dir.display()
            );
        }
    }
    if !custom_dirs.is_empty() {
        println!(
            "{}",
            if zh {
                "    清单已校验；请在该 Chrome 里重新打开侧栏，或等扩展自动重连。"
            } else {
                "    Manifests verified; reopen the side panel in that Chrome or wait for automatic reconnection."
            }
        );
    }
}

#[cfg(not(target_os = "windows"))]
fn run_install_unix(args: &[String], json: bool, host_paths: Vec<String>, custom_dirs: &[PathBuf]) {
    let no_open = args.iter().any(|a| a == "--no-open");
    let all_profiles = args.iter().any(|a| a == "--all-profiles");
    // Opting out of the managed-policy route entirely (#187): approving it puts
    // Chrome in "managed by your organization" mode, which Chrome uses to
    // disable settings it reserves on managed browsers — Secure DNS (DoH) among
    // them, which broke DoH-dependent sites for the reporter. Users who want
    // the Web-Store-only path must be able to say so up front.
    let no_profile = args.iter().any(|a| a == "--no-profile");

    let profiles = chrome_profiles();
    let missing: Vec<&ChromeProfileInfo> =
        profiles.iter().filter(|p| p.extension.is_none()).collect();
    let with_ext = profiles.len() - missing.len();
    let policy = managed_policy_state();
    let (_, old_ids) = approved_config_profiles();

    // Path B: open the Store page inside each profile that lacks the extension.
    let mut opened: Vec<String> = Vec::new();
    if all_profiles {
        for (i, p) in missing.iter().enumerate() {
            if i > 0 {
                // Chrome races when many windows spawn at once; pace the opens.
                std::thread::sleep(std::time::Duration::from_millis(900));
            }
            if open_store_in_profile(p) {
                opened.push(p.dir.clone());
            }
        }
    }

    // Path A: write + open the policy profile, unless it's already doing its
    // job or the user explicitly chose the per-profile route.
    let policy_needed = wants_policy_profile(&policy, all_profiles, no_profile);
    let mobileconfig = if policy_needed {
        Some(install_force_install_profile(no_open))
    } else {
        None
    };

    if json {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "success": true,
                "data": {
                    "installed": host_paths,
                    "extensionId": STORE_EXTENSION_ID,
                    "updateUrl": UPDATE_URL,
                    "policy": {
                        "state": policy.as_str(),
                        "staleEntry": match &policy { PolicyState::Stale(e) => Some(e.clone()), _ => None },
                        "staleProfileIds": old_ids,
                        "profileId": PROFILE_ID,
                    },
                    "customUserDataDirs": custom_dirs,
                    "note": "Manifests verified; reopen the side panel in that Chrome or wait for automatic reconnection.",
                    "noProfile": no_profile,
                    "profile": mobileconfig.as_ref().and_then(|r| r.as_ref().ok().map(|p| p.display().to_string())),
                    "profileError": mobileconfig.as_ref().and_then(|r| r.as_ref().err().cloned()),
                    "profiles": profiles,
                    "openedStorePageIn": opened,
                }
            }))
            .unwrap_or_default()
        );
        return;
    }

    // -- The human-facing guide (localized to the user's locale). ------------
    let zh = ui_zh();
    if zh {
        println!("chrome-use 安装向导 — 连接你的 Chrome\n");
        println!("[1/3] native messaging host（所有 profile 共享）");
        println!("  ✓ 已自动装好（{} 个 manifest）", host_paths.len());
        print_host_registrations(&host_paths, custom_dirs, zh);
        println!(
            "\n[2/3] 你的 Chrome profile（找到 {} 个，{} 个已装扩展）",
            profiles.len(),
            with_ext
        );
    } else {
        println!("chrome-use setup — connect your real Chrome\n");
        println!("[1/3] native-messaging host (shared by every profile)");
        println!("  ✓ installed ({} manifest(s))", host_paths.len());
        print_host_registrations(&host_paths, custom_dirs, zh);
        println!(
            "\n[2/3] your Chrome profiles ({} found, {} with the extension)",
            profiles.len(),
            with_ext
        );
    }
    let newest = newest_extension_version(&profiles, cached_store_extension_version().as_deref());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let mut stale = 0usize;
    for p in &profiles {
        match &p.extension {
            Some(ext) => {
                let version = ext.version.as_deref().unwrap_or("?");
                let behind = newest
                    .as_deref()
                    .filter(|n| crate::upgrade::version_is_newer(n, version));
                stale += usize::from(behind.is_some());
                println!(
                    "  ✓ {}  —  {}{}{}",
                    p.label(),
                    if zh { "扩展 " } else { "extension " },
                    version,
                    stale_note(behind, p.last_active, now, zh)
                );
            }
            None => println!(
                "  ✗ {}  —  {}",
                p.label(),
                if zh { "未安装" } else { "missing" }
            ),
        }
    }
    if stale > 0 {
        println!(
            "  {}",
            if zh {
                "! 标「旧版」的 profile：Chrome 只在 profile 打开时才更新它的扩展。\n    打开那个 profile → chrome://extensions → 打开「开发者模式」→ 点「更新」，几秒就好。"
            } else {
                "! Profiles marked \"outdated\": Chrome updates a profile's extensions only while\n    that profile is open. Open it → chrome://extensions → Developer mode → Update."
            }
        );
    }
    if profiles.is_empty() {
        println!(
            "  {}",
            if zh {
                "（没有找到 Chrome profile —— Chrome 装了吗？）"
            } else {
                "(no Chrome profiles found — is Chrome installed?)"
            }
        );
    }

    // Enterprise-managed Chrome that BLOCKS our extension ("您的管理员已屏蔽此
    // 内容"): the Web Store install will just fail, so don't send the user there.
    // Explain the block + the escape hatches (allowlist / CDP path / unmanaged
    // Chrome) and stop. Only when nothing is installed yet — if some profile
    // already has it, the block doesn't matter for this run.
    if with_ext == 0 && extension_blocked_by_policy() {
        print_blocked_by_policy_guidance(zh);
        return;
    }

    // Fast path (one click, Codex-parity): exactly one profile is missing the
    // extension and we're on an interactive terminal — open the Web Store page
    // right there and wait for it to connect, skipping the multi-step policy /
    // System-Settings approval wall entirely. The Web Store install auto-updates
    // forever, so the user never updates the extension by hand. The full A/B
    // guide below still covers the multi-profile / silent-policy cases.
    if !all_profiles
        && policy != PolicyState::Active
        && interactive_tty()
        && missing.len() == 1
        && open_store_and_wait(missing[0], zh)
    {
        println!(
            "\n[3/3] {}",
            if zh {
                "✓ 已连接！扩展来自 Chrome 应用商店，之后由 Chrome 自动更新，你什么都不用管。\n  现在就能用了： chrome-use open <url>"
            } else {
                "✓ Connected! The extension is from the Web Store and Chrome keeps it\n  auto-updated — nothing to maintain. Ready to go: chrome-use open <url>"
            }
        );
        return;
    }
    // If the fast path didn't fire or didn't connect in time, the full A/B guide
    // below covers the multi-profile / silent-policy cases.

    println!(
        "\n[3/3] {}",
        if zh {
            "把扩展装进缺失的 profile"
        } else {
            "get the extension into the missing profiles"
        }
    );
    if !old_ids.is_empty() {
        if zh {
            println!(
                "  ! 检测到旧版本留下的过期策略描述文件（已批准但被 Chrome 屏蔽，\n\
                 \x20   装不上任何东西）。请先删除：\n\
                 \x20     系统设置 → 隐私与安全性 → 描述文件 → \"chrome-use connect\" → −"
            );
        } else {
            println!(
                "  ! an OUTDATED policy profile from an earlier release is approved — Chrome\n\
                 \x20   blocks its install source, so it silently does nothing. Remove it first:\n\
                 \x20     System Settings → Privacy & Security → Profiles → \"chrome-use connect\" → −"
            );
        }
        for id in &old_ids {
            println!("     (or: profiles remove -identifier {id})");
        }
    }
    if all_profiles {
        if zh {
            println!(
                "  → 已在 {} 个 profile 里打开商店安装页：{}\n\
                 \x20   在每个窗口点一次「加入 Chrome」即可（Cmd+` 在窗口间切换）。",
                opened.len(),
                opened.join(", ")
            );
            if opened.len() < missing.len() {
                println!(
                    "  ! 有 {} 个 profile 没能自动打开 —— 请自行在其中访问\n\
                     \x20   {STORE_URL}",
                    missing.len() - opened.len()
                );
            }
        } else {
            println!(
                "  → opened the Web Store install page in {} profile(s): {}\n\
                 \x20   Press \"Add to Chrome\" in each window (Cmd+` cycles through them).",
                opened.len(),
                opened.join(", ")
            );
            if opened.len() < missing.len() {
                println!(
                    "  ! {} profile(s) could not be opened automatically — visit\n\
                     \x20   {STORE_URL} in them yourself.",
                    missing.len() - opened.len()
                );
            }
        }
    } else if policy == PolicyState::Active {
        if zh {
            println!("  ✓ 静默安装策略已生效。重启一次 Chrome，缺失的 profile 会全部自动装上。");
        } else {
            println!(
                "  ✓ the silent-install policy is active. Restart Chrome once and every\n\
                 \x20   missing profile installs the extension automatically."
            );
        }
    } else {
        match mobileconfig {
            Some(Ok(path)) => {
                if zh {
                    println!("  二选一：");
                    println!(
                        "  A) 静默、一次覆盖全部 profile{}：批准我们刚{}的策略描述文件\n\
                         \x20    （{}）\n\
                         \x20      系统设置 → 隐私与安全性 → 描述文件\n\
                         \x20      → 双击 \"chrome-use connect\"（leeguoo.com）→ 安装…\n\
                         \x20    然后重启 Chrome：现有和将来新建的每个 profile 都会自动装上\n\
                         \x20    并保持更新，之后再也不用点任何东西。",
                        if cfg!(target_os = "macos") {
                            ""
                        } else {
                            "（仅 macOS）"
                        },
                        if no_open { "写好" } else { "打开" },
                        path.display()
                    );
                    println!("{}", managed_mode_tradeoff(zh));
                    println!(
                        "  B) 每个 profile 点一下：chrome-use extension install --all-profiles\n\
                         \x20    会在每个缺失的 profile 里打开商店安装页 —— 逐个点「加入 Chrome」。\n\
                         \x20    Chrome 不会进入受管理状态，扩展仍由商店自动更新。"
                    );
                } else {
                    println!("  Pick ONE:");
                    println!(
                        "  A) Silent, all profiles at once{}: approve the policy we just {}\n\
                         \x20    ({})\n\
                         \x20      System Settings → Privacy & Security → Profiles\n\
                         \x20      → \"chrome-use connect\" (leeguoo.com) → double-click → Install…\n\
                         \x20    Then restart Chrome: every profile — current and future — gets the\n\
                         \x20    extension installed and auto-updated. Nothing else to click, ever.",
                        if cfg!(target_os = "macos") { "" } else { " (macOS)" },
                        if no_open { "wrote" } else { "opened" },
                        path.display()
                    );
                    println!("{}", managed_mode_tradeoff(zh));
                    println!(
                        "  B) One click per profile: chrome-use extension install --all-profiles\n\
                         \x20    opens the Web Store page inside each missing profile — press\n\
                         \x20    \"Add to Chrome\" in each. Chrome stays unmanaged and the Store\n\
                         \x20    keeps the extension updated."
                    );
                }
                if cfg!(target_os = "macos") && !no_open && interactive_tty() {
                    guide_through_approval(zh);
                }
            }
            Some(Err(e)) => {
                if zh {
                    println!("  ! 策略描述文件写入失败：{e}");
                    println!(
                        "  退路：chrome-use extension install --all-profiles（每个 profile\n\
                         \x20 点一下），或自行在各 profile 里打开 {STORE_URL}"
                    );
                } else {
                    println!("  ! could not write the policy profile: {e}");
                    println!(
                        "  Fallback: chrome-use extension install --all-profiles (one click per\n\
                         \x20 profile), or open {STORE_URL} in each profile yourself."
                    );
                }
            }
            // `--no-profile`: the user opted out of managed mode, so there is no
            // policy to approve — say what to do instead of printing nothing (#187).
            None => {
                if zh {
                    println!(
                        "  已跳过策略描述文件（--no-profile）：Chrome 不会进入受管理状态，\n\
                         \x20 「使用安全 DNS」也不受影响。改为每个 profile 手动装一次扩展：\n\
                         \x20   chrome-use extension install --all-profiles\n\
                         \x20   （或自行在各 profile 里打开 {STORE_URL} 点「加入 Chrome」）"
                    );
                } else {
                    println!(
                        "  Policy profile skipped (--no-profile): Chrome stays unmanaged and your\n\
                         \x20 \"Use secure DNS\" setting is untouched. Install the extension per\n\
                         \x20 profile instead:\n\
                         \x20   chrome-use extension install --all-profiles\n\
                         \x20   (or open {STORE_URL} in each profile and press \"Add to Chrome\")"
                    );
                }
            }
        }
    }

    if zh {
        println!(
            "\n验证：chrome-use browsers\n\
             （profile 开着窗口时才会出现在列表里 —— 扩展只在运行中的 profile 里活动）"
        );
    } else {
        println!(
            "\nverify:  chrome-use browsers\n\
             (a profile appears there once one of its windows is open — the extension\n\
             \x20only runs in profiles that are running)"
        );
    }
}

/// stdin+stderr are TTYs → a wait/confirm flow is safe (same rule as silence).
pub fn interactive_tty() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// Chinese UI for the human-facing setup/guide text? Honors CHROME_USE_LANG
/// (`zh`/`en` override), then the POSIX locale chain. JSON output stays
/// English — it's for agents, and keys/values are contract, not prose.
pub fn ui_zh() -> bool {
    if let Ok(explicit) = std::env::var("CHROME_USE_LANG") {
        if !explicit.is_empty() {
            return explicit.to_lowercase().starts_with("zh");
        }
    }
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .find(|v| !v.is_empty())
        .is_some_and(|v| v.to_lowercase().starts_with("zh"))
}

/// The closed loop around the ONE manual step — this is where users get lost:
/// `open <file>.mobileconfig` only QUEUES the profile. No window appears,
/// System Settings does not open itself, and the queued item silently EXPIRES
/// after ~8 minutes. Left alone, most people never find it. So: land the user
/// on the exact Settings pane, wait right here for the approval to appear,
/// restart Chrome for them (session preserved) so the policy applies NOW
/// instead of "someday", and show the extension reaching their profiles until
/// coverage is done. TTY-only; JSON/agent/`--no-open` runs skip it.
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn guide_through_approval(zh: bool) {
    use std::io::Write as _;
    use std::time::{Duration, Instant};

    // Deep-link straight to the pane the queued profile is sitting in.
    open_url("x-apple.systempreferences:com.apple.preferences.configurationprofiles");

    if zh {
        eprintln!(
            "\n  系统设置已打开并停在「描述文件」面板。在「已下载」下面\n\
             \x20 双击 \"chrome-use connect\" → 安装…（macOS 会要求输入 Mac 密码 ——\n\
             \x20 这是 Apple 的批准步骤，我们看不到你的密码）。\n\
             \x20 我在这里等你。（Ctrl-C 可以稍后再装；上面的 B 方案也随时可用。）"
        );
        eprint!("  等待批准 ");
    } else {
        eprintln!(
            "\n  System Settings is open on the Profiles pane. Under \"Downloaded\",\n\
             \x20 double-click \"chrome-use connect\" → Install… (macOS asks for your Mac\n\
             \x20 password — that's Apple's approval step, not something we see).\n\
             \x20 I'll wait here. (Ctrl-C to finish later; option B above also works.)"
        );
        eprint!("  waiting for the approval ");
    }
    let deadline = Instant::now() + Duration::from_secs(300);
    let mut approved = false;
    while Instant::now() < deadline {
        if approved_config_profiles().0 {
            approved = true;
            break;
        }
        eprint!(".");
        let _ = std::io::stderr().flush();
        std::thread::sleep(Duration::from_secs(2));
    }
    if !approved {
        if zh {
            eprintln!(
                "\n  ! 5 分钟内没有等到批准 —— 待安装的描述文件可能已过期（macOS 约 8\n\
                 \x20   分钟后丢弃）。重新运行 `chrome-use extension install` 再排一次即可。"
            );
        } else {
            eprintln!(
                "\n  ! not approved within 5 minutes — the queued profile may have expired\n\
                 \x20   (macOS drops it after ~8). Re-run `chrome-use extension install` to\n\
                 \x20   queue it again."
            );
        }
        return;
    }
    eprintln!(
        "{}",
        if zh {
            " ✓ 已批准"
        } else {
            " ✓ approved"
        }
    );

    // The approval lands in managed preferences asynchronously; confirm Chrome
    // will actually see it before promising anything.
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline && managed_policy_state() != PolicyState::Active {
        std::thread::sleep(Duration::from_secs(1));
    }
    if managed_policy_state() != PolicyState::Active {
        if zh {
            eprintln!(
                "  ! 批准成功，但策略还没同步到 Chrome 的受管配置 —— 等一两分钟后\n\
                 \x20   自行重启 Chrome 即可。"
            );
        } else {
            eprintln!(
                "  ! approved, but the policy hasn't reached Chrome's managed preferences\n\
                 \x20   yet — give it a minute, then restart Chrome yourself."
            );
        }
        return;
    }
    eprintln!(
        "{}",
        if zh {
            "  ✓ 策略已生效 —— Chrome 会把扩展装进每一个 profile"
        } else {
            "  ✓ policy active — Chrome now installs the extension into every profile"
        }
    );

    // Apply it NOW instead of leaving a "restart Chrome later" chore.
    eprint!(
        "{}",
        if zh {
            "  现在重启 Chrome 让它立即生效（标签页会自动恢复）？[Y/n] "
        } else {
            "  Restart Chrome to apply it (your tabs are restored automatically)? [Y/n] "
        }
    );
    let _ = std::io::stderr().flush();
    let mut input = String::new();
    let restart = std::io::stdin().read_line(&mut input).is_ok() && {
        let a = input.trim().to_lowercase();
        a.is_empty() || a == "y" || a == "yes"
    };
    if !restart {
        eprintln!(
            "{}",
            if zh {
                "  好的 —— 下次重启 Chrome 时扩展会自动装上。"
            } else {
                "  OK — the extension installs on Chrome's next restart."
            }
        );
        return;
    }
    match crate::silence::restart_chrome_preserving_session() {
        Ok(true) => {}
        Ok(false) => {
            eprintln!(
                "{}",
                if zh {
                    "  Chrome 没在运行 —— 每个 profile 会在打开时自动装上扩展。"
                } else {
                    "  Chrome isn't running — each profile picks the extension up when opened."
                }
            );
            return;
        }
        Err(e) => {
            eprintln!("  ! {e}");
            return;
        }
    }

    // Chrome applies the forcelist per profile as each profile session starts,
    // so restored profiles fill in over the next seconds — show it happening.
    eprint!(
        "{}",
        if zh {
            "  Chrome 已重启；正在看着扩展铺到各个 profile "
        } else {
            "  Chrome restarted; watching the extension reach your profiles "
        }
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    let (mut done, mut total) = (0usize, 0usize);
    while Instant::now() < deadline {
        let profiles = chrome_profiles();
        total = profiles.len();
        done = profiles.iter().filter(|p| p.extension.is_some()).count();
        if total > 0 && done == total {
            break;
        }
        eprint!(".");
        let _ = std::io::stderr().flush();
        std::thread::sleep(Duration::from_secs(3));
    }
    eprintln!();
    if total > 0 && done == total {
        if zh {
            eprintln!("  ✓ 全部 {total} 个 profile 都装上扩展了。安装完成。");
        } else {
            eprintln!("  ✓ all {total} profiles have the extension. Setup complete.");
        }
    } else if zh {
        eprintln!(
            "  ✓ 目前 {done}/{total} 个 profile 已装上。其余的会在你下次打开它们的\n\
             \x20   瞬间自动装上（Chrome 按 profile 加载时应用策略）—— 之后再也不用\n\
             \x20   点任何东西。"
        );
    } else {
        eprintln!(
            "  ✓ {done}/{total} profiles have it so far. The rest install the moment you\n\
             \x20   next open them (Chrome applies the policy per profile as it loads) —\n\
             \x20   nothing more to click, ever."
        );
    }
}

/// Parse only the current UID's recognized browser main processes, never helpers or unrelated commands.
/// `ps` loses shell quoting, so a data path extends to the next flag or line end.
#[cfg(not(target_os = "windows"))]
fn custom_user_data_dirs(cmdlines: &str, current_uid: u32, home: Option<&Path>) -> Vec<PathBuf> {
    let mut result = Vec::new();
    for line in cmdlines.lines() {
        let Some((uid, line)) = line.trim_start().split_once(char::is_whitespace) else {
            continue;
        };
        if uid.parse::<u32>().ok() != Some(current_uid) {
            continue;
        }
        let line = line.trim_start();
        if line.contains("--type=") {
            continue;
        }
        let executable = line
            .split(" --")
            .next()
            .unwrap_or("")
            .trim()
            .trim_matches(['\'', '"']);
        if executable.chars().any(char::is_whitespace)
            && !executable.contains(".app/Contents/MacOS/")
        {
            continue;
        }
        let name = executable.rsplit('/').next().unwrap_or("");
        if !matches!(
            name,
            "Google Chrome"
                | "Google Chrome Beta"
                | "Google Chrome Dev"
                | "Google Chrome Canary"
                | "Chromium"
                | "Microsoft Edge"
                | "Microsoft Edge Beta"
                | "Microsoft Edge Dev"
                | "Microsoft Edge Canary"
                | "Brave Browser"
                | "chrome"
                | "google-chrome"
                | "google-chrome-stable"
                | "google-chrome-beta"
                | "google-chrome-unstable"
                | "chromium"
                | "chromium-browser"
                | "microsoft-edge"
                | "microsoft-edge-stable"
                | "microsoft-edge-beta"
                | "microsoft-edge-dev"
                | "brave"
                | "brave-browser"
        ) {
            continue;
        }
        let Some((_, value)) = line.split_once(" --user-data-dir=") else {
            continue;
        };
        let value = value
            .split(" --")
            .next()
            .unwrap_or("")
            .trim()
            .trim_matches(['\'', '"']);
        if let Some(path) = expand_user_data_dir(value, home) {
            if path.is_absolute() && !result.contains(&path) {
                result.push(path);
            }
        }
    }
    result
}

/// Expand a home-relative path without guessing shell variables or another user's home.
#[cfg(not(target_os = "windows"))]
fn expand_user_data_dir(value: &str, home: Option<&Path>) -> Option<PathBuf> {
    if value.is_empty() || value.contains('$') {
        return None;
    }
    if value == "~" {
        return home.map(Path::to_path_buf);
    }
    if let Some(rest) = value.strip_prefix("~/") {
        return home.map(|home| home.join(rest));
    }
    if value.starts_with('~') {
        return None;
    }
    Some(PathBuf::from(value))
}

/// Validate explicit roots before discovery so invalid input cannot cause partial installation.
#[cfg(not(target_os = "windows"))]
fn explicit_user_data_dirs(args: &[String], home: Option<&Path>) -> Result<Vec<PathBuf>, String> {
    let mut result = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let value = if arg == "--user-data-dir" {
            args.next()
                .ok_or("--user-data-dir requires a path")?
                .as_str()
        } else if let Some(value) = arg.strip_prefix("--user-data-dir=") {
            value
        } else {
            continue;
        };
        if value.starts_with("--") {
            return Err("--user-data-dir requires a path".into());
        }
        let path = expand_user_data_dir(value, home)
            .ok_or_else(|| format!("cannot expand --user-data-dir: {value}"))?;
        let path = std::fs::canonicalize(&path)
            .map_err(|e| format!("invalid --user-data-dir {}: {e}", path.display()))?;
        if !path.is_dir() {
            return Err(format!(
                "--user-data-dir is not a directory: {}",
                path.display()
            ));
        }
        result.push(path);
    }
    result.sort();
    result.dedup();
    Ok(result)
}

/// Collect explicit roots and running custom browsers before writing any manifests.
/// Explicit roots must exist; discovery never creates a missing browser data root.
#[derive(Debug, Default)]
struct InstallUserDataDirs {
    #[cfg(not(target_os = "windows"))]
    explicit: Vec<PathBuf>,
    #[cfg(not(target_os = "windows"))]
    discovered: Vec<PathBuf>,
}

fn install_user_data_dirs(args: &[String]) -> Result<InstallUserDataDirs, String> {
    #[cfg(target_os = "windows")]
    {
        if args
            .iter()
            .any(|arg| arg == "--user-data-dir" || arg.starts_with("--user-data-dir="))
        {
            return Err("extension install --user-data-dir is supported only on macOS/Linux; Windows uses HKCU native-host registration".into());
        }
        Ok(InstallUserDataDirs::default())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let home = dirs::home_dir();
        let explicit = explicit_user_data_dirs(args, home.as_deref())?;
        let mut result = Vec::new();
        // Scripted installs into a private HOME (the acceptance rigs) must not
        // rewrite the host manifests of other running browsers.
        let scan = std::env::var_os("CHROME_USE_NO_BROWSER_SCAN").is_none();
        match scan.then(|| std::process::Command::new("ps").args(["-axww", "-o", "uid=,command="]).output()) {
            None => {}
            Some(Ok(output)) if output.status.success() => {
                for path in custom_user_data_dirs(&String::from_utf8_lossy(&output.stdout), unsafe { libc::getuid() }, home.as_deref()) {
                    // Discovery is best-effort: a browser that quit since the scan
                    // must not fail the install for the default directories.
                    if let Ok(path) = std::fs::canonicalize(&path) {
                        if path.is_dir() {
                            result.push(path);
                        }
                    }
                }
            }
            Some(_) => eprintln!("Warning: could not scan running browsers; use extension install --user-data-dir <path> for custom Chrome data directories."),
        }
        result.sort();
        result.dedup();
        result.retain(|path| !explicit.contains(path));
        Ok(InstallUserDataDirs {
            explicit,
            discovered: result,
        })
    }
}

/// Read back the actual manifest instead of treating a successful write as verification.
#[cfg(not(target_os = "windows"))]
fn verify_host_manifest(path: &Path, host: &str, launcher: &Path) -> Result<(), String> {
    let check = || -> Result<(), String> {
        let body = crate::foreign_file::read(path).map_err(|e| e.to_string())?;
        let manifest: serde_json::Value =
            serde_json::from_slice(&body).map_err(|e| e.to_string())?;
        let expected_path = launcher.to_str().ok_or("launcher path is not UTF-8")?;
        if manifest["name"].as_str() != Some(host)
            || manifest["path"].as_str() != Some(expected_path)
        {
            return Err("manifest name or path mismatch".into());
        }
        Ok(())
    };
    check().map_err(|e| {
        format!(
            "native-host manifest verification failed at {}: {e}",
            path.display()
        )
    })
}

/// Write the launcher script + native-messaging host manifest(s) (macOS/Linux),
/// or register the host in the Windows registry (Windows).
fn install_native_host() -> Result<Vec<String>, String> {
    let custom_dirs = install_user_data_dirs(&[])?;
    install_native_host_with_dirs(&custom_dirs)
}

/// Include custom data roots because these browsers do not read default host directories.
fn install_native_host_with_dirs(custom_dirs: &InstallUserDataDirs) -> Result<Vec<String>, String> {
    let home = dirs::home_dir().ok_or("no home dir")?;
    let ab_dir = home.join(".chrome-use");
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;

    #[cfg(target_os = "windows")]
    {
        let _ = custom_dirs;
        std::fs::create_dir_all(&ab_dir).map_err(|e| e.to_string())?;
        install_native_host_windows(&ab_dir, &exe)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let mut manifest_dirs: Vec<PathBuf> = native_messaging_dirs()
            .into_iter()
            .filter(|dir| dir.parent().is_some_and(Path::is_dir))
            .collect();
        manifest_dirs.extend(
            custom_dirs
                .explicit
                .iter()
                .map(|dir| dir.join("NativeMessagingHosts")),
        );
        manifest_dirs.sort();
        manifest_dirs.dedup();
        let discovered: Vec<_> = custom_dirs
            .discovered
            .iter()
            .map(|dir| dir.join("NativeMessagingHosts"))
            .filter(|dir| !manifest_dirs.contains(dir))
            .collect();
        let custom_roots: Vec<_> = custom_dirs
            .explicit
            .iter()
            .chain(&custom_dirs.discovered)
            .cloned()
            .collect();
        let relay_dir = relay_url_override(std::env::var_os("CHROME_USE_RELAY_DIR"))?
            .and_then(|path| path.parent().map(Path::to_path_buf));
        install_native_host_unix(
            &ab_dir,
            &exe,
            &manifest_dirs,
            &discovered,
            &custom_roots,
            &home,
            relay_dir.as_deref(),
        )
    }
}

/// macOS/Linux: write an `nm-host.sh` launcher and drop a host manifest into
/// each supplied default or custom directory. Discovered directories are best-effort;
/// required directories fail installation. Record custom roots for offline uninstall.
/// Keep the installation's home and relay registry when Chrome starts the host
/// with its own environment, including for a private-HOME acceptance profile.
#[cfg(not(target_os = "windows"))]
fn install_native_host_unix(
    ab_dir: &std::path::Path,
    exe: &std::path::Path,
    manifest_dirs: &[PathBuf],
    discovered_dirs: &[PathBuf],
    custom_roots: &[PathBuf],
    home: &Path,
    relay_dir: Option<&Path>,
) -> Result<Vec<String>, String> {
    let script = native_host_launcher(exe, home, relay_dir)?;
    std::fs::create_dir_all(ab_dir).map_err(|e| e.to_string())?;
    // Chrome execs the manifest `path` directly with the calling extension's
    // origin as argv[1]; a launcher lets us run the binary in __nm-host mode
    // regardless of how/where chrome-use is installed.
    let launcher = ab_dir.join("nm-host.sh");
    std::fs::write(&launcher, script).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
    }

    // Write a manifest under EVERY accepted host name (both point to the same
    // launcher + allowed extensions), so any extension version's
    // `connectNative(<its host name>)` finds a matching host json.
    let mut written = Vec::new();
    for (dir, optional) in manifest_dirs
        .iter()
        .map(|dir| (dir, false))
        .chain(discovered_dirs.iter().map(|dir| (dir, true)))
    {
        let install_dir = || -> Result<Vec<String>, String> {
            let mut paths = Vec::new();
            let parent = dir.parent().ok_or("host directory has no parent")?;
            if !parent.is_dir() {
                return Err(format!(
                    "browser data directory no longer exists: {}",
                    parent.display()
                ));
            }
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            for host in HOST_NAMES {
                let manifest = serde_json::json!({
                    "name": host,
                    "description": "chrome-use connect — native messaging host",
                    "path": launcher.display().to_string(),
                    "type": "stdio",
                    "allowed_origins": [
                        format!("chrome-extension://{EXTENSION_ID}/"),
                        format!("chrome-extension://{STORE_EXTENSION_ID}/"),
                    ],
                });
                let body = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
                let path = dir.join(format!("{host}.json"));
                std::fs::write(&path, &body).map_err(|e| e.to_string())?;
                // Record even a partial registration so uninstall can remove it later.
                if custom_roots.iter().any(|root| root == parent) {
                    if let Err(e) =
                        record_custom_host_dir(&ab_dir.join("custom-host-dirs.json"), parent)
                    {
                        eprintln!("Warning: could not record custom data directory {}: {e}; uninstall may leave its host manifests behind.", parent.display());
                    }
                }
                verify_host_manifest(&path, host, &launcher)?;
                paths.push(path.display().to_string());
            }
            Ok(paths)
        };
        match install_dir() {
            Ok(paths) => written.extend(paths),
            Err(e) if optional => eprintln!("Warning: skipping discovered data directory {}: {e}; retry with extension install --user-data-dir \"{}\".", dir.parent().unwrap_or(dir).display(), dir.parent().unwrap_or(dir).display()),
            Err(e) => return Err(format!("{}: {e}", dir.display())),
        }
    }
    if written.is_empty() {
        return Err("no Chrome/Chromium NativeMessagingHosts directory found".into());
    }
    Ok(written)
}

/// Quote paths as literal shell strings; a path is data even when it
/// contains quotes, substitutions or backticks. The status parser decodes the
/// same double-quoted form without executing any shell text.
#[cfg(not(target_os = "windows"))]
fn native_host_launcher(
    exe: &Path,
    home: &Path,
    relay_dir: Option<&Path>,
) -> Result<String, String> {
    fn quoted(path: &Path) -> Result<String, String> {
        let value = path
            .to_str()
            .ok_or("native-host launcher paths must be UTF-8")?;
        if !path.is_absolute() || value.contains(['\n', '\r', '\0']) {
            return Err(
                "native-host launcher paths must be absolute and contain no line breaks or NUL"
                    .into(),
            );
        }
        let escaped = value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('$', "\\$")
            .replace('`', "\\`");
        Ok(format!("\"{escaped}\""))
    }
    let registry = match relay_dir {
        Some(path) => format!("export CHROME_USE_RELAY_DIR={}\n", quoted(path)?),
        None => "unset CHROME_USE_RELAY_DIR\n".to_string(),
    };
    Ok(format!("#!/bin/sh\n# chrome-use native-messaging host launcher (auto-generated)\nexport HOME={}\n{registry}exec {} __nm-host \"$@\"\n", quoted(home)?, quoted(exe)?))
}

/// Windows: write host manifest(s) under `~/.chrome-use` whose `path` points
/// straight at `chrome-use.exe` (Chrome runs it directly, and main() enters
/// __nm-host mode when argv[1] is a `chrome-extension://…` origin), then
/// register each manifest under every Chromium-family browser's per-user
/// `NativeMessagingHosts` registry key.
#[cfg(target_os = "windows")]
fn install_native_host_windows(
    ab_dir: &std::path::Path,
    exe: &std::path::Path,
) -> Result<Vec<String>, String> {
    let mut registered = Vec::new();
    for host in HOST_NAMES {
        let manifest = serde_json::json!({
            "name": host,
            "description": "chrome-use connect — native messaging host",
            "path": exe.display().to_string(),
            "type": "stdio",
            "allowed_origins": [
                format!("chrome-extension://{EXTENSION_ID}/"),
                format!("chrome-extension://{STORE_EXTENSION_ID}/"),
            ],
        });
        let body = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
        let manifest_path = ab_dir.join(format!("{host}.json"));
        std::fs::write(&manifest_path, &body).map_err(|e| e.to_string())?;
        let mp = manifest_path.display().to_string();
        for key in win_browser_nmh_keys(host) {
            if win_reg_add(&key, &mp) {
                registered.push(format!("{key} -> {mp}"));
            }
        }
    }
    if registered.is_empty() {
        return Err(
            "failed to register the native-messaging host in the Windows registry \
                    (reg.exe returned an error for every browser key)"
                .into(),
        );
    }
    Ok(registered)
}

/// Per-user (HKCU) `NativeMessagingHosts` registry keys for the Chromium-family
/// browsers, for one host name. Writing to a browser that isn't installed is
/// harmless — the key is simply never read.
#[cfg(target_os = "windows")]
fn win_browser_nmh_keys(host: &str) -> Vec<String> {
    [
        r"Software\Google\Chrome\NativeMessagingHosts",
        r"Software\Chromium\NativeMessagingHosts",
        r"Software\Microsoft\Edge\NativeMessagingHosts",
        r"Software\BraveSoftware\Brave-Browser\NativeMessagingHosts",
    ]
    .iter()
    .map(|base| format!(r"HKCU\{base}\{host}"))
    .collect()
}

/// `reg add "<key>" /ve /t REG_SZ /d "<manifest path>" /f` — set the key's
/// default value to the manifest path. Returns whether reg.exe succeeded.
#[cfg(target_os = "windows")]
fn win_reg_add(key: &str, manifest_path: &str) -> bool {
    std::process::Command::new("reg")
        .args(["add", key, "/ve", "/t", "REG_SZ", "/d", manifest_path, "/f"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// `reg delete "<key>" /f`. Returns whether reg.exe succeeded (missing key also
/// reports failure, which the caller ignores).
#[cfg(target_os = "windows")]
fn win_reg_delete(key: &str) -> bool {
    std::process::Command::new("reg")
        .args(["delete", key, "/f"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Write a Chrome configuration profile that force-installs `ab-connect` from
/// [`UPDATE_URL`], and (unless `no_open`) `open` it so the user approves it once
/// in System Settings. Returns the profile path. macOS only — elsewhere it
/// returns an error and the caller prints the manual fallback.
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn install_force_install_profile(no_open: bool) -> Result<PathBuf, String> {
    if !cfg!(target_os = "macos") {
        return Err("force-install profile is macOS-only; on Linux set Chrome's \
                    ExtensionInstallForcelist policy JSON, or Load unpacked from chrome://extensions"
            .into());
    }
    let home = dirs::home_dir().ok_or("no home dir")?;
    let ab_dir = home.join(".chrome-use");
    std::fs::create_dir_all(&ab_dir).map_err(|e| e.to_string())?;
    let path = ab_dir.join("ab-connect.mobileconfig");
    std::fs::write(&path, force_install_mobileconfig()).map_err(|e| e.to_string())?;
    if !no_open {
        // `open` queues the profile in System Settings for one-time approval.
        let _ = std::process::Command::new("open").arg(&path).status();
    }
    Ok(path)
}

/// The `.mobileconfig` payload: a user-scope Chrome policy that force-installs
/// the extension from the Chrome Web Store. User scope installs without admin —
/// just a one-time approval click. Must use the STORE id (the Web Store update
/// server serves the published extension under the id it assigned, not the local
/// Load-unpacked id).
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn force_install_mobileconfig() -> String {
    let forcelist = format!("{STORE_EXTENSION_ID};{UPDATE_URL}");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>PayloadContent</key>
  <array>
    <dict>
      <key>PayloadType</key><string>com.google.Chrome</string>
      <key>PayloadVersion</key><integer>1</integer>
      <key>PayloadIdentifier</key><string>{PROFILE_ID}.chrome</string>
      <key>PayloadUUID</key><string>{PROFILE_PAYLOAD_UUID}</string>
      <key>PayloadEnabled</key><true/>
      <key>PayloadDisplayName</key><string>chrome-use connect (Chrome)</string>
      <key>ExtensionInstallForcelist</key>
      <array>
        <string>{forcelist}</string>
      </array>
    </dict>
  </array>
  <key>PayloadType</key><string>Configuration</string>
  <key>PayloadVersion</key><integer>1</integer>
  <key>PayloadIdentifier</key><string>{PROFILE_ID}</string>
  <key>PayloadUUID</key><string>{PROFILE_UUID}</string>
  <key>PayloadDisplayName</key><string>chrome-use connect</string>
  <key>PayloadDescription</key><string>Installs the chrome-use connect extension into every Chrome profile (current and future) so chrome-use can drive your logged-in Chrome. No token, no per-use confirmation.</string>
  <key>PayloadOrganization</key><string>leeguoo.com</string>
  <key>PayloadScope</key><string>User</string>
  <key>PayloadRemovalDisallowed</key><false/>
</dict>
</plist>
"#
    )
}

/// Remove the generated `.mobileconfig` file (the profile itself is removed by
/// the user from System Settings, or via `profiles remove`).
fn remove_force_install_profile() -> bool {
    dirs::home_dir()
        .map(|h| h.join(".chrome-use").join("ab-connect.mobileconfig"))
        .filter(|p| p.exists())
        .map(|p| std::fs::remove_file(&p).is_ok())
        .unwrap_or(false)
}

/// Persist data roots (not host directories) for status and uninstall without a running browser.
#[cfg(not(target_os = "windows"))]
fn read_custom_host_dirs(record: &Path) -> Result<Vec<PathBuf>, String> {
    match std::fs::read(record) {
        Ok(body) => serde_json::from_slice(&body).map_err(|e| format!("{}: {e}", record.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("{}: {e}", record.display())),
    }
}

#[cfg(not(target_os = "windows"))]
fn record_custom_host_dir(record: &Path, root: &Path) -> Result<(), String> {
    let mut roots = read_custom_host_dirs(record)?;
    roots.push(root.to_path_buf());
    roots.sort();
    roots.dedup();
    let body = serde_json::to_vec_pretty(&roots).map_err(|e| e.to_string())?;
    std::fs::write(record, body).map_err(|e| e.to_string())
}

#[cfg(not(target_os = "windows"))]
fn custom_host_record() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".chrome-use/custom-host-dirs.json"))
}

/// Merge recorded roots only for status and removal; auto-install still checks default dirs.
#[cfg(not(target_os = "windows"))]
fn host_dirs_with_record(mut defaults: Vec<PathBuf>, record: &Path) -> Vec<PathBuf> {
    match read_custom_host_dirs(record) {
        Ok(roots) => defaults.extend(roots.into_iter().map(|root| root.join("NativeMessagingHosts"))),
        Err(e) => eprintln!("Warning: could not read custom host directories: {e}; custom registrations may be omitted."),
    }
    defaults.sort();
    defaults.dedup();
    defaults
}

/// Keep the record on any deletion failure so a subsequent uninstall can retry.
#[cfg(not(target_os = "windows"))]
fn remove_host_manifests_in_dirs(defaults: Vec<PathBuf>, record: &Path) -> usize {
    let record_readable = read_custom_host_dirs(record).is_ok();
    let mut complete = record_readable;
    let mut removed = 0;
    for dir in host_dirs_with_record(defaults, record) {
        for host in HOST_NAMES {
            let path = dir.join(format!("{host}.json"));
            match std::fs::remove_file(&path) {
                Ok(()) => removed += 1,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    complete = false;
                    eprintln!("Warning: could not remove {}: {e}", path.display());
                }
            }
        }
    }
    if complete {
        if let Err(e) = std::fs::remove_file(record) {
            if e.kind() != std::io::ErrorKind::NotFound {
                eprintln!("Warning: could not remove {}: {e}", record.display());
            }
        }
    }
    removed
}

fn remove_host_manifests() -> usize {
    #[cfg(not(target_os = "windows"))]
    {
        let record = custom_host_record().unwrap_or_default();
        remove_host_manifests_in_dirs(native_messaging_dirs(), &record)
    }
    #[cfg(target_os = "windows")]
    {
        let mut n = 0;
        // Windows keeps the manifests under ~/.chrome-use, pointed at by registry keys.
        let dirs: Vec<PathBuf> = dirs::home_dir()
            .map(|h| vec![h.join(".chrome-use")])
            .unwrap_or_default();
        for dir in dirs {
            for host in HOST_NAMES {
                let path = dir.join(format!("{host}.json"));
                if path.exists() && std::fs::remove_file(&path).is_ok() {
                    n += 1;
                }
            }
        }
        // Also drop the registry keys that pointed at those manifests.
        for host in HOST_NAMES {
            for key in win_browser_nmh_keys(host) {
                let _ = win_reg_delete(&key);
            }
        }
        n
    }
}

/// Per-OS NativeMessagingHosts directories for Chrome + Chromium-family
/// browsers. Windows registers hosts in the registry instead, so this is
/// unused there.
#[cfg(not(target_os = "windows"))]
fn native_messaging_dirs() -> Vec<PathBuf> {
    let mut dirs_out = Vec::new();
    #[cfg(target_os = "macos")]
    {
        if let Some(app_support) = dirs::config_dir() {
            for sub in [
                "Google/Chrome",
                "Google/Chrome Beta",
                "Google/Chrome Canary",
                "Chromium",
                "Microsoft Edge",
                "BraveSoftware/Brave-Browser",
            ] {
                dirs_out.push(app_support.join(sub).join("NativeMessagingHosts"));
            }
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(config) = dirs::config_dir() {
            for sub in [
                "google-chrome",
                "chromium",
                "microsoft-edge",
                "BraveSoftware/Brave-Browser",
            ] {
                dirs_out.push(config.join(sub).join("NativeMessagingHosts"));
            }
        }
    }
    dirs_out
}

/// Health of the native-messaging host launcher — the `nm-host.sh` that Chrome
/// execs to reach the CLI. The classic silent failure: the launcher is
/// generated with `exec "<current binary>"` at install time, so if that binary
/// later moves or is deleted (e.g. a `cargo clean` on a dev build, or an
/// installer that relocated the release), Chrome's `connectNative` fails
/// instantly and the relay never connects — while `browsers` only reports
/// "no connected profiles", giving no hint of the real cause.
#[derive(Debug, Clone, Default)]
pub struct NativeHostReport {
    /// Installed `*.json` host manifests (empty ⇒ host not registered at all).
    pub manifests: Vec<PathBuf>,
    /// Launcher script path the manifests point at (`~/.chrome-use/nm-host.sh`).
    pub launcher: Option<PathBuf>,
    pub launcher_exists: bool,
    pub launcher_executable: bool,
    /// Binary the launcher `exec`s, parsed from its script body.
    pub target_bin: Option<String>,
    pub target_exists: bool,
    pub target_executable: bool,
    /// The launcher points into a `target/debug|release` build tree — fragile:
    /// a `cargo clean`/rebuild elsewhere will delete it out from under Chrome.
    pub target_is_dev_build: bool,
}

impl NativeHostReport {
    /// The launcher resolves to a runnable binary.
    pub fn is_healthy(&self) -> bool {
        self.launcher_exists
            && self.launcher_executable
            && self.target_exists
            && self.target_executable
    }
}

/// Extract the binary path from a native-host launcher script body, i.e. the
/// `<path>` in `exec "<path>" __nm-host "$@"`. Pure so it can be unit-tested.
#[cfg_attr(target_os = "windows", allow(dead_code))]
pub fn parse_launcher_target(script: &str) -> Option<String> {
    for line in script.lines() {
        let line = line.trim();
        let rest = match line.strip_prefix("exec ") {
            Some(r) => r.trim(),
            None => continue,
        };
        // Quoted form: exec "…/chrome-use" __nm-host "$@"
        if let Some(after) = rest.strip_prefix('"') {
            let mut path = String::new();
            let mut chars = after.chars();
            while let Some(ch) = chars.next() {
                match ch {
                    '"' => return Some(path),
                    '\\' => {
                        let next = chars.next()?;
                        if !matches!(next, '$' | '`' | '"' | '\\') {
                            path.push('\\');
                        }
                        path.push(next);
                    }
                    _ => path.push(ch),
                }
            }
            return None;
        }
        // Unquoted fallback: exec /path/chrome-use __nm-host "$@"
        if let Some(tok) = rest.split_whitespace().next() {
            return Some(tok.to_string());
        }
    }
    None
}

#[cfg(not(target_os = "windows"))]
fn path_is_executable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

/// Inspect the native-messaging host launcher and the binary it targets.
/// Drives the `chrome-use doctor` native-host check.
pub fn native_host_report() -> NativeHostReport {
    let mut report = NativeHostReport {
        manifests: installed_host_manifests(),
        ..Default::default()
    };

    // The launcher path is authoritative from the manifest (not assumed), so a
    // manifest that points somewhere unexpected is still diagnosed correctly.
    let launcher = report
        .manifests
        .iter()
        .find_map(|m| {
            let body = crate::foreign_file::read_to_string(m).ok()?;
            let v: serde_json::Value = serde_json::from_str(&body).ok()?;
            v.get("path")?.as_str().map(PathBuf::from)
        })
        .or_else(|| dirs::home_dir().map(|h| h.join(".chrome-use").join("nm-host.sh")));

    if let Some(launcher) = launcher {
        report.launcher_exists = launcher.exists();
        #[cfg(target_os = "windows")]
        {
            report.launcher_executable = launcher.is_file();
        }
        #[cfg(not(target_os = "windows"))]
        {
            report.launcher_executable = path_is_executable(&launcher);
        }
        // Windows: the manifest `path` IS the target binary (chrome-use.exe) —
        // there is no shell launcher to parse, so treat it as the target.
        #[cfg(target_os = "windows")]
        {
            let bin = launcher.display().to_string();
            report.target_exists = launcher.exists();
            report.target_executable = launcher.is_file();
            report.target_is_dev_build =
                bin.contains(r"\target\debug\") || bin.contains(r"\target\release\");
            report.target_bin = Some(bin);
        }
        #[cfg(not(target_os = "windows"))]
        if let Ok(script) = std::fs::read_to_string(&launcher) {
            if let Some(bin) = parse_launcher_target(&script) {
                let bin_path = Path::new(&bin);
                report.target_exists = bin_path.exists();
                report.target_executable = path_is_executable(bin_path);
                report.target_is_dev_build =
                    bin.contains("/target/debug/") || bin.contains("/target/release/");
                report.target_bin = Some(bin);
            }
        }
        report.launcher = Some(launcher);
    }

    report
}

/// Rewrite the native-messaging host launcher + manifests to point at the
/// CURRENTLY running binary. Public repair entry point for `doctor --fix` and
/// self-heal paths. Returns the manifest paths written.
pub fn reinstall_native_host() -> Result<Vec<String>, String> {
    install_native_host()
}

fn installed_host_manifests() -> Vec<PathBuf> {
    let mut out = Vec::new();
    #[cfg(target_os = "windows")]
    let dirs: Vec<PathBuf> = dirs::home_dir()
        .map(|h| vec![h.join(".chrome-use")])
        .unwrap_or_default();
    #[cfg(not(target_os = "windows"))]
    let dirs: Vec<PathBuf> = custom_host_record()
        .map(|record| host_dirs_with_record(native_messaging_dirs(), &record))
        .unwrap_or_else(native_messaging_dirs);
    for dir in dirs {
        for host in HOST_NAMES {
            let path = dir.join(format!("{host}.json"));
            if path.exists() {
                out.push(path);
            }
        }
    }
    out
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChromeExtensionStatus {
    pub(crate) id: String,
    name: Option<String>,
    version: Option<String>,
    path: Option<String>,
    profile_file: String,
    idle_version: Option<String>,
    idle_path: Option<String>,
    active_permissions: Vec<String>,
    pub(crate) disable_reasons: Vec<String>,
    active_bit: Option<bool>,
    from_webstore: Option<bool>,
    /// Chrome's install location for the extension (`location` in the
    /// profile's Preferences): Chromium's `ManifestLocation`, where 7 is
    /// `EXTERNAL_POLICY_DOWNLOAD` and 9 `EXTERNAL_POLICY` (#910).
    #[serde(skip_serializing_if = "Option::is_none")]
    location: Option<i64>,
}

impl ChromeExtensionStatus {
    /// Installed by policy (the building icon in chrome://extensions): the
    /// extension's own row has no Update or Remove control (#910). Read per
    /// profile, so it holds for a profile whose policy comes from somewhere
    /// other than this Mac's forcelist (a cloud-managed work profile).
    pub(crate) fn policy_installed(&self) -> bool {
        matches!(self.location, Some(7) | Some(9))
    }
}

fn chrome_profile_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    #[cfg(not(target_os = "windows"))]
    if let Some(config) = dirs::config_dir() {
        #[cfg(target_os = "macos")]
        {
            for sub in [
                "Google/Chrome",
                "Google/Chrome Beta",
                "Google/Chrome Canary",
                "Chromium",
            ] {
                roots.push(config.join(sub));
            }
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            for sub in [
                "google-chrome",
                "google-chrome-beta",
                "google-chrome-unstable",
                "chromium",
            ] {
                roots.push(config.join(sub));
            }
        }
    }
    // Windows keeps browser profiles under LOCALAPPDATA, not the Roaming
    // AppData that `config_dir()` returns — reading the wrong root made every
    // Windows install report "0 profiles found / not found in any Chrome
    // profile" even while the relay was up and driving one (issue #183).
    #[cfg(target_os = "windows")]
    if let Some(local) = dirs::data_local_dir() {
        for sub in [
            "Google/Chrome",
            "Google/Chrome Beta",
            "Google/Chrome SxS",
            "Chromium",
        ] {
            let mut root = local.clone();
            for part in sub.split('/') {
                root.push(part);
            }
            roots.push(root.join("User Data"));
        }
    }
    roots
}

/// One real Chrome profile, from `Local State`'s `profile.info_cache`, with the
/// per-profile extension install status. This is what "did the extension reach
/// every profile?" is answered from — a person routinely has 10+ profiles
/// (one per account), and only profiles WITH the extension can be driven.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ChromeProfileInfo {
    /// Browser data root, e.g. `…/Google/Chrome`.
    pub(crate) root: String,
    /// Profile directory name: `Default`, `Profile 2`, …
    pub(crate) dir: String,
    /// Human name shown in Chrome's profile switcher.
    pub(crate) name: Option<String>,
    /// Signed-in Google account, when the profile has one.
    pub(crate) email: Option<String>,
    /// The Google account's full name (`gaia_name`), when signed in.
    pub(crate) gaia_name: Option<String>,
    /// When the profile was last active (`active_time`, Unix seconds). Chrome
    /// only updates a profile's extensions while that profile is open.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_active: Option<f64>,
    pub(crate) extension: Option<ChromeExtensionStatus>,
    /// The profile's Preferences could not be read (macOS refuses them while
    /// the screen is locked, #946): `extension` is unknown, not absent.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) extension_unknown: bool,
}

impl ChromeProfileInfo {
    /// `Default` first, then `Profile N` numerically, then anything else.
    fn sort_key(&self) -> (u8, u64, String) {
        if self.dir == "Default" {
            (0, 0, String::new())
        } else if let Some(n) = self
            .dir
            .strip_prefix("Profile ")
            .and_then(|s| s.parse().ok())
        {
            (1, n, String::new())
        } else {
            (2, 0, self.dir.clone())
        }
    }

    fn label(&self) -> String {
        let mut parts = vec![self.dir.clone()];
        if let Some(n) = &self.name {
            parts.push(n.clone());
        }
        if let Some(e) = &self.email {
            parts.push(e.clone());
        }
        parts.join("  ")
    }
}

/// Every profile of every installed Chrome-family browser, enumerated from
/// `Local State` (the authoritative registry — profile dirs are NOT guessable:
/// deleting Profile 3 leaves a numbering gap, and this user-visible bug shipped
/// once as a hardcoded `Profile 1..3` scan that missed Profile 4-14).
pub(crate) fn chrome_profiles() -> Vec<ChromeProfileInfo> {
    chrome_profiles_reading(crate::foreign_file::read_to_string)
}

/// [`chrome_profiles`] for naming and selecting profiles only: when macOS
/// refuses `Local State` (locked screen, #944) the last good copy stands in.
/// A copy says who is who, not what is open or installed, so callers that
/// act on liveness or extension state use [`chrome_profiles`] instead.
pub(crate) fn chrome_profiles_for_identity() -> Vec<ChromeProfileInfo> {
    chrome_profiles_reading(crate::foreign_file::read_to_string_or_saved)
}

fn chrome_profiles_reading(
    read: fn(&Path) -> Result<String, crate::foreign_file::ForeignReadError>,
) -> Vec<ChromeProfileInfo> {
    let mut out = Vec::new();
    for root in chrome_profile_roots() {
        let Ok(text) = read(&root.join("Local State")) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        for mut p in parse_local_state_profiles(&root, &value) {
            p.extension = profile_extension_status(&root, &p.dir);
            p.extension_unknown = p.extension.is_none()
                && crate::foreign_file::is_blocked(&root.join(&p.dir).join("Preferences"));
            out.push(p);
        }
    }
    out.sort_by_key(|p| p.sort_key());
    out
}

/// Pure half of [`chrome_profiles`]: the profiles one `Local State` lists in
/// `profile.info_cache` (extension status left empty — that needs the disk).
pub(crate) fn parse_local_state_profiles(
    root: &Path,
    value: &serde_json::Value,
) -> Vec<ChromeProfileInfo> {
    let Some(cache) = value
        .pointer("/profile/info_cache")
        .and_then(|v| v.as_object())
    else {
        return Vec::new();
    };
    let text = |info: &serde_json::Value, key: &str| {
        info.get(key)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    };
    let mut out: Vec<ChromeProfileInfo> = cache
        .iter()
        .map(|(dir, info)| ChromeProfileInfo {
            root: root.display().to_string(),
            dir: dir.clone(),
            name: text(info, "name"),
            email: text(info, "user_name"),
            gaia_name: text(info, "gaia_name"),
            last_active: info
                .get("active_time")
                .and_then(|v| v.as_f64())
                .filter(|t| *t > 0.0),
            extension: None,
            extension_unknown: false,
        })
        .collect();
    out.sort_by_key(|p| p.sort_key());
    out
}

fn profile_extension_status(root: &Path, dir: &str) -> Option<ChromeExtensionStatus> {
    for file in ["Secure Preferences", "Preferences"] {
        if let Some(status) = chrome_extension_status_from_file(&root.join(dir).join(file)) {
            return Some(status);
        }
    }
    None
}

fn chrome_extension_status() -> Option<ChromeExtensionStatus> {
    chrome_profiles().into_iter().find_map(|p| p.extension)
}

/// State of the ExtensionInstallForcelist policy Chrome actually sees (merged
/// managed preferences), which decides whether the silent all-profiles install
/// path is live.
#[derive(Debug, Clone, PartialEq)]
enum PolicyState {
    /// Forcelist carries the Web Store id + Web Store update URL — Chrome
    /// installs the extension into every profile on its own.
    Active,
    /// A forcelist entry for OUR extension exists but is wrong (old dev id, or
    /// a self-hosted update URL Chrome 149+ blocks). Approved yet inert — the
    /// worst state, because it LOOKS done. Carries the offending entry.
    Stale(String),
    /// No forcelist entry for our extension.
    Absent,
    /// Not macOS, or managed preferences unreadable.
    Unknown,
}

impl PolicyState {
    fn as_str(&self) -> &'static str {
        match self {
            PolicyState::Active => "active",
            PolicyState::Stale(_) => "stale",
            PolicyState::Absent => "absent",
            PolicyState::Unknown => "unknown",
        }
    }
}

/// Read the forcelist Chrome sees from macOS managed preferences (user scope,
/// then device scope). `defaults read` fails when the key is absent, which maps
/// to `Absent`; corporate forcelists for OTHER extensions are ignored.
/// Whether this Chrome has our extension force-installed by policy.
///
/// It changes what the user can DO about a stale extension: a policy install
/// has no per-row update control and no Remove button, so "open
/// chrome://extensions and hit Update" is advice they cannot follow on the
/// extension itself. Reported by users as "chrome-use 管理之后就没法手动升级了".
pub fn extension_is_policy_installed() -> bool {
    matches!(managed_policy_state(), PolicyState::Active)
}

fn managed_policy_state() -> PolicyState {
    if !cfg!(target_os = "macos") {
        return PolicyState::Unknown;
    }
    let expected = format!("{STORE_EXTENSION_ID};{UPDATE_URL}");
    let user = std::env::var("USER").unwrap_or_default();
    let domains = [
        format!("/Library/Managed Preferences/{user}/com.google.Chrome"),
        "/Library/Managed Preferences/com.google.Chrome".to_string(),
    ];
    let mut stale: Option<String> = None;
    for domain in domains {
        let Ok(out) = std::process::Command::new("defaults")
            .args(["read", &domain, "ExtensionInstallForcelist"])
            .output()
        else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        if text.contains(&expected) {
            return PolicyState::Active;
        }
        for line in text.lines() {
            let entry = line
                .trim()
                .trim_matches(|c| c == '"' || c == ',' || c == ';');
            let is_ours = entry.contains(EXTENSION_ID)
                || entry.contains(STORE_EXTENSION_ID)
                || entry.contains("agent-browser");
            if is_ours && entry.contains(';') {
                stale = Some(entry.trim_matches('"').to_string());
            }
        }
    }
    match stale {
        Some(entry) => PolicyState::Stale(entry),
        None => PolicyState::Absent,
    }
}

/// What a live extension version actually means, given the build this CLI
/// bundles AND the newest build published on the Chrome Web Store.
///
/// The middle case is the one that matters: a Web Store user is pinned to the
/// newest **published** build, which is regularly older than the version in
/// this repo — whenever a bundled build is waiting on Web Store review. #186
/// was the worst of it: 0.5.16 bundled against a Store still serving 0.5.12.
/// Calling that "OUTDATED" and telling them to hit Update sends them after a
/// build that does not exist yet.
#[derive(Debug, PartialEq)]
pub enum ExtVersionVerdict {
    /// Live == bundled.
    Current,
    /// Live is behind a build the user can actually install today.
    BehindStore { store: String },
    /// Live IS the newest published build; the bundled one isn't out yet.
    NewestPublished { store: String },
    /// Live is newer than anything published, yet still behind the bundled
    /// build. Saying "you're on the published
    /// build" here would be false, so it gets its own verdict.
    AheadOfStore { store: String },
    /// Behind the bundled build, and the Store version is unknown (offline).
    BehindBundledStoreUnknown,
    /// Live is newer than the bundled build; install source is independent.
    AheadOfBundled,
}

/// Classify the live extension version. `store` is the newest version the Web
/// Store serves, when we managed to ask.
pub fn classify_ext_version(live: &str, bundled: &str, store: Option<&str>) -> ExtVersionVerdict {
    if live == bundled {
        return ExtVersionVerdict::Current;
    }
    if crate::upgrade::version_is_newer(live, bundled) {
        return ExtVersionVerdict::AheadOfBundled;
    }
    match store {
        Some(s) if crate::upgrade::version_is_newer(s, live) => ExtVersionVerdict::BehindStore {
            store: s.to_string(),
        },
        Some(s) if s == live => ExtVersionVerdict::NewestPublished {
            store: s.to_string(),
        },
        Some(s) => ExtVersionVerdict::AheadOfStore {
            store: s.to_string(),
        },
        None => ExtVersionVerdict::BehindBundledStoreUnknown,
    }
}

/// The `live extension version:` line for `extension status`, phrased by what
/// the user can actually do about it.
pub fn ext_version_line(live: &str, bundled: &str, store: Option<&str>) -> String {
    match classify_ext_version(live, bundled, store) {
        ExtVersionVerdict::Current => format!("✓ live extension version: {live}"),
        ExtVersionVerdict::AheadOfBundled => format!("  ! {}", newer_extension_hint(live, bundled)),
        ExtVersionVerdict::BehindStore { store } => format!(
            "  ! live extension version: {live} — OUTDATED, the Web Store serves {store}.\n\
             \x20   Update it at chrome://extensions (turn on Developer mode → Update), or \
             reload the unpacked build."
        ),
        ExtVersionVerdict::NewestPublished { store } => format!(
            "✓ live extension version: {live} — the newest build published on the Web Store \
             ({store}).\n\
             \x20   This CLI bundles {bundled}, which isn't published yet: there is nothing to \
             update to,\n\
             \x20   and nothing is broken. To run the bundled build now, load \
             extensions/ab-connect unpacked."
        ),
        ExtVersionVerdict::AheadOfStore { store } => format!(
            "✓ live extension version: {live} — ahead of everything published on the Web Store \
             ({store}),\n\
             \x20   behind the {bundled} this CLI bundles."
        ),
        ExtVersionVerdict::BehindBundledStoreUnknown => format!(
            "  live extension version: {live} (this CLI bundles {bundled}; couldn't reach the \
             Web Store\n\
             \x20   to see which build is published — offline?). If a newer one exists: \
             chrome://extensions\n\
             \x20   → Developer mode → Update."
        ),
    }
}

/// Shared skew advice for doctor and both status commands. A newer Store
/// release does not imply a development install.
/// The newest extension version worth updating to: the Web Store's, when
/// known, else the newest any local profile already runs.
pub(crate) fn newest_extension_version(
    profiles: &[ChromeProfileInfo],
    store: Option<&str>,
) -> Option<String> {
    profiles
        .iter()
        .filter_map(|p| p.extension.as_ref()?.version.clone())
        .chain(store.map(ToString::to_string))
        .reduce(|a, b| {
            if crate::upgrade::version_is_newer(&b, &a) {
                b
            } else {
                a
            }
        })
}

/// ` — outdated (newest 0.5.58; last opened 93 days ago)` for a profile whose
/// extension is behind `newest`, else empty.
pub(crate) fn stale_note(
    newest: Option<&str>,
    last_active: Option<f64>,
    now: f64,
    zh: bool,
) -> String {
    let Some(newest) = newest else {
        return String::new();
    };
    let days = last_active
        .filter(|t| now >= *t)
        .map(|t| ((now - t) / 86_400.0).floor() as u64);
    match (zh, days) {
        (true, Some(d)) => format!("  （旧版，最新 {newest}；{d} 天前用过）"),
        (true, None) => format!("  （旧版，最新 {newest}）"),
        (false, Some(d)) => format!("  (outdated, newest {newest}; last opened {d} days ago)"),
        (false, None) => format!("  (outdated, newest {newest})"),
    }
}

pub fn newer_extension_hint(live: &str, bundled: &str) -> String {
    format!("extension {live} is newer than this CLI expects ({bundled}): run `chrome-use upgrade`")
}

pub fn ext_version_line_for_install(
    live: &str,
    bundled: &str,
    store: Option<&str>,
    install_type: Option<&str>,
) -> String {
    let mut line = ext_version_line(live, bundled, store);
    if install_type == Some("development") {
        line.push_str(" (unpacked dev build)");
    }
    line
}

/// Ask the Chrome Web Store's update service which version it currently serves
/// for our extension. Best-effort and short-fused: this only runs when the live
/// version already differs from the bundled one, and any failure (offline, CI,
/// proxy) degrades to `None` rather than blocking a diagnostic command.
/// `curl` matches how the CLI does its other version checks (see `upgrade`).
/// `prodversion` only gates `minimum_chrome_version` constraints; ab-connect
/// declares none, and the service answers with the newest published version
/// even for prodversion=90 — so a fixed value is safe here. Were that ever to change, the service replies
/// `noupdate`, which degrades to "Store version unknown", never a false claim.
pub fn store_extension_version() -> Option<String> {
    let url = format!(
        "{UPDATE_URL}?response=updatecheck&prodversion=140.0&acceptformat=crx3\
         &x=id%3D{STORE_EXTENSION_ID}%26uc"
    );
    let out = std::process::Command::new("curl")
        .args(["-fsSL", "--max-time", "4", &url])
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    parse_store_update_version(&String::from_utf8_lossy(&out.stdout))
}

/// The published version, from a cache that expires after twelve hours.
///
/// [`store_extension_version`] shells out to `curl` with a 4s budget. That is
/// fine for `doctor`, which the user ran on purpose, and far too expensive for
/// anything on a command's path — so callers that want the fact opportunistically
/// use this. A miss still pays the fetch once; everything for the next twelve
/// hours is a small file read.
pub fn cached_store_extension_version() -> Option<String> {
    let path = relay_url_path().with_file_name("store-ext-version");
    const TTL: std::time::Duration = std::time::Duration::from_secs(12 * 60 * 60);
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta
            .modified()
            .ok()
            .and_then(|m| m.elapsed().ok())
            .is_some_and(|age| age < TTL)
        {
            let cached = std::fs::read_to_string(&path).ok()?.trim().to_string();
            // An empty file is a remembered "the lookup failed" — honour the TTL
            // rather than retrying the network on every failing command.
            return (!cached.is_empty()).then_some(cached);
        }
    }
    let fetched = store_extension_version();
    let _ = std::fs::write(&path, fetched.as_deref().unwrap_or(""));
    fetched
}

/// How to actually pull an extension update on THIS machine.
///
/// A policy install has no update control on the extension's own row and no
/// Remove button — telling those users to "hit Update" points at a button that
/// is not there. The toolbar-level Update still works, and so does restarting
/// Chrome.
pub fn update_instruction() -> String {
    if extension_is_policy_installed() {
        format!(
            "this profile has the extension installed by policy, so its own row has no update or \
             remove control. {POLICY_UPDATE_STEPS} Chrome also updates policy-installed \
             extensions on its own schedule and grants new permissions without asking."
        )
    } else {
        "chrome://extensions → Developer mode → Update (a reload is enough for an unpacked \
         build, which never updates itself)."
            .to_string()
    }
}

/// How to pull an update into a policy-installed extension, whose own row in
/// chrome://extensions has no Update button (#186, #910). Every step is
/// something the user can do on that screen; chrome-use has no command that
/// updates an extension too old to answer it.
pub const POLICY_UPDATE_STEPS: &str = "In that profile open chrome://policy and press \
     \"Reload policies\", then open chrome://extensions, enable Developer mode and press the \
     Update button in the toolbar (not on the extension's row). If the version still does not \
     change, quit Chrome completely and reopen it: Chrome checks policy-installed extensions \
     for updates at startup.";

/// Whether ab-connect in the profile behind relay endpoint `ws` was installed
/// by policy (#910). In order: the install type the extension itself reported
/// (newer builds only; `admin` is chrome.management's word for a policy
/// install), that profile's Preferences, then this Mac's forcelist. `None`
/// when nothing could be read.
pub fn relay_profile_policy_installed(ws: &str) -> Option<bool> {
    let row = crate::profiles::load_rows()
        .into_iter()
        .find(|r| r.ws.as_deref().is_some_and(|w| same_relay_endpoint(w, ws)));
    let reported = row
        .as_ref()
        .and_then(|r| r.relay_id.as_deref())
        .and_then(|id| std::fs::read_to_string(relay_ext_profile_path_for(id)).ok())
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| {
            v.get("installType")
                .and_then(|t| t.as_str())
                .map(str::to_string)
        });
    let from_prefs = row.as_ref().and_then(|r| {
        let root = r.root.as_deref()?;
        let dir = r.dir.as_deref()?;
        profile_extension_status(Path::new(root), dir).map(|s| s.policy_installed())
    });
    decide_policy_installed(
        reported.as_deref(),
        from_prefs,
        matches!(
            managed_policy_state(),
            PolicyState::Active | PolicyState::Stale(_)
        ),
    )
}

/// Pure half of [`relay_profile_policy_installed`].
fn decide_policy_installed(
    reported_install_type: Option<&str>,
    preferences_say_policy: Option<bool>,
    forcelist_names_us: bool,
) -> Option<bool> {
    match reported_install_type {
        Some("admin") => return Some(true),
        Some("normal") | Some("development") | Some("sideload") => return Some(false),
        _ => {}
    }
    if preferences_say_policy.is_some() {
        return preferences_say_policy;
    }
    forcelist_names_us.then_some(true)
}

fn same_relay_endpoint(a: &str, b: &str) -> bool {
    a.trim().trim_end_matches('/') == b.trim().trim_end_matches('/')
}

/// What to do about an extension too old for a command, in the profile
/// behind `ws` (#910). The plain advice ("update it from chrome://extensions")
/// points a policy install at a button that is not there.
pub fn old_extension_update_steps(ws: &str) -> Option<String> {
    if relay_profile_policy_installed(ws) != Some(true) {
        return None;
    }
    let mut steps = format!(
        "ab-connect in this profile was installed by policy (the building icon at \
         chrome://extensions), so its row has no Update button. {POLICY_UPDATE_STEPS}"
    );
    if let PolicyState::Stale(entry) = managed_policy_state() {
        steps.push_str(&format!(
            " This Mac's install policy for chrome-use is stale ({entry}), which can keep \
             Chrome from updating it: run `chrome-use extension install` first."
        ));
    }
    Some(steps)
}

/// One line naming the installed and published extension versions, when the
/// installed one is genuinely behind something the user can install today.
///
/// `None` in every other case, including "we could not ask the store" — being
/// behind the version this CLI bundles is the normal state for Web Store users
/// and not a problem to report (#186).
pub fn outdated_extension_note() -> Option<String> {
    let live = relay_ext_version_driving()?;
    let bundled = env!("AB_CONNECT_VERSION");
    if !crate::upgrade::version_is_newer(bundled, &live) {
        return None;
    }
    match classify_ext_version(&live, bundled, cached_store_extension_version().as_deref()) {
        ExtVersionVerdict::BehindStore { store } => Some(format!(
            "\nThe ab-connect extension driving this browser is {live}; the Web Store serves \
             {store}. Relay failures like this one are what those builds keep fixing, so update \
             before digging further: {}",
            update_instruction()
        )),
        _ => None,
    }
}

/// Pull `version="x.y.z"` out of the update service's XML response. The
/// `updatecheck` element carries it; `status="noupdate"`/error responses don't,
/// and yield `None`.
fn parse_store_update_version(xml: &str) -> Option<String> {
    let tag = xml.split("<updatecheck").nth(1)?;
    let v = tag.split("version=\"").nth(1)?;
    let v = v.split('"').next()?.trim();
    (!v.is_empty() && v.chars().next().is_some_and(|c| c.is_ascii_digit())).then(|| v.to_string())
}

/// Should this `extension install` run write + queue the macOS policy profile?
/// Only when it isn't already doing its job, the user didn't pick the
/// per-profile Web Store route, and didn't opt out of managed mode with
/// `--no-profile` (#187).
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn wants_policy_profile(policy: &PolicyState, all_profiles: bool, no_profile: bool) -> bool {
    *policy != PolicyState::Active && !all_profiles && !no_profile
}

/// What approving the policy profile costs the user, spelled out where they can
/// still say no. Chrome treats ANY policy as "managed by your organization",
/// and on a managed browser it locks settings it doesn't let managed users
/// change — Secure DNS (DoH) is the one that bit #187 — and marks the extension
/// "installed by your administrator", which removes the manual update/remove
/// buttons (#186). Neither is something we can policy our way out of: the
/// managed badge IS the force-install mechanism. So disclose it and give the
/// exit.
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn managed_mode_tradeoff(zh: bool) -> String {
    if zh {
        format!(
            "     代价（批准前请先读）：Chrome 会变成「由贵单位管理」状态 ——\n\
             \x20      · 「使用安全 DNS (DoH)」会被 Chrome 停用并锁死（#187）；自定义 DoH\n\
             \x20        依赖者（如访问 linux.do）请改选 B。\n\
             \x20      · 扩展会显示「由管理员安装」：没有手动更新/删除按钮（#186），\n\
             \x20        更新交给 Chrome 自动进行（约每 5 小时一次，商店源）。\n\
             \x20      随时可退出：profiles remove -identifier {PROFILE_ID}\n\
             \x20      （或跳过这一步：chrome-use extension install --no-profile）"
        )
    } else {
        format!(
            "     What it costs (read before approving): Chrome switches to \"managed by\n\
             \x20      your organization\" —\n\
             \x20      · Chrome disables and locks the \"Use secure DNS\" (DoH) setting (#187);\n\
             \x20        if you rely on a custom DoH resolver, pick B instead.\n\
             \x20      · The extension shows as \"installed by your administrator\": no manual\n\
             \x20        update/remove button (#186); Chrome auto-updates it from the Web\n\
             \x20        Store (~every 5h) instead.\n\
             \x20      Reversible any time: profiles remove -identifier {PROFILE_ID}\n\
             \x20      (or skip this step up front: chrome-use extension install --no-profile)"
        )
    }
}

/// The consequences of a live force-install policy, printed by `extension
/// status` — the two things users file issues about (#186 "the extension is
/// managed and I can't update it", #187 "Secure DNS is locked") plus how to
/// update now and how to leave managed mode without losing the extension.
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn managed_mode_notice(zh: bool) -> String {
    if zh {
        format!(
            "  ! 因此 Chrome 处于「由贵单位管理」状态，代价有两个：\n\
             \x20   · 扩展显示「由管理员安装」——没有手动更新/删除按钮（#186）。\n\
             \x20     更新由 Chrome 自动从商店拉取（约每 5 小时）；想立刻更新：\n\
             \x20     chrome://extensions → 打开右上角「开发者模式」→ 点「更新」。\n\
             \x20   · 「使用安全 DNS (DoH)」被 Chrome 停用并锁死（#187）。\n\
             \x20   想退出受管理状态（自定义 DoH 会恢复）：\n\
             \x20     profiles remove -identifier {PROFILE_ID}\n\
             \x20   注意：移除策略后 Chrome 会一并卸载它装的扩展。之后在每个 profile 里\n\
             \x20   打开 {STORE_URL}\n\
             \x20   点一次「加入 Chrome」即可 —— 同一个扩展，照样自动更新，且可自行管理。"
        )
    } else {
        format!(
            "  ! That policy is also why Chrome is \"managed by your organization\":\n\
             \x20   · the extension shows as \"installed by your administrator\" — no manual\n\
             \x20     update/remove button (#186). Chrome auto-updates it from the Web Store\n\
             \x20     (~every 5h); to update now: chrome://extensions → Developer mode →\n\
             \x20     Update.\n\
             \x20   · Chrome disables and locks the \"Use secure DNS\" (DoH) setting (#187).\n\
             \x20   To leave managed mode (your custom DoH comes back):\n\
             \x20     profiles remove -identifier {PROFILE_ID}\n\
             \x20   Removing the policy also uninstalls the extension it installed — re-add it\n\
             \x20   per profile from {STORE_URL}\n\
             \x20   (\"Add to Chrome\"): same extension, still auto-updating, yours to manage."
        )
    }
}

/// Whether an enterprise/managed-Chrome policy BLOCKS our extension — the
/// "您的管理员已屏蔽此内容 / Your administrator has blocked this" case (distinct
/// from force-install). True when our id is in `ExtensionInstallBlocklist`, or
/// the blocklist is `*` (block-all) and our id is not in
/// `ExtensionInstallAllowlist`. macOS only (reads Managed Preferences); returns
/// false elsewhere or when no such policy is present, so it never false-positives
/// on an unmanaged machine.
fn extension_blocked_by_policy() -> bool {
    if !cfg!(target_os = "macos") {
        return false;
    }
    let user = std::env::var("USER").unwrap_or_default();
    let domains = [
        format!("/Library/Managed Preferences/{user}/com.google.Chrome"),
        "/Library/Managed Preferences/com.google.Chrome".to_string(),
    ];
    let read = |domain: &str, key: &str| -> String {
        std::process::Command::new("defaults")
            .args(["read", domain, key])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default()
    };
    for domain in &domains {
        let blocklist = read(domain, "ExtensionInstallBlocklist");
        if blocklist.is_empty() {
            continue;
        }
        let ours_listed =
            blocklist.contains(STORE_EXTENSION_ID) || blocklist.contains(EXTENSION_ID);
        let block_all = blocklist
            .lines()
            .any(|l| l.trim().trim_matches(|c| c == '"' || c == ',') == "*");
        if ours_listed {
            return true;
        }
        if block_all {
            let allowlist = read(domain, "ExtensionInstallAllowlist");
            let allowed =
                allowlist.contains(STORE_EXTENSION_ID) || allowlist.contains(EXTENSION_ID);
            if !allowed {
                return true;
            }
        }
    }
    false
}

/// Print the "your admin blocked this extension" guidance — enterprise policy we
/// can't (and shouldn't) override, plus the escape hatches. Returns nothing; the
/// caller stops the normal install flow after this.
fn print_blocked_by_policy_guidance(zh: bool) {
    if zh {
        println!(
            "\n⚠ 你的 Chrome 由所在组织托管，其策略「屏蔽」了本扩展（ID: {STORE_EXTENSION_ID}）。\n\
             \x20 这是企业策略，我们无法也不应绕过。三选一即可继续用 chrome-use："
        );
        println!(
            "  A) 让 IT / 管理员把本扩展加入白名单：在 Chrome 的\n\
             \x20    ExtensionInstallAllowlist 策略里加上 {STORE_EXTENSION_ID}。"
        );
        println!(
            "  B) 不用扩展，直接走 CDP：用 --remote-debugging-port 启动 Chrome，或\n\
             \x20    `chrome-use open --launch <url>`（无需扩展；首次会弹一次\n\
             \x20    「允许远程调试？」，点一下允许即可）。见 chrome-use.leeguoo.com/real-chrome.html"
        );
        println!("  C) 换一个个人 / 未托管的 Chrome 或 profile（没被企业策略纳管的）。");
    } else {
        println!(
            "\n⚠ Your Chrome is managed by your organization, and its policy BLOCKS this\n\
             \x20 extension (ID: {STORE_EXTENSION_ID}). That's enterprise policy — we can't and\n\
             \x20 shouldn't override it. Pick ONE to keep using chrome-use:"
        );
        println!(
            "  A) Ask IT/your admin to allowlist it: add {STORE_EXTENSION_ID} to Chrome's\n\
             \x20    ExtensionInstallAllowlist policy."
        );
        println!(
            "  B) Skip the extension — drive Chrome over CDP: launch with\n\
             \x20    --remote-debugging-port, or `chrome-use open --launch <url>` (no extension;\n\
             \x20    click \"Allow\" on Chrome's remote-debugging prompt once). See\n\
             \x20    chrome-use.leeguoo.com/real-chrome.html"
        );
        println!("  C) Use a personal / unmanaged Chrome or profile (not enrolled in your org).");
    }
}

/// Which of our configuration profiles the user has APPROVED in System
/// Settings (macOS `profiles list`): (current id approved, old ids present).
fn approved_config_profiles() -> (bool, Vec<&'static str>) {
    if !cfg!(target_os = "macos") {
        return (false, Vec::new());
    }
    let Ok(out) = std::process::Command::new("profiles").arg("list").output() else {
        return (false, Vec::new());
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let approved = text.contains(PROFILE_ID);
    let old = OLD_PROFILE_IDS
        .iter()
        .copied()
        .filter(|id| text.contains(id))
        .collect();
    (approved, old)
}

/// What the process list says about Chrome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ChromeProcess {
    Running,
    NotRunning,
    /// The process list could not be read, or this process cannot see the
    /// system's processes (a sandbox, such as Codex's on macOS, shows only its
    /// own), so not finding Chrome proves nothing.
    Unknown,
}

impl ChromeProcess {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::NotRunning => "not running",
            Self::Unknown => "unknown",
        }
    }
}

/// A live extension can confirm a running browser even if its process is
/// hidden. On platforms without the process probe, report that uncertainty.
pub(crate) fn observed_chrome_process(relay_up: bool) -> ChromeProcess {
    if relay_up {
        return ChromeProcess::Running;
    }
    #[cfg(unix)]
    {
        chrome_process()
    }
    #[cfg(not(unix))]
    {
        ChromeProcess::Unknown
    }
}

/// Only the extension popup can report why it has no native connection.
pub(crate) const RELAY_PAIRING_HELP: &str = "Open the chrome-use extension popup in the intended profile. If it says Not paired, run `chrome-use extension install --all-profiles`, fully quit Chrome, then relaunch that profile. If the relay stays down, reload the extension at chrome://extensions where available, then retry.";

/// Combine what pgrep said about Chrome with whether it can see a process
/// that is always running. `None` is pgrep failing to run or erroring.
pub(crate) fn classify_chrome_process(
    chrome: Option<bool>,
    sees_system: Option<bool>,
) -> ChromeProcess {
    match (chrome, sees_system) {
        (Some(true), _) => ChromeProcess::Running,
        (Some(false), Some(true)) => ChromeProcess::NotRunning,
        _ => ChromeProcess::Unknown,
    }
}

/// Whether to start Chrome so the relay can come up. A connected extension
/// is proof Chrome runs, whatever the process list shows; and only a process
/// list that could have seen Chrome may say it is not running. Starting it
/// when it does run opens a second window (`open -na`), which is what a
/// sandboxed agent got when pgrep could not see Chrome.
pub(crate) fn should_launch_chrome(extension_connected: bool, process: ChromeProcess) -> bool {
    !extension_connected && process == ChromeProcess::NotRunning
}

#[cfg(unix)]
fn pgrep_exact(name: &str) -> Option<bool> {
    pgrep_pids(name).map(|pids| !pids.is_empty())
}

/// The pids of processes named exactly `name`. `None` is pgrep failing.
#[cfg(unix)]
fn pgrep_pids(name: &str) -> Option<Vec<u32>> {
    let out = std::process::Command::new("pgrep")
        .args(["-x", name])
        .output()
        .ok()?;
    // 0: found, 1: none found; anything else is pgrep failing.
    match out.status.code() {
        Some(0) => Some(
            String::from_utf8_lossy(&out.stdout)
                .split_whitespace()
                .filter_map(|pid| pid.parse().ok())
                .collect(),
        ),
        Some(1) => Some(Vec::new()),
        _ => None,
    }
}

#[cfg(unix)]
fn process_command_line(pid: u32) -> Option<String> {
    let out = std::process::Command::new("ps")
        .args(["-ww", "-o", "args=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!line.is_empty()).then_some(line)
}

/// Whether one browser process is a separate automation instance rather than
/// the user's own browser: it names its own `--user-data-dir` outside the
/// profile roots chrome-use reads, and it was started for automation
/// (`--headless` or a remote-debugging flag). Such an instance can never carry
/// the relay of the user's profiles. Counting it as "Chrome is running" kept
/// the real Chrome from being started while a scraper's Chrome ran beside it.
/// A user's own Chrome on a custom data dir has no automation flag, so it
/// still counts.
pub(crate) fn is_side_instance(command_line: &str, roots: &[PathBuf]) -> bool {
    let automation = command_line.split_whitespace().any(|arg| {
        arg == "--headless"
            || arg.starts_with("--headless=")
            || arg.starts_with("--remote-debugging-port=")
            || arg == "--remote-debugging-pipe"
    });
    if !automation {
        return false;
    }
    // `ps args` flattens argv. Only exclude a process when the data-dir
    // boundary is unambiguous; spaces or positional arguments may be part
    // of the path, and an unknown instance must count as the user's browser.
    let flag = "--user-data-dir=";
    let Some((before, rest)) = command_line.split_once(flag) else {
        return false;
    };
    if !before.ends_with(char::is_whitespace) || rest.contains(flag) {
        return false;
    }
    let dir = if let Some(quote @ ('\'' | '"')) = rest.chars().next() {
        let Some((dir, tail)) = rest[1..].split_once(quote) else {
            return false;
        };
        if dir.contains(['\\', '\'', '"'])
            || (!tail.is_empty() && !tail.starts_with(char::is_whitespace))
        {
            return false;
        }
        dir
    } else {
        let dir = rest.split(" --").next().unwrap_or("").trim();
        if dir.chars().any(char::is_whitespace) || dir.contains(['\\', '\'', '"']) {
            return false;
        }
        dir
    };
    let path = Path::new(dir);
    // Relative argv belongs to the browser's cwd, not this CLI's cwd.
    // Resolve existing directories before comparing: a lexical difference
    // does not establish a separate profile when symlinks or aliases exist.
    if !path.is_absolute() {
        return false;
    }
    let Ok(path) = std::fs::canonicalize(path) else {
        return false;
    };
    let Ok(metadata) = std::fs::metadata(&path) else {
        return false;
    };
    if !metadata.is_dir() {
        return false;
    }
    for root in roots {
        let known = match std::fs::canonicalize(root) {
            Ok(known) => known,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return false,
        };
        if path == known {
            return false;
        }
        let Ok(known_metadata) = std::fs::metadata(known) else {
            return false;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if metadata.dev() == known_metadata.dev() && metadata.ino() == known_metadata.ino() {
                return false;
            }
        }
        #[cfg(not(unix))]
        let _ = known_metadata;
    }
    true
}

/// Whether a browser process named `name` runs for the user's own profiles,
/// skipping [`is_side_instance`]s. `None` is pgrep failing.
#[cfg(unix)]
fn user_browser_running(name: &str, roots: &[PathBuf]) -> Option<bool> {
    let pids = pgrep_pids(name)?;
    // A command line that cannot be read counts: unknown is not someone else's.
    Some(
        pids.into_iter().any(|pid| {
            process_command_line(pid).is_none_or(|args| !is_side_instance(&args, roots))
        }),
    )
}

/// Is a Chrome-family browser process alive at all? The extension relay can
/// only come up inside a running browser, so with nothing running every wait
/// for the relay is a wait for nothing (#213: `open` sat on "relay dropped —
/// reconnecting…" for 98s with Chrome quit, then gave up with "no connected
/// Chrome profiles" — and never once tried to start it).
pub(crate) fn chrome_process() -> ChromeProcess {
    #[cfg(target_os = "macos")]
    {
        let names = [
            "Google Chrome",
            "Google Chrome Beta",
            "Google Chrome Canary",
            "Chromium",
        ];
        let roots = chrome_profile_roots();
        let mut chrome = Some(false);
        for name in names {
            match user_browser_running(name, &roots) {
                Some(true) => return ChromeProcess::Running,
                Some(false) => {}
                None => chrome = None,
            }
        }
        // launchd is always there; a pgrep that cannot see it cannot see
        // Chrome either.
        classify_chrome_process(chrome, pgrep_exact("launchd"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let roots = chrome_profile_roots();
        let mut chrome = Some(false);
        for name in ["chrome", "google-chrome", "chromium", "chromium-browser"] {
            match user_browser_running(name, &roots) {
                Some(true) => return ChromeProcess::Running,
                Some(false) => {}
                None => chrome = None,
            }
        }
        // pgrep finding this very process proves it can read the process list
        // (pgrep never lists itself, so it is asked about us).
        let own: String = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_default()
            .chars()
            .take(15)
            .collect();
        let sees = if own.is_empty() {
            None
        } else {
            pgrep_exact(&own)
        };
        classify_chrome_process(chrome, sees)
    }
    #[cfg(not(unix))]
    {
        ChromeProcess::Running // no cheap probe; keep the old behaviour (wait for the relay)
    }
}

/// Which profile to start when Chrome is not running. `--browser <id|email>`
/// wins when it names a profile; otherwise prefer a profile that actually has
/// the extension (a relay can only come from there), then Chrome's own order
/// (`Default`, `Profile 2`, …). Starting a specific profile is what skips the
/// profile picker on multi-profile installs — the picker is a window with no
/// tabs, so the relay never comes up behind it (#213).
pub(crate) fn pick_launch_profile<'a>(
    profiles: &'a [ChromeProfileInfo],
    selector: Option<&str>,
) -> Option<&'a ChromeProfileInfo> {
    if let Some(sel) = selector.map(str::trim).filter(|s| !s.is_empty()) {
        let lower = sel.to_ascii_lowercase();
        if let Some(p) = profiles.iter().find(|p| {
            p.dir.eq_ignore_ascii_case(sel)
                || p.email
                    .as_deref()
                    .is_some_and(|e| e.to_ascii_lowercase().contains(&lower))
                || p.name
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(sel))
        }) {
            return Some(p);
        }
    }
    profiles
        .iter()
        .find(|p| p.extension.is_some())
        .or_else(|| profiles.first())
}

/// Start Chrome directly into one profile so the extension relay can come up.
/// Returns a human description of what was launched, or None when nothing
/// could be (no profiles found, unknown browser flavour, spawn failure).
pub(crate) fn launch_chrome_for_relay(selector: Option<&str>) -> Option<String> {
    let profiles = chrome_profiles();
    let profile = pick_launch_profile(&profiles, selector)?;
    start_profile_in_background(profile, false)
}

/// Start one profile in the background: Chrome starts in it when it is not
/// running, and a running Chrome opens a window in it (the new process hands
/// its command line to the running one), with a background launch request.
/// A running Chrome may still take focus; restoration is best effort and
/// does not preserve another Chrome window. `name_data_dir` passes the root as
/// `--user-data-dir`, so the request reaches the Chrome running on that root
/// and no other; it is left out when starting Chrome, which must keep its
/// default data dir. Returns a human description of what was started, or None
/// when nothing could be (unknown browser flavour, spawn failure).
// The per-platform cfg blocks each end in `return`: on macOS the block is
// followed by the other two, so it is a statement, not the fn tail.
#[allow(clippy::needless_return)]
pub(crate) fn start_profile_in_background(
    profile: &ChromeProfileInfo,
    name_data_dir: bool,
) -> Option<String> {
    let mut chrome_args = vec![format!("--profile-directory={}", profile.dir)];
    if name_data_dir {
        chrome_args.insert(0, format!("--user-data-dir={}", profile.root));
    }
    let label = profile
        .email
        .clone()
        .or_else(|| profile.name.clone())
        .unwrap_or_else(|| profile.dir.clone());
    let root = Path::new(&profile.root);
    #[cfg(target_os = "macos")]
    {
        let app = match root.file_name().and_then(|s| s.to_str()) {
            Some("Chrome") => "Google Chrome",
            Some("Chrome Beta") => "Google Chrome Beta",
            Some("Chrome Canary") => "Google Chrome Canary",
            Some("Chromium") => "Chromium",
            _ => return None,
        };
        // `-g`: in the background. Chrome (or a window of the profile) is
        // needed for the relay; raising it over the user's work is not.
        let previous = name_data_dir.then(front_app_bundle).flatten();
        let ok = std::process::Command::new("open")
            .args(["-g", "-na", app, "--args"])
            .args(&chrome_args)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        // `-g` keeps only the new process back: a running Chrome that takes
        // the window over still comes to the front (measured: within ~0.5s).
        // Hand the front back to the app the user was in.
        if let Some(previous) = previous.filter(|b| !is_chrome_bundle(b)) {
            if ok {
                give_front_back_from_chrome(&previous);
            }
        }
        return ok.then(|| format!("{app} ({label})"));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let bin = linux_browser_launcher(root.file_name()?.to_str()?)?;
        let ok = std::process::Command::new(bin)
            .args(&chrome_args)
            .spawn()
            .is_ok();
        return ok.then(|| format!("{bin} ({label})"));
    }
    #[cfg(not(unix))]
    {
        let _ = (chrome_args, label, root);
        None
    }
}

/// The launcher for a Linux profile root (`~/.config/<root_name>`), or None
/// for a root chrome-use does not know how to start. Distros name the same
/// browser differently: Arch's Google Chrome package ships only
/// `google-chrome-stable`, Debian's also adds `google-chrome`, and Chromium is
/// `chromium-browser` on some. The first name found on PATH wins; when PATH is
/// unset or none is executable, the usual name is returned so spawning falls
/// back to the OS search path as it always did.
#[cfg(all(unix, not(target_os = "macos")))]
fn linux_browser_launcher(root_name: &str) -> Option<&'static str> {
    linux_browser_launcher_on(root_name, std::env::var_os("PATH").as_deref())
}

#[cfg(all(unix, any(test, not(target_os = "macos"))))]
fn linux_launcher_search_dirs(path: Option<&std::ffi::OsStr>) -> Vec<PathBuf> {
    path.map(|p| {
        std::env::split_paths(p)
            .filter(|dir| !dir.as_os_str().is_empty())
            .collect()
    })
    .unwrap_or_default()
}

#[cfg(all(unix, any(test, not(target_os = "macos"))))]
fn linux_browser_launcher_on(
    root_name: &str,
    path: Option<&std::ffi::OsStr>,
) -> Option<&'static str> {
    use std::os::unix::fs::PermissionsExt;
    let names: &[&'static str] = match root_name {
        "google-chrome" => &["google-chrome", "google-chrome-stable"],
        "google-chrome-beta" => &["google-chrome-beta"],
        "google-chrome-unstable" => &["google-chrome-unstable"],
        "chromium" => &["chromium", "chromium-browser"],
        _ => return None,
    };
    let dirs = linux_launcher_search_dirs(path);
    let runnable = |name: &str| {
        dirs.iter().any(|dir| {
            std::fs::metadata(dir.join(name))
                .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        })
    };
    Some(
        names
            .iter()
            .copied()
            .find(|name| runnable(name))
            .unwrap_or(names[0]),
    )
}

/// The value of one `lsappinfo info -only <key>` line: `"Key"="value"`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn lsappinfo_value(line: &str) -> Option<String> {
    let (_, value) = line.trim().rsplit_once('=')?;
    let value = value.trim().trim_matches('"');
    (!value.is_empty() && value != "NULL").then(|| value.to_string())
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn is_chrome_bundle(bundle: &str) -> bool {
    bundle.starts_with("com.google.Chrome") || bundle == "org.chromium.Chromium"
}

/// The bundle id of the frontmost app, from `lsappinfo` (no Automation or
/// Accessibility permission needed).
#[cfg(target_os = "macos")]
fn front_app_bundle() -> Option<String> {
    let front = std::process::Command::new("lsappinfo")
        .arg("front")
        .output()
        .ok()?;
    let asn = String::from_utf8_lossy(&front.stdout).trim().to_string();
    if asn.is_empty() {
        return None;
    }
    let info = std::process::Command::new("lsappinfo")
        .args(["info", "-only", "bundleid", &asn])
        .output()
        .ok()?;
    lsappinfo_value(&String::from_utf8_lossy(&info.stdout))
}

/// Wait up to 3s for Chrome to take the front, then reactivate `previous`
/// (`open -b`; `lsappinfo setfront` fails with permErr outside the GUI
/// session's own processes). Only Chrome taking it counts: if the user moved
/// to another app meanwhile, the front stays where they put it.
#[cfg(target_os = "macos")]
fn give_front_back_from_chrome(previous: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        match front_app_bundle() {
            Some(front) if is_chrome_bundle(&front) => {
                let _ = std::process::Command::new("open")
                    .args(["-b", previous])
                    .status();
                return;
            }
            Some(front) if front != previous => return,
            _ => {}
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Whether `Local State` lists profile `dir` as having a window open.
/// Chrome keeps `profile.last_active_profiles` to the profiles with at least
/// one normal browser window, rewriting it as windows open and close
/// (`ProfileManager::OnBrowserOpened` / `OnBrowserClosed`). Only a full quit
/// leaves it alone, so the next start can restore those profiles, which makes
/// it meaningful only while Chrome runs. `None` when the list is missing.
pub(crate) fn profile_listed_active(local_state: &serde_json::Value, dir: &str) -> Option<bool> {
    let list = local_state
        .pointer("/profile/last_active_profiles")?
        .as_array()?;
    // A partly corrupt list is unknown even when it also contains `dir`.
    if list
        .iter()
        .any(|entry| entry.as_str().is_none_or(|value| value.trim().is_empty()))
    {
        return None;
    }
    Some(list.iter().any(|entry| entry.as_str() == Some(dir)))
}

/// A candidate relay profile not listed as active in `Local State` while
/// Chrome provably runs. This metadata may lag and does not itself prove
/// whether its worker is loaded. Recovery waits before requesting a window.
/// `None` means not running, no extension, active, or unreadable metadata.
pub(crate) fn closed_relay_profile(selector: Option<&str>) -> Option<ChromeProfileInfo> {
    unlisted_profile_when_running(chrome_process(), selector)
}

pub(crate) fn unlisted_profile_when_running(
    process: ChromeProcess,
    selector: Option<&str>,
) -> Option<ChromeProfileInfo> {
    if process != ChromeProcess::Running {
        return None;
    }
    let profiles = chrome_profiles();
    let profile = pick_launch_profile(&profiles, selector)?;
    profile.extension.as_ref()?;
    let text =
        crate::foreign_file::read_to_string(&Path::new(&profile.root).join("Local State")).ok()?;
    let local_state = serde_json::from_str(&text).ok()?;
    (profile_listed_active(&local_state, &profile.dir) == Some(false)).then(|| profile.clone())
}

/// Describe unlisted profile metadata with a disconnected relay. `opened`
/// only acknowledges a window request, not an open window or a live relay.
pub(crate) fn closed_relay_profile_message(profile: &ChromeProfileInfo, opened: bool) -> String {
    let label = profile
        .email
        .as_deref()
        .or(profile.name.as_deref())
        .map(|who| format!("{} ({who})", profile.dir))
        .unwrap_or_else(|| profile.dir.clone());
    let next = if opened {
        "chrome-use requested a window there, but Local State still does not list one. \
         Open a window in that profile yourself (pick it in Chrome's profile \
         menu, or press Cmd+N / Ctrl+N in Chrome), then rerun the same command."
    } else {
        "A browser command can request a window after a stable 20s observation \
         (unless AGENT_BROWSER_NO_AUTO_RECONNECT is set). Recovery may briefly foreground Chrome; \
         focus restoration is best effort and cannot guarantee returning to another Chrome window. \
         Or open the profile yourself in Chrome's profile menu, then rerun."
    };
    format!(
        "profile not open: Chrome is running, but Local State does not list the chrome-use profile \
         {label} as having an open window and the relay is not connected. {next} \
         An open window alone does not confirm a connected relay."
    )
}

/// Open the Web Store install page inside one specific Chrome profile, so the
/// user's only remaining action is "Add to Chrome" in that window. (The Store
/// button itself cannot be automated: Chrome detaches debuggers on
/// chromewebstore pages, and off-store force-install is blocked — this
/// one-click-per-profile flow is the floor the browser's security model allows.)
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn open_store_in_profile(profile: &ChromeProfileInfo) -> bool {
    open_in_profile(profile, Some(STORE_URL))
}

/// Open a window of one specific Chrome profile (optionally on `url`). Works
/// whether or not Chrome is running: a running Chrome gets the request handed
/// over and opens the window in that profile; a stopped one starts in it.
/// Opening a window is also what wakes a profile whose extension is installed
/// but idle — its worker only runs while the profile is open.
pub(crate) fn open_in_profile(profile: &ChromeProfileInfo, url: Option<&str>) -> bool {
    let root = Path::new(&profile.root);
    let profile_arg = format!("--profile-directory={}", profile.dir);
    let mut extra: Vec<&str> = vec![&profile_arg];
    if let Some(u) = url {
        extra.push(u);
    }
    #[cfg(target_os = "macos")]
    {
        let app = match root.file_name().and_then(|s| s.to_str()) {
            Some("Chrome") => "Google Chrome",
            Some("Chrome Beta") => "Google Chrome Beta",
            Some("Chrome Canary") => "Google Chrome Canary",
            Some("Chromium") => "Chromium",
            _ => return false,
        };
        let mut args = vec!["-na", app, "--args"];
        args.extend(extra);
        std::process::Command::new("open")
            .args(args)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let Some(bin) = root
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(linux_browser_launcher)
        else {
            return false;
        };
        std::process::Command::new(bin).args(extra).spawn().is_ok()
    }
    #[cfg(target_os = "windows")]
    {
        // `start chrome` resolves through Chrome's App Paths registration, so
        // no install-location guessing. Only stable Google Chrome has that
        // short name; other flavours are left to the user.
        let display = root.display().to_string();
        if !display.contains("Google\\Chrome\\User Data") {
            return false;
        }
        let mut args = vec!["/C", "start", "", "chrome"];
        args.extend(extra);
        std::process::Command::new("cmd")
            .args(args)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

/// One-click, Codex-parity fast path: open the Web Store "Add to Chrome" page in
/// `profile` and wait (polling the relay's `hello`) until the extension
/// connects, with a live progress line and a green "Connected" light. Returns
/// true once connected. Installing from the Web Store means Chrome auto-updates
/// the extension forever — the user never updates it by hand.
fn open_store_and_wait(profile: &ChromeProfileInfo, zh: bool) -> bool {
    use std::io::Write as _;
    use std::time::{Duration, Instant};

    // Already connected (relay saw a hello)? Nothing to do.
    if relay_ext_version().is_some() && relay_url_path().exists() {
        return true;
    }
    if !open_store_in_profile(profile) {
        return false;
    }
    if zh {
        eprintln!(
            "\n  已在你的 Chrome（{}）打开扩展商店页。点一下「加入 Chrome」即可 ——\n\
             \x20 装好后 Chrome 会一直自动帮你更新它，你再也不用手动升级。",
            profile.label()
        );
        eprint!("  等待连接 ");
    } else {
        eprintln!(
            "\n  Opened the Web Store page in your Chrome ({}). Click \"Add to Chrome\" —\n\
             \x20 once installed, Chrome keeps it auto-updated, so you never update it by hand.",
            profile.label()
        );
        eprint!("  waiting for the connection ");
    }
    let deadline = Instant::now() + Duration::from_secs(120);
    while Instant::now() < deadline {
        if relay_ext_version().is_some() {
            eprintln!(
                "{}",
                if zh {
                    " ✓ 已连接"
                } else {
                    " ✓ Connected"
                }
            );
            return true;
        }
        eprint!(".");
        let _ = std::io::stderr().flush();
        std::thread::sleep(Duration::from_secs(2));
    }
    eprintln!(
        "{}",
        if zh {
            " （还没连上 —— 点了「加入 Chrome」了吗？下面还有备选方案）"
        } else {
            " (not connected yet — did you click \"Add to Chrome\"? options below)"
        }
    );
    false
}

fn chrome_extension_status_from_file(path: &Path) -> Option<ChromeExtensionStatus> {
    let text = crate::foreign_file::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    running_extension_status(&value, path)
}

/// The chrome-use build a profile's `Preferences` holds. A profile can hold
/// both the Web Store build and the unpacked one: the one Chrome runs wins,
/// so a disabled Web Store copy next to an enabled unpacked copy does not
/// make the profile read as disabled (and make every command fail fast).
fn running_extension_status(
    value: &serde_json::Value,
    path: &Path,
) -> Option<ChromeExtensionStatus> {
    let mut found = [STORE_EXTENSION_ID, EXTENSION_ID]
        .into_iter()
        .filter_map(|id| {
            let settings = value
                .pointer(&format!("/extensions/settings/{id}"))
                .and_then(|v| v.as_object())?;
            Some(parse_chrome_extension_status(
                id,
                &serde_json::Value::Object(settings.clone()),
                path,
            ))
        })
        .collect::<Vec<_>>();
    let enabled = found.iter().position(|ext| !extension_disabled(ext));
    match enabled {
        Some(i) => Some(found.swap_remove(i)),
        None => found.into_iter().next(),
    }
}

fn parse_chrome_extension_status(
    id: &str,
    settings: &serde_json::Value,
    profile_file: &Path,
) -> ChromeExtensionStatus {
    let manifest = settings.get("manifest");
    let idle_manifest = settings.pointer("/idle_install_info/manifest");
    let active_permissions = settings
        .pointer("/active_permissions/api")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();
    // Current Chrome writes a list of reason values (`[1024]`); older builds
    // wrote one bitmask integer. A non-zero integer is kept as is and split
    // into its reasons when printed ([`describe_disable_reasons`]).
    let disable_reasons = match settings.get("disable_reasons") {
        Some(serde_json::Value::Array(a)) => a
            .iter()
            .filter_map(|x| {
                x.as_str()
                    .map(ToString::to_string)
                    .or_else(|| x.as_i64().map(|n| n.to_string()))
            })
            .collect(),
        Some(v) => v
            .as_i64()
            .filter(|n| *n != 0)
            .map(|n| vec![n.to_string()])
            .unwrap_or_default(),
        None => Vec::new(),
    };
    ChromeExtensionStatus {
        id: id.to_string(),
        name: manifest
            .and_then(|m| m.get("name"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        version: manifest
            .and_then(|m| m.get("version"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        path: settings
            .get("path")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        profile_file: profile_file.display().to_string(),
        idle_version: idle_manifest
            .and_then(|m| m.get("version"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        idle_path: settings
            .pointer("/idle_install_info/path")
            .and_then(|v| v.as_str())
            .map(ToString::to_string),
        active_permissions,
        disable_reasons,
        active_bit: settings.get("active_bit").and_then(|v| v.as_bool()),
        from_webstore: settings.get("from_webstore").and_then(|v| v.as_bool()),
        location: settings.get("location").and_then(|v| v.as_i64()),
    }
}

/// Chromium's `extensions::disable_reason::DisableReason` values
/// (extensions/browser/disable_reason.h): each is one bit. Chrome's
/// Preferences store the reasons of a disabled extension as a list of these
/// values (`"disable_reasons": [1024]`), or as one OR-ed integer in older
/// builds. Unlisted bits are deprecated or never written to prefs.
const DISABLE_REASONS: &[(u64, &str, &str)] = &[
    (1, "user_action", "turned off by hand"),
    (
        1 << 1,
        "permissions_increase",
        "an update asks for new permissions",
    ),
    (1 << 2, "reload", "being reloaded"),
    (
        1 << 3,
        "unsupported_requirement",
        "this Chrome lacks a feature it needs",
    ),
    (1 << 4, "sideload_wipeout", "sideloaded extension wipeout"),
    (
        1 << 8,
        "not_verified",
        "Chrome could not verify the install",
    ),
    (1 << 9, "greylist", "greylisted by Safe Browsing"),
    (
        1 << 10,
        "corrupted",
        "Chrome found its files modified or corrupted",
    ),
    (
        1 << 11,
        "remote_install",
        "installed from another device, not yet accepted",
    ),
    (
        1 << 13,
        "external_extension",
        "installed externally, not yet accepted",
    ),
    (
        1 << 14,
        "update_required_by_policy",
        "older than policy allows",
    ),
    (
        1 << 15,
        "custodian_approval_required",
        "needs a parent's approval",
    ),
    (1 << 16, "blocked_by_policy", "blocked by policy"),
    (1 << 19, "reinstall", "being reinstalled"),
    (
        1 << 20,
        "not_allowlisted",
        "not on the Safe Browsing allowlist",
    ),
    (
        1 << 22,
        "published_in_store_required_by_policy",
        "policy requires a Web Store install",
    ),
    (
        1 << 23,
        "unsupported_manifest_version",
        "manifest version no longer supported",
    ),
    (
        1 << 24,
        "unsupported_developer_extension",
        "unpacked build while Developer mode is off",
    ),
    (
        1 << 26,
        "blocked_by_cloud_policy_check",
        "failed a cloud policy check",
    ),
    (
        1 << 27,
        "by_another_extension",
        "turned off by another extension",
    ),
];

/// One reason value as Chrome stores it, split into the known reason bits it
/// carries: `(value, name, meaning)`. A value that is not a number (some
/// builds wrote names) is returned as its own name.
fn decode_disable_reason(raw: &str) -> Vec<(u64, &'static str, &'static str)> {
    let Ok(n) = raw.trim().parse::<u64>() else {
        return Vec::new();
    };
    let mut out: Vec<_> = DISABLE_REASONS
        .iter()
        .filter(|(bit, _, _)| n & bit != 0)
        .copied()
        .collect();
    let known = out.iter().fold(0, |acc, (bit, _, _)| acc | bit);
    if n & !known != 0 {
        out.push((
            n & !known,
            "unknown",
            "a reason this chrome-use does not know",
        ));
    }
    out
}

/// `1024 = corrupted (Chrome found its files modified or corrupted)` for each
/// stored reason, joined; raw values Chrome wrote by name are kept verbatim.
pub(crate) fn describe_disable_reasons(raw: &[String]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for r in raw {
        let decoded = decode_disable_reason(r);
        if decoded.is_empty() {
            parts.push(r.clone());
        }
        for (bit, name, meaning) in decoded {
            parts.push(format!("{bit} = {name} ({meaning})"));
        }
    }
    parts.join(", ")
}

/// What to do about a disabled extension, from its reasons. The fix differs
/// by reason: a corrupted install has no working toggle (Chrome offers Repair,
/// or a reinstall from the Web Store), a policy block is the administrator's.
pub(crate) fn disabled_extension_fix(ext: &ChromeExtensionStatus) -> String {
    let names: Vec<&str> = ext
        .disable_reasons
        .iter()
        .flat_map(|r| {
            let d = decode_disable_reason(r);
            if d.is_empty() {
                vec![r.as_str()]
            } else {
                d.into_iter().map(|(_, name, _)| name).collect()
            }
        })
        .collect();
    let page = format!("chrome://extensions/?id={}", ext.id);
    let has = |n: &str| names.contains(&n);
    if has("corrupted") {
        format!(
            "open {page} in that profile and click Repair; if it stays off, remove it and \
             reinstall it from {STORE_URL}"
        )
    } else if names.iter().any(|n| {
        matches!(
            *n,
            "blocked_by_policy"
                | "blocked_by_cloud_policy_check"
                | "published_in_store_required_by_policy"
                | "update_required_by_policy"
        )
    }) {
        format!(
            "Chrome policy blocks it in that profile ({page}); an administrator has to allow it, \
             or use another profile"
        )
    } else if has("not_allowlisted") {
        format!(
            "Chrome's Enhanced Safe Browsing turned it off in that profile: open {page} and \
             choose to keep it on, or reinstall it from {STORE_URL}"
        )
    } else if has("unsupported_developer_extension") {
        format!(
            "turn on Developer mode at chrome://extensions, or install the Web Store build \
             from {STORE_URL}"
        )
    } else if has("permissions_increase") {
        format!("open {page} in that profile and accept the new permissions (Enable)")
    } else {
        format!("open {page} in that profile and turn its toggle on")
    }
}

/// Whether Chrome has the extension disabled in this profile.
pub(crate) fn extension_disabled(ext: &ChromeExtensionStatus) -> bool {
    !ext.disable_reasons.is_empty()
}

/// The extension across the profiles Chrome lists, as `chrome-use browsers`
/// classifies each one: enabled somewhere, present but disabled everywhere it
/// is, or in no profile at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExtensionPresence {
    Enabled,
    Disabled,
    Absent,
}

impl ExtensionPresence {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ExtensionPresence::Enabled => "enabled",
            ExtensionPresence::Disabled => "disabled",
            ExtensionPresence::Absent => "absent",
        }
    }
}

pub(crate) fn extension_presence(profiles: &[ChromeProfileInfo]) -> ExtensionPresence {
    let mut any = false;
    for ext in profiles.iter().filter_map(|p| p.extension.as_ref()) {
        if !extension_disabled(ext) {
            return ExtensionPresence::Enabled;
        }
        any = true;
    }
    if any {
        ExtensionPresence::Disabled
    } else {
        ExtensionPresence::Absent
    }
}

/// The error for a command that would wait on the extension relay while
/// Chrome has the extension disabled, so no relay can come up until the user
/// acts: in `target` when a profile was selected, else in every profile that
/// has the extension. `None` when that is not the case (absent, or enabled
/// somewhere): those keep their own paths. Callers check the relay first,
/// because Preferences can lag a just-enabled extension.
pub(crate) fn disabled_extension_blocker(
    profiles: &[ChromeProfileInfo],
    target: Option<&ChromeProfileInfo>,
) -> Option<String> {
    let disabled: Vec<&ChromeProfileInfo> = match target {
        Some(p) => p
            .extension
            .as_ref()
            .filter(|e| extension_disabled(e))
            .map(|_| vec![p])
            .unwrap_or_default(),
        None if extension_presence(profiles) == ExtensionPresence::Disabled => {
            profiles.iter().filter(|p| p.extension.is_some()).collect()
        }
        None => Vec::new(),
    };
    if disabled.is_empty() {
        return None;
    }
    let lines: Vec<String> = disabled
        .iter()
        .filter_map(|p| {
            let ext = p.extension.as_ref()?;
            Some(format!(
                "  {}: disabled by Chrome — {}\n    fix: {}",
                p.label(),
                describe_disable_reasons(&ext.disable_reasons),
                disabled_extension_fix(ext)
            ))
        })
        .collect();
    Some(format!(
        "{DISABLED_BLOCKER_PREFIX}, so its relay cannot connect (not waiting for it):\n{}\n\
         Then re-run the command. `chrome-use browsers` shows each profile's state.",
        lines.join("\n")
    ))
}

const DISABLED_BLOCKER_PREFIX: &str =
    "the chrome-use extension is installed but Chrome has it disabled";

/// Whether an error is [`disabled_extension_blocker`]'s: already the answer,
/// so it is passed through instead of being wrapped in reconnect advice.
pub(crate) fn is_disabled_extension_blocker(error: &str) -> bool {
    error.starts_with(DISABLED_BLOCKER_PREFIX)
}

/// What to tell a user whose live extension is behind the published build.
///
/// Split by install route (#190). A Store install has a per-extension Update
/// control and a permissions prompt to accept, so naming them is actionable. A
/// policy force-install has neither: the row is greyed out under "installed by
/// your administrator", Chrome grants new permissions itself, and updates land
/// on Chrome's own schedule. Telling THAT user to "accept pending permissions"
/// sends them looking for a button that does not exist on their screen.
fn stale_extension_hint(live: &str, store: &str, managed_install: bool) -> String {
    if managed_install {
        format!(
            "! active extension {live} is older than the published {store}. It was installed by \
             policy, so Chrome updates it on its own schedule and grants any new permissions \
             without asking — there is nothing to accept.\n\
             \x20   To pull it now: chrome://extensions → enable Developer mode → Update \
             (the toolbar button; the extension's own row has no update control), or restart \
             Chrome."
        )
    } else {
        format!(
            "! active extension {live} is older than the published {store}; open \
             chrome://extensions, accept pending permissions/reload, or restart Chrome"
        )
    }
}

/// Same split for an update Chrome has already downloaded but not activated.
/// Restarting Chrome applies it either way; only the "accept permissions" half
/// is Store-install-specific.
fn pending_update_hint(active: &str, downloaded: &str, managed_install: bool) -> String {
    if managed_install {
        format!(
            "! Chrome has a pending extension update: active {active} -> downloaded \
             {downloaded}; restart Chrome to apply it (policy-installed: no permission \
             prompt to accept)"
        )
    } else {
        format!(
            "! Chrome has a pending extension update: active {active} -> downloaded \
             {downloaded}; restart Chrome or accept pending permissions"
        )
    }
}

fn print_chrome_extension_status(
    status: &ChromeExtensionStatus,
    expected_version: &str,
    store_version: Option<&str>,
    managed_install: bool,
) {
    let source = if status.id == STORE_EXTENSION_ID {
        "Web Store"
    } else {
        "unpacked/dev"
    };
    println!(
        "  Chrome profile extension: {} ({source}, id {})",
        status.name.as_deref().unwrap_or("unknown"),
        status.id
    );
    if let Some(ver) = &status.version {
        println!("  active manifest version: {ver}");
        // Only nag when a newer build is actually installable — being behind
        // the bundled version while sitting on the newest PUBLISHED one is the
        // normal state for Web Store users, not a problem to fix (#186).
        if let ExtVersionVerdict::BehindStore { store } =
            classify_ext_version(ver, expected_version, store_version)
        {
            println!("{}", stale_extension_hint(ver, &store, managed_install));
        }
    }
    if let Some(idle) = &status.idle_version {
        if status.version.as_deref() != Some(idle.as_str()) {
            println!(
                "{}",
                pending_update_hint(
                    status.version.as_deref().unwrap_or("unknown"),
                    idle,
                    managed_install,
                )
            );
        }
    }
    // A disabled extension is reported per profile in the list below (with
    // its reason and fix): this block describes one profile without naming
    // it, which in a mixed setup would read as if it held for all.
    if !status.active_permissions.is_empty() {
        println!(
            "  active permissions: {}",
            status.active_permissions.join(", ")
        );
    }
}

/// True if the ab-connect native-messaging host manifest is present — i.e. the
/// user has set up the extension path in a default browser directory. Recorded
/// custom roots are excluded so they cannot suppress default-directory installation.
/// When installed, auto-connect treats the
/// dialog-free extension relay as the *intended* transport and refuses to fall
/// back to a raw debug port (which would pop Chrome 136+'s "Allow remote
/// debugging?" consent modal). The relay-url file comes and goes with the
/// service worker; this manifest is the durable signal that the extension is
/// the chosen path.
pub fn host_installed() -> bool {
    // Windows keeps the manifests under ~/.chrome-use (registry keys point at
    // them); Unix keeps them in each browser's NativeMessagingHosts dir.
    #[cfg(target_os = "windows")]
    let dirs: Vec<PathBuf> = dirs::home_dir()
        .map(|h| vec![h.join(".chrome-use")])
        .unwrap_or_default();
    #[cfg(not(target_os = "windows"))]
    let dirs: Vec<PathBuf> = native_messaging_dirs();
    dirs.into_iter().any(|d| {
        HOST_NAMES
            .iter()
            .any(|h| d.join(format!("{h}.json")).exists())
    })
}

/// Register the native-messaging host manifest if it isn't already, so the CLI
/// sets up its own half of the relay with **zero user action** (no manual
/// `chrome-use extension install`). Returns true if the host is present
/// afterwards (already was, or we just wrote it). Best-effort: a write failure
/// returns false rather than erroring.
pub fn ensure_host_installed() -> bool {
    host_installed() || install_native_host().is_ok()
}

/// Best-effort open `url` in the user's default browser (the Web Store install
/// page). No-op when `AGENT_BROWSER_NO_AUTO_OPEN` is set, so headless/CI/agent
/// contexts can suppress it. Failures are swallowed — opening a page is a
/// convenience, never load-bearing.
pub fn open_url(url: &str) {
    if std::env::var("AGENT_BROWSER_NO_AUTO_OPEN").is_ok() {
        return;
    }
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("open");
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = std::process::Command::new("xdg-open");
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "start", ""]);
        c
    };
    let _ = cmd.arg(url).status();
}

/// Message for when the relay can't be reached AND the host wasn't registered —
/// i.e. the user hasn't set the extension up. By the time this shows we've
/// already registered the host and opened the Store page, so the ask is a single
/// click — never "quit and restart Chrome with a debug port".
pub fn extension_not_installed_message() -> String {
    format!(
        "chrome-use couldn't reach your Chrome — the browser extension isn't connected yet.\n\n\
         I registered the native-messaging host for you and opened the Chrome Web Store install \
         page. Click \"Add to Chrome\" there, then re-run your command:\n  {STORE_INSTALL_URL}\n\n\
         Use several Chrome profiles? `chrome-use extension install` sets it up for ALL of \
         them at once (one policy approval instead of a click per profile).\n\n\
         Prefer a throwaway browser instead? `chrome-use --launch --profile auto open <url>` \
         launches a separate Chrome that keeps your login."
    )
}

fn report(json: bool, ok: bool, msg: &str) {
    if json {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({ "success": ok, "error": if ok { serde_json::Value::Null } else { serde_json::json!(msg) }, "message": msg }))
                .unwrap_or_default()
        );
    } else if ok {
        println!("✓ {msg}");
    } else {
        eprintln!("✗ {msg}");
    }
    if !ok {
        std::process::exit(1);
    }
}

// ---- native messaging host (`__nm-host`) ----------------------------------

fn prepare_relay_dir(dir: &Path, managed: bool) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
        let handle = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(dir)?;
        let meta = handle.metadata()?;
        // SAFETY: geteuid has no arguments or preconditions.
        if meta.uid() != unsafe { libc::geteuid() } || (!managed && meta.mode() & 0o022 != 0) {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        if managed && meta.mode() & 0o7777 != 0o700 {
            handle.set_permissions(std::fs::Permissions::from_mode(0o700))?;
        }
    }
    #[cfg(not(unix))]
    let _ = managed;
    Ok(())
}

fn write_relay_endpoint(path: &Path, url: &str) -> std::io::Result<()> {
    let dir = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    let managed = dirs::home_dir()
        .is_some_and(|home| dir == home.join(".chrome-use") || dir == home.join(".agent-browser"));
    prepare_relay_dir(dir, managed)?;
    // NamedTempFile creates a private inode before the first byte is written.
    // Atomic replacement also avoids reusing an old link or permissive inode.
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(url.as_bytes())?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

const NM_HOST_LOG_ROTATE_BYTES: u64 = 5 << 20;
const CONNECT_MODE_LOG_ROTATE_BYTES: u64 = 5 << 20;
static NM_HOST_LOG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static CONNECT_MODE_LOG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn open_private_append_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = file.metadata()?;
        // SAFETY: geteuid has no arguments or preconditions.
        if !meta.is_file() || meta.nlink() != 1 || meta.uid() != unsafe { libc::geteuid() } {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

fn append_host_log(dir: &Path, line: &str) -> std::io::Result<()> {
    append_host_log_with_limit(dir, line, NM_HOST_LOG_ROTATE_BYTES)
}

fn append_host_log_with_limit(dir: &Path, line: &str, max_bytes: u64) -> std::io::Result<()> {
    let _guard = NM_HOST_LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    prepare_relay_dir(dir, true)?;
    let log_path = dir.join("nm-host.log");
    let mut file = open_private_append_file(&log_path)?;
    let needs_rotate = max_bytes > 0 && file.metadata().is_ok_and(|m| m.len() >= max_bytes);
    if needs_rotate {
        drop(file);
        let safe_to_rotate = std::fs::symlink_metadata(&log_path).is_ok_and(|meta| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                meta.is_file()
                    && meta.len() >= max_bytes
                    && meta.nlink() == 1
                    // SAFETY: geteuid has no arguments or preconditions.
                    && meta.uid() == unsafe { libc::geteuid() }
            }
            #[cfg(not(unix))]
            {
                meta.is_file() && meta.len() >= max_bytes
            }
        });
        if safe_to_rotate {
            let rotated = dir.join("nm-host.log.1");
            let _ = crate::connection::replace_file(&log_path, &rotated);
        }
        file = open_private_append_file(&log_path)?;
    }
    writeln!(file, "{line}")
}

fn nm_log(line: &str) {
    if let Some(home) = dirs::home_dir() {
        let _ = append_host_log(&home.join(".chrome-use"), line);
    }
}

#[cfg(all(test, unix))]
#[test]
fn relay_files_private_on_creation_and_upgrade() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("state");
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let public =
        |p: &Path| std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o775)).unwrap();
    let log = dir.join("nm-host.log");
    append_host_log(&dir, "start").unwrap();
    assert_eq!((mode(&dir), mode(&log)), (0o700, 0o600));
    public(&dir);
    public(&log);
    append_host_log(&dir, "restart").unwrap();
    assert_eq!((mode(&dir), mode(&log)), (0o700, 0o600));
    let other = root.path().join("other");
    std::fs::write(&other, "untouched").unwrap();
    for name in ["relay-cdp-url", "relay-cdp-url-profile"] {
        let path = dir.join(name);
        symlink(&other, &path).unwrap();
        write_relay_endpoint(&path, "fixture").unwrap();
        assert_eq!(mode(&path), 0o600);
        public(&path);
        write_relay_endpoint(&path, "next").unwrap();
        assert_eq!(mode(&path), 0o600);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "next");
    }
    std::fs::remove_file(&log).unwrap();
    symlink(&other, log).unwrap();
    assert!(append_host_log(&dir, "restart").is_err());
    assert_eq!(std::fs::read_to_string(other).unwrap(), "untouched");
}

#[cfg(all(test, unix))]
#[test]
fn nm_host_log_rotates_and_preserves_private_permissions() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("state");
    let log = dir.join("nm-host.log");
    let rotated = dir.join("nm-host.log.1");
    let other = root.path().join("other");
    std::fs::write(&other, "untouched").unwrap();

    let first = "x".repeat(40);
    append_host_log_with_limit(&dir, &first, 32).unwrap();
    assert!(log.exists());
    assert!(!rotated.exists());

    // Even if nm-host.log.1 was pre-planted as a symlink, rotation replaces the
    // link entry rather than writing through to `other`.
    symlink(&other, &rotated).unwrap();
    append_host_log_with_limit(&dir, "second", 32).unwrap();

    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&log), 0o600);
    assert_eq!(mode(&rotated), 0o600);
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "second\n");
    assert_eq!(
        std::fs::read_to_string(&rotated).unwrap(),
        format!("{first}\n")
    );
    assert_eq!(std::fs::read_to_string(&other).unwrap(), "untouched");
}

#[cfg(test)]
#[test]
fn connect_mode_log_rotates_when_oversized() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(".chrome-use").join("connect-mode.log");
    let rotated = root.path().join(".chrome-use").join("connect-mode.log.1");

    append_connect_mode_line(&path, "session=a mode=relay ws=ws://127.0.0.1\n", 32);
    assert!(path.exists());
    assert!(!rotated.exists());

    append_connect_mode_line(&path, "session=b mode=relay ws=ws://127.0.0.1\n", 32);
    assert!(rotated.exists());
    assert!(std::fs::read_to_string(&rotated)
        .unwrap()
        .contains("session=a"));
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("session=b"));
}

fn random_guid() -> String {
    let mut b = [0u8; 16];
    let _ = getrandom::getrandom(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Where the daemon/CLI reads the relay's CDP WebSocket URL (perms 600).
///
/// Cross-binary handoff: the native-messaging *host* writes it and the CLI reads
/// it, but the two may be different binaries under different brand dirs after
/// the agent-browser → chrome-use rename. Read from whichever brand dir actually
/// has the file (an old `agent-browser` host writes `~/.agent-browser`; a
/// `chrome-use` host writes `~/.chrome-use`); default to [`config_home`].
fn relay_url_path() -> PathBuf {
    if let Some(path) = relay_url_override(std::env::var_os("CHROME_USE_RELAY_DIR"))
        .expect("relay configuration must be validated at process startup")
    {
        return path;
    }
    if let Some(home) = dirs::home_dir() {
        for base in [".chrome-use", ".agent-browser"] {
            let p = home.join(base).join("relay-cdp-url");
            if p.exists() {
                return p;
            }
        }
        return crate::connection::config_home().join("relay-cdp-url");
    }
    crate::connection::config_home().join("relay-cdp-url")
}

/// Scope native-host registration and discovery without changing HOME or the
/// user's ordinary registry. Set the same absolute directory in host and CLI.
fn relay_url_override(directory: Option<std::ffi::OsString>) -> Result<Option<PathBuf>, String> {
    let Some(directory) = directory.filter(|dir| !dir.is_empty()) else {
        return Ok(None);
    };
    let directory = PathBuf::from(directory);
    if !directory.is_absolute() {
        return Err("CHROME_USE_RELAY_DIR must be an absolute path, set identically in the native host and CLI".into());
    }
    Ok(Some(directory.join("relay-cdp-url")))
}

pub fn validate_relay_configuration() -> Result<(), String> {
    relay_url_override(std::env::var_os("CHROME_USE_RELAY_DIR")).map(|_| ())
}

/// The live relay CDP WebSocket URL, if the native-messaging host is running
/// (it writes the file on connect and removes it on exit). Used by
/// `chrome-use extension connect` to attach without the user copying a URL.
/// Whether `ws` is an extension relay endpoint: the generic one or any
/// connected profile's. Comparing with [`relay_url`] alone missed every
/// session bound to a profile other than the default (`--browser`, or the
/// most-recently-focused pick with several profiles). Such a session was then
/// not "on the relay": its tabs got no group and no agent-window hint, so the
/// extension created them in the user's active window.
pub fn is_relay_url(ws: &str) -> bool {
    relay_url().as_deref() == Some(ws) || list_relay_profiles().iter().any(|(_, _, u)| u == ws)
}

/// The port of a `ws://host:port/...` relay endpoint.
#[cfg(any(unix, test))]
fn ws_port(ws: &str) -> Option<u16> {
    let rest = ws.strip_prefix("ws://")?;
    let authority = rest.split('/').next()?;
    authority.rsplit_once(':')?.1.parse().ok()
}

/// Which of `hosts` (pid, command line) relay recovery may stop: hosts of
/// this install (`exe`) that serve none of the published endpoints. A host
/// that still serves a relay (another profile's, or one another session just
/// restored) and a host of another install (a test rig) are left alone (#687).
#[cfg(any(unix, test))]
fn hosts_to_reap(
    hosts: &[(u32, String)],
    serving: &std::collections::HashSet<u32>,
    exe: &str,
    canonical: impl Fn(&str) -> Option<String>,
) -> Vec<u32> {
    hosts
        .iter()
        .filter(|(pid, command)| {
            // The executable is everything before the mode argument; a
            // symlinked launcher path is compared by what it points at.
            let Some((program, _)) = command.split_once(" __nm-host") else {
                return false;
            };
            let program = program.trim();
            let same = program == exe || canonical(program).as_deref() == Some(exe);
            same && !serving.contains(pid)
        })
        .map(|(pid, _)| *pid)
        .collect()
}

/// Stop native hosts of this install that no longer serve a relay, so the
/// extension worker reconnects at once instead of after its keepalive alarm.
/// Without `ps`/`lsof` nothing is stopped.
#[cfg(unix)]
pub fn reap_orphaned_hosts() {
    let Some(exe) = std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::canonicalize(p).ok())
        .map(|p| p.to_string_lossy().into_owned())
    else {
        return;
    };
    let Ok(ps) = std::process::Command::new("ps")
        .args(["-axo", "pid=,command="])
        .output()
    else {
        return;
    };
    let hosts: Vec<(u32, String)> = String::from_utf8_lossy(&ps.stdout)
        .lines()
        .filter_map(|line| {
            let line = line.trim_start();
            let (pid, command) = line.split_once(' ')?;
            Some((pid.parse().ok()?, command.to_string()))
        })
        .collect();
    let mut serving = std::collections::HashSet::new();
    let endpoints = relay_url()
        .into_iter()
        .chain(list_relay_profiles().into_iter().map(|(_, _, ws)| ws));
    for port in endpoints.filter_map(|ws| ws_port(&ws)) {
        let Ok(out) = std::process::Command::new("lsof")
            .args(["-nP", "-t", &format!("-iTCP:{port}"), "-sTCP:LISTEN"])
            .output()
        else {
            // Cannot tell which host serves what: stop nothing.
            return;
        };
        // Exit 1 with nothing on stderr means "no listener"; anything else is
        // an inspection failure, so which hosts serve is unknown: stop nothing.
        if !out.status.success() && (!out.stderr.is_empty() || out.status.code() != Some(1)) {
            return;
        }
        serving.extend(
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter_map(|l| l.trim().parse::<u32>().ok()),
        );
    }
    let canonical = |p: &str| {
        std::fs::canonicalize(p)
            .ok()
            .map(|c| c.to_string_lossy().into_owned())
    };
    for pid in hosts_to_reap(&hosts, &serving, &exe, canonical) {
        let _ = std::process::Command::new("kill")
            .arg(pid.to_string())
            .output();
    }
}

pub fn relay_url() -> Option<String> {
    if let Ok(s) = std::fs::read_to_string(relay_url_path()) {
        let s = s.trim().to_string();
        if s.starts_with("ws://") {
            return Some(s);
        }
    }
    if let Some((_, _, ws)) = most_recently_focused_profile() {
        return Some(ws);
    }
    list_relay_profiles()
        .into_iter()
        .next()
        .map(|(_, _, ws)| ws)
}

/// Connect without asking the native host to reattach agent tabs.
async fn diagnostic_socket(
    url: &str,
) -> Option<(
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    tokio_tungstenite::tungstenite::handshake::client::Response,
)> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = url.into_client_request().ok()?;
    request
        .headers_mut()
        .insert("x-chrome-use-diagnostic", "1".parse().ok()?);
    tokio_tungstenite::connect_async(request).await.ok()
}

/// A compact passive health snapshot. Never serialize the full ABExt.state reply.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RelayHealth {
    pub transport_responsive: bool,
    pub host_diagnostic: bool,
    /// Version reported by the running host's handshake, not its launcher.
    pub native_host_version: Option<String>,
    pub debugger: String,
    pub extension_health: Option<serde_json::Value>,
    /// A downloaded extension update and what holds it back (#524); `None`
    /// when the extension predates reporting it (before ab-connect 0.5.34).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extension_update: Option<serde_json::Value>,
    /// Whether the extension holds its optional http(s) site access, which
    /// closing a password manager's menu on an agent tab needs while Chrome
    /// is behind another app; `None` before ab-connect 0.5.92.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub site_access: Option<bool>,
}

/// The extension checks optional HTTP and HTTPS host access. Chrome's
/// managed installation UI may not expose the same controls as a user install.
pub const SITE_ACCESS_OFF: &str =
    "the extension did not report access to all HTTP and HTTPS sites. \
    A password manager menu may need to be closed manually";
/// Give managed users a policy check rather than a missing toolbar control.
pub const SITE_ACCESS_FIX: &str = "right-click the chrome-use icon in Chrome's toolbar, choose \
    Options, and under Site access turn on \
    \"Allow chrome-use on all sites\" if available. For managed Chrome, check chrome://policy \
    with your administrator for ExtensionSettings host restrictions (runtime_blocked_hosts \
    and runtime_allowed_hosts).";

impl Default for RelayHealth {
    fn default() -> Self {
        Self {
            transport_responsive: false,
            host_diagnostic: false,
            native_host_version: None,
            debugger: "debugger: unknown (relay transport did not answer)".into(),
            extension_health: None,
            extension_update: None,
            site_access: None,
        }
    }
}

/// A pending extension update, as `status`/`doctor` say it (#524).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateNotice {
    /// True when it may never apply without the user doing something.
    pub blocked: bool,
    pub message: String,
    pub fix: Option<String>,
}

/// The compact update facts from an `ABExt.state` reply: ab-connect 0.5.35+
/// sends `update` (it applies once the relay is quiet), 0.5.34 only
/// `updatePending` / `updateBlockedBy` (it applies only with no tab attached).
pub(crate) fn extension_update_from_state(state: &serde_json::Value) -> Option<serde_json::Value> {
    use serde_json::json;
    if let Some(update) = state.get("update").filter(|v| v.is_object()) {
        let pick = |key: &str| update.get(key).cloned().unwrap_or(serde_json::Value::Null);
        return Some(json!({
            "pending": update.get("pending").and_then(|v| v.as_bool()).unwrap_or(false),
            "version": pick("version"),
            "appliesWhen": "idle",
            "reason": pick("reason"),
            "commandsInFlight": pick("commandsInFlight"),
            "attachedTabs": pick("attachedTabs"),
            "idleForMs": pick("idleForMs"),
            "appliesAfterIdleMs": pick("appliesAfterIdleMs"),
            "appliesInMs": pick("appliesInMs"),
            // The extension's last chrome.runtime.requestUpdateCheck (0.5.35+).
            "lastCheck": update.get("lastCheck").filter(|v| v.is_object()).map(|c| json!({
                "status": c.get("status").cloned().unwrap_or(serde_json::Value::Null),
                "version": c.get("version").cloned().unwrap_or(serde_json::Value::Null),
                "error": c.get("error").cloned().unwrap_or(serde_json::Value::Null),
                "ageMs": c.get("ageMs").cloned().unwrap_or(serde_json::Value::Null),
            })),
            // When the running version arrived, and from which (0.5.35+).
            "installed": update.get("installed").filter(|v| v.is_object()).map(|c| json!({
                "version": c.get("version").cloned().unwrap_or(serde_json::Value::Null),
                "reason": c.get("reason").cloned().unwrap_or(serde_json::Value::Null),
                "previousVersion": c.get("previousVersion").cloned().unwrap_or(serde_json::Value::Null),
                "ageMs": c.get("ageMs").cloned().unwrap_or(serde_json::Value::Null),
            })),
        }));
    }
    let pending = state.get("updatePending")?.as_bool()?;
    Some(json!({
        "pending": pending,
        "appliesWhen": "noAttachedTab",
        "attachedTabs": state.get("updateBlockedBy").and_then(|v| v.as_u64()).unwrap_or(0),
    }))
}

fn seconds(ms: u64) -> String {
    format!("{}s", ms.div_ceil(1000))
}

/// The extension's last Web Store update check, for `doctor` (#524): it
/// tells "Chrome never found an update" from "one is waiting". `None` when
/// the extension predates reporting it.
pub fn update_check_summary(update: Option<&serde_json::Value>) -> Option<String> {
    let update = update?;
    let ago = |v: Option<&serde_json::Value>| {
        v.and_then(|v| v.as_u64())
            .map(|ms| match ms {
                ms if ms < 120_000 => format!("{}s ago", ms / 1000),
                ms if ms < 120 * 60_000 => format!("{} min ago", ms / 60_000),
                ms if ms < 48 * 3_600_000 => format!("{} h ago", ms / 3_600_000),
                ms => format!("{} days ago", ms / 86_400_000),
            })
            .unwrap_or_else(|| "at an unknown time".into())
    };
    // When the running version arrived: a Chrome that has sat on it for days
    // while a newer one is published is the case #524 is about.
    let installed = update.get("installed").filter(|v| v.is_object()).map(|i| {
        let s = |k: &str| i.get(k).and_then(|v| v.as_str());
        let from = match (s("reason"), s("previousVersion")) {
            (Some("update"), Some(prev)) => format!(" (updated from {prev})"),
            (Some("install"), _) => " (installed fresh)".to_string(),
            _ => String::new(),
        };
        format!(
            "extension {} arrived {}{from}",
            s("version").unwrap_or("?"),
            ago(i.get("ageMs"))
        )
    });
    let Some(check) = update.get("lastCheck").filter(|v| v.is_object()) else {
        return installed;
    };
    let ago = ago(check.get("ageMs"));
    let status = check
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let detail = match status {
        "no_update" => "no update published beyond the installed version".to_string(),
        "update_available" => format!(
            "update{} available",
            check
                .get("version")
                .and_then(|v| v.as_str())
                .map(|v| format!(" {v}"))
                .unwrap_or_default()
        ),
        "throttled" => "Chrome throttled the check; it asks again within the hour".to_string(),
        "error" => format!(
            "the check failed ({})",
            check
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("no detail")
        ),
        other => other.to_string(),
    };
    let check = format!("extension update check: last asked Chrome {ago}: {detail}");
    Some(match installed {
        Some(installed) => format!("{installed}; {check}"),
        None => check,
    })
}

/// What to say about a pending update, or `None` when there is none.
pub fn update_notice(update: Option<&serde_json::Value>) -> Option<UpdateNotice> {
    let update = update?;
    if !update
        .get("pending")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return None;
    }
    let number = |key| update.get(key).and_then(|v| v.as_u64()).unwrap_or(0);
    let target = update
        .get("version")
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
        .map(|v| format!(" {v}"))
        .unwrap_or_default();
    let tabs = |n: u64| format!("{n} attached tab{}", if n == 1 { "" } else { "s" });
    let reload = "reload the chrome-use extension at chrome://extensions";
    if update.get("appliesWhen").and_then(|v| v.as_str()) == Some("noAttachedTab") {
        // ab-connect 0.5.34: an attached tab holds the update back until it is
        // released, however long that takes.
        let attached = number("attachedTabs");
        if attached == 0 {
            return Some(UpdateNotice {
                blocked: false,
                message:
                    "extension update downloaded; it applies within a minute (no tab is attached)"
                        .into(),
                fix: None,
            });
        }
        return Some(UpdateNotice {
            blocked: true,
            message: format!(
                "extension update downloaded but held back by {}: this extension version applies an update only when no tab is attached",
                tabs(attached)
            ),
            fix: Some(format!(
                "chrome-use close --all   # ends the sessions holding the tabs; or {reload}"
            )),
        });
    }
    let grace = seconds(
        update
            .get("appliesAfterIdleMs")
            .and_then(|v| v.as_u64())
            .unwrap_or(60_000),
    );
    let attached = number("attachedTabs");
    let release = if attached > 0 {
        format!(
            "; {} {} released then and re-attached on the next command",
            tabs(attached),
            if attached == 1 { "is" } else { "are" }
        )
    } else {
        String::new()
    };
    let message = match update.get("reason").and_then(|v| v.as_str()) {
        Some("command_in_flight") => format!(
            "extension update{target} downloaded; waits for {} command{} in flight, then applies after {grace} without commands{release}",
            number("commandsInFlight"),
            if number("commandsInFlight") == 1 { "" } else { "s" },
        ),
        Some("recent_activity") => format!(
            "extension update{target} downloaded; applies in about {} once chrome-use has sent no command for {grace}{release}",
            seconds(number("appliesInMs")),
        ),
        _ => format!("extension update{target} downloaded; applying now"),
    };
    Some(UpdateNotice {
        blocked: false,
        message,
        fix: Some(format!(
            "nothing to do, it applies on its own; to apply it now, {reload}"
        )),
    })
}

impl RelayHealth {
    pub fn update_notice(&self) -> Option<UpdateNotice> {
        update_notice(self.extension_update.as_ref())
    }
}

impl RelayHealth {
    pub fn debugger_warns(&self) -> bool {
        self.extension_health
            .as_ref()
            .and_then(|v| v.get("timedOut"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            > 0
    }

    pub fn debugger_answered(&self) -> bool {
        self.extension_health
            .as_ref()
            .and_then(|v| v.get("answered"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            > 0
    }

    pub fn host_notice(&self) -> Option<String> {
        if !self.transport_responsive {
            return None;
        }
        let installed = env!("CARGO_PKG_VERSION");
        let reason = match self.native_host_version.as_deref() {
            Some(live) if live != installed => {
                format!("running native host {live} differs from installed CLI {installed}")
            }
            None => "running native host version could not be verified".to_string(),
            _ if !self.host_diagnostic => {
                "running native host did not confirm diagnostic mode".to_string()
            }
            _ => return None,
        };
        Some(format!("{reason}; when agent sessions are idle, reload the chrome-use extension at chrome://extensions to start the installed host. Reconnecting a session daemon does not replace the native host."))
    }
}

/// Format only observations reported by the current extension worker.
fn debugger_summary(health: Option<&serde_json::Value>) -> String {
    let Some(health) = health else {
        return "debugger: no health data (extension predates health reporting)".into();
    };
    let number = |key| health.get(key).and_then(|v| v.as_u64()).unwrap_or(0);
    let worker_age = number("workerAgeMs");
    let window = health
        .get("windowMs")
        .and_then(|v| v.as_u64())
        .unwrap_or(600_000);
    // Only a full reporting window supports the last-ten-minutes wording.
    let period = if worker_age >= window {
        "in the last 10 min".to_string()
    } else {
        let age = if worker_age < 120_000 {
            format!("{}s", worker_age / 1000)
        } else {
            format!("{} min", worker_age / 60_000)
        };
        format!("since the extension worker started {age} ago")
    };
    let answered = number("answered");
    let timed_out = number("timedOut");
    if timed_out > 0 {
        let method = health
            .pointer("/lastTimeout/method")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let age = health
            .pointer("/lastTimeout/ageMs")
            .and_then(|v| v.as_u64())
            .map(|ms| format!("{:.1}s", ms as f64 / 1000.0))
            .unwrap_or_else(|| "unknown time".into());
        format!("debugger: {timed_out} of {} commands timed out {period} (last: {method}, {age} ago); if commands keep failing, reload the chrome-use extension at chrome://extensions or restart Chrome", answered.saturating_add(timed_out))
    } else if answered == 0 {
        format!("debugger: not exercised {period}")
    } else {
        format!("debugger: {answered} commands answered, none timed out {period}")
    }
}

/// One diagnostic connection and a shared ten-second budget, including fallback.
pub fn relay_health() -> RelayHealth {
    let Some(url) = relay_url() else {
        return RelayHealth::default();
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return RelayHealth::default();
    };
    runtime.block_on(probe_relay_health(&url, std::time::Duration::from_secs(10)))
}

/// The same snapshot for one relay endpoint: a profile picked with
/// `--browser` (#910), not whichever host wrote the generic sidecar last.
pub fn relay_health_at(url: &str) -> RelayHealth {
    relay_health_within(url, std::time::Duration::from_secs(10))
}

pub(crate) fn relay_health_within(url: &str, budget: std::time::Duration) -> RelayHealth {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return RelayHealth::default();
    };
    runtime.block_on(probe_relay_health(url, budget))
}

/// What to do about a profile relay that refuses connections (#910): its
/// native host has stopped and the extension has not started a new one. A
/// Chrome restart is not known to fix this, and a policy install cannot be
/// turned off and on by hand, so the steps say so instead of guessing.
pub const REFUSED_RELAY_FIX: &str = "Its native host has stopped and ab-connect in that profile \
     has not started a new one yet; the extension's worker retries on a ~30 s timer, so rerun in \
     a minute. If it stays refused, turn ab-connect off and on at chrome://extensions in that \
     profile (a policy-installed copy cannot be turned off; there, quitting and reopening Chrome \
     is the remaining step, and it is not known to help).";

/// Whether anything accepts a TCP connection at a relay endpoint, within a
/// second. No WebSocket handshake and no CDP request, like
/// [`connected_relay_profiles`]: a per-profile sidecar outlives a host that
/// died, so its existence alone is not "connected" (#910). Blocking and
/// runtime-free, so sync callers inside or outside tokio can use it.
pub fn relay_endpoint_accepts(url: &str) -> bool {
    relay_endpoint_accepts_within(url, std::time::Duration::from_secs(1)) == Some(true)
}

/// Some(false) means every resolved address explicitly refused the connection.
pub(crate) fn relay_endpoint_accepts_within(
    url: &str,
    budget: std::time::Duration,
) -> Option<bool> {
    use std::net::ToSocketAddrs;
    if budget.is_zero() {
        return None;
    }
    let start = std::time::Instant::now();
    let Ok(uri) = url.parse::<tokio_tungstenite::tungstenite::http::Uri>() else {
        return None;
    };
    let host = uri.host()?;
    let port = uri
        .port_u16()
        .unwrap_or(if uri.scheme_str() == Some("wss") {
            443
        } else {
            80
        });
    let Ok(addrs) = (host.trim_matches(['[', ']']), port).to_socket_addrs() else {
        return None;
    };
    let mut refused = false;
    let mut uncertain = false;
    for addr in addrs {
        let left = budget.saturating_sub(start.elapsed());
        if left.is_zero() {
            return None;
        }
        match std::net::TcpStream::connect_timeout(&addr, left) {
            Ok(_) => return Some(true),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => refused = true,
            Err(_) => uncertain = true,
        }
    }
    (refused && !uncertain).then_some(false)
}

/// The extension version one profile's extension reported, from its own
/// sidecar.
pub fn relay_ext_version_for_profile(id: &str) -> Option<String> {
    read_ext_version_file(relay_ext_version_path_for(id))
}

/// Profile TCP checks run beside the state read, not after its ten-second budget.
pub fn relay_health_and_profiles() -> (RelayHealth, Vec<serde_json::Value>) {
    relay_health_and_profiles_at(None)
}

/// [`relay_health_and_profiles`] with the health read from `url` when given.
pub fn relay_health_and_profiles_at(url: Option<&str>) -> (RelayHealth, Vec<serde_json::Value>) {
    std::thread::scope(|scope| {
        let profiles = scope.spawn(connected_relay_profiles);
        let health = match url {
            Some(url) => relay_health_at(url),
            None => relay_health(),
        };
        (
            health,
            profiles.join().expect("profile liveness worker panicked"),
        )
    })
}

async fn probe_relay_health(url: &str, budget: std::time::Duration) -> RelayHealth {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let mut health = RelayHealth::default();
    let _ = tokio::time::timeout(budget, async {
        let (mut ws, response) = diagnostic_socket(url).await?;
        health.host_diagnostic = response.headers().contains_key("x-chrome-use-diagnostic");
        health.native_host_version = response
            .headers()
            .get("x-chrome-use-host-version")
            .and_then(|v| v.to_str().ok())
            .filter(|v| {
                !v.is_empty()
                    && v.len() <= 64
                    && v.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
            })
            .map(str::to_string);
        ws.send(Message::Text(
            serde_json::json!({"id":1,"method":"ABExt.state","params":{}}).to_string(),
        ))
        .await
        .ok()?;
        let mut expected_id = 1;
        while let Some(Ok(message)) = ws.next().await {
            let Message::Text(text) = message else {
                continue;
            };
            let Ok(reply) = serde_json::from_str::<serde_json::Value>(&text) else {
                continue;
            };
            if reply.get("id").and_then(|v| v.as_u64()) != Some(expected_id) {
                continue;
            }
            if expected_id == 1 {
                if let Some(state) = reply.get("result") {
                    health.transport_responsive = true;
                    health.extension_health =
                        state.get("relayHealth").filter(|v| v.is_object()).cloned();
                    health.extension_update = extension_update_from_state(state);
                    health.site_access = state.get("siteAccess").and_then(|v| v.as_bool());
                    health.debugger = debugger_summary(health.extension_health.as_ref());
                    return Some(());
                }
                if reply.get("error").is_none() {
                    continue;
                }
                expected_id = 2;
                ws.send(Message::Text(
                    serde_json::json!({"id":2,"method":"ABExt.inspectTab","params":{}}).to_string(),
                ))
                .await
                .ok()?;
            } else {
                // Base's exact extension-generated validation error, not a host reply.
                health.transport_responsive =
                    reply.pointer("/error/message").and_then(|v| v.as_str())
                        == Some("inspectTab: no tab matches the requested session or target");
                if health.transport_responsive {
                    health.debugger = debugger_summary(None);
                }
                return Some(());
            }
        }
        None
    })
    .await;
    health
}

/// TCP liveness deliberately performs no WebSocket handshake or CDP request.
pub(crate) async fn relay_tcp_live(url: &str) -> bool {
    let Ok(uri) = url.parse::<tokio_tungstenite::tungstenite::http::Uri>() else {
        return false;
    };
    let Some(host) = uri.host() else { return false };
    let port = uri
        .port_u16()
        .unwrap_or(if uri.scheme_str() == Some("wss") {
            443
        } else {
            80
        });
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        tokio::net::TcpStream::connect((host.trim_matches(['[', ']']), port)),
    )
    .await
    .is_ok_and(|result| result.is_ok())
}

/// Sidecar identities plus TCP liveness are evidence of possible duplication,
/// not proof that two extensions belong to a single Chrome profile.
pub fn connected_relay_profiles() -> Vec<serde_json::Value> {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return vec![];
    };
    runtime.block_on(async {
        let probes = list_relay_profiles()
            .into_iter()
            .map(|(id, _, url)| async move {
                let identity = std::fs::read_to_string(relay_ext_profile_path_for(&id))
                    .ok()
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
                (identity, relay_tcp_live(&url).await)
            });
        live_profile_identities(futures_util::future::join_all(probes).await)
    })
}

fn live_profile_identities(
    profiles: impl IntoIterator<Item = (Option<serde_json::Value>, bool)>,
) -> Vec<serde_json::Value> {
    profiles
        .into_iter()
        .filter_map(|(identity, live)| if live { identity } else { None })
        .collect()
}

pub fn duplicate_extension_warnings(profiles: &[serde_json::Value]) -> Vec<String> {
    let mut groups = std::collections::BTreeMap::<
        (String, String),
        std::collections::BTreeMap<String, String>,
    >::new();
    for p in profiles {
        let field = |key| {
            p.get(key)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|v| !v.is_empty())
        };
        let (Some(email), Some(browser), Some(extension), Some(profile)) = (
            field("email"),
            field("browser"),
            field("extensionId"),
            field("id"),
        ) else {
            continue;
        };
        groups
            .entry((email.to_lowercase(), browser.to_string()))
            .or_default()
            .entry(extension.to_string())
            .or_insert_with(|| {
                format!(
                    "{profile} ({}, extension {extension})",
                    field("installType").unwrap_or("unknown")
                )
            });
    }
    groups.into_iter().filter(|(_, ids)| ids.len() > 1).map(|((email, browser), ids)| {
        let installs = ids.into_values().collect::<Vec<_>>().join(" and ");
        format!("possible duplicate chrome-use extensions: profiles {installs} report the same account {email} in {browser}; if both are installed in the same Chrome profile, disable one at chrome://extensions")
    }).collect()
}

/// Append a one-line record of how a CDP connection was established, to
/// `~/.chrome-use/connect-mode.log`. This is the smoking-gun detector for the
/// "Allow remote debugging?" consent modal: that modal ONLY appears on a raw
/// remote-debugging attach / a browser we launched with a debug port — NEVER on
/// the extension relay. When the modal reappears, this log says which session
/// took which path and when, so we can tell a code regression (`raw-port` /
/// `launched` while the relay was up) from Chrome's own extension-debugger
/// consent UX. Low volume (one line per connection); best-effort, never fails a
/// connection.
///
/// Each line also carries when, which process, and who started it (`ts=`,
/// `pid=`, `proc=`, `by=`, plus `headless=` for a launch). Without them,
/// thousands of `session=default mode=launched` lines (real launches: the
/// line is written after Chrome started) could not be attributed. `default`
/// only says no daemon set a session name, i.e. the launch ran in-process;
/// `cargo test` does that, but the old lines cannot prove it was the only
/// source, nor whether each window was visible.
pub fn log_connect_mode(ws_url: &str, launched: bool, session: &str, headless: Option<bool>) {
    let relay = relay_url();
    let relay_up = relay.is_some();
    let mode = if launched {
        "launched(debug-port)"
    } else if is_relay_url(ws_url) {
        "relay"
    } else if ws_url.contains("127.0.0.1") || ws_url.contains("localhost") {
        "raw-port-attach"
    } else {
        "remote-ws"
    };
    // A raw-port attach or a self-launch while the relay was available is the
    // exact thing that pops the consent modal — flag it loudly in the line.
    let suspect = (mode == "raw-port-attach" || launched) && relay_up;
    let line = connect_mode_line(
        session,
        mode,
        relay_up,
        suspect,
        ws_url,
        &chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        std::process::id(),
        &current_process_name(),
        std::env::var("CHROME_USE_SPAWNED_BY").ok().as_deref(),
        headless,
    );
    if let Some(home) = dirs::home_dir() {
        let path = home.join(".chrome-use").join("connect-mode.log");
        append_connect_mode_line(&path, &line, CONNECT_MODE_LOG_ROTATE_BYTES);
    }
}

fn append_connect_mode_line(path: &Path, line: &str, max_bytes: u64) {
    let _guard = CONNECT_MODE_LOG_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    crate::connection::rotate_log_if_oversized(path, max_bytes);
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    if let Ok(mut f) = opts.open(path) {
        let _ = f.write_all(line.as_bytes());
    }
}

/// One `connect-mode.log` line. `session=` and `mode=` stay first and the
/// added fields go at the end, so readers that match `session=<name> ` at the
/// start or pick out `mode=` keep working on old and new lines alike.
#[allow(clippy::too_many_arguments)]
fn connect_mode_line(
    session: &str,
    mode: &str,
    relay_up: bool,
    suspect: bool,
    ws_url: &str,
    ts: &str,
    pid: u32,
    proc_name: &str,
    spawned_by: Option<&str>,
    headless: Option<bool>,
) -> String {
    // Hosted browser URLs can carry credentials in userinfo, path and query.
    let ws_url = url::Url::parse(ws_url)
        .ok()
        .filter(|u| matches!(u.scheme(), "ws" | "wss"))
        .map(|u| u.origin().ascii_serialization())
        .unwrap_or_else(|| "[redacted]".to_string());
    let mut line = format!(
        "session={session} mode={mode} relay_up={relay_up}{} ws={ws_url} ts={ts} pid={pid} proc={}",
        if suspect { " CONSENT-MODAL-RISK" } else { "" },
        log_token(proc_name),
    );
    if let Some(h) = headless {
        line.push_str(&format!(" headless={h}"));
    }
    if let Some(by) = spawned_by.filter(|s| !s.is_empty()) {
        line.push_str(&format!(" by={}", log_token(by)));
    }
    line.push('\n');
    line
}

/// A value safe to put in one space-separated `key=value` field.
fn log_token(s: &str) -> String {
    let t: String = s
        .chars()
        .map(|c| {
            if c.is_whitespace() || c == '=' {
                '_'
            } else {
                c
            }
        })
        .take(80)
        .collect();
    if t.is_empty() {
        "?".to_string()
    } else {
        t
    }
}

fn current_process_name() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default()
}

/// `<pid>:<name>` of the process that ran this chrome-use command (its
/// parent: an agent harness, a shell, another *-use tool), for the
/// connect-mode log. Best effort; empty when it cannot be read.
pub fn caller_description() -> String {
    #[cfg(unix)]
    {
        // SAFETY: getppid has no preconditions and cannot fail.
        let ppid = unsafe { libc::getppid() };
        let name = std::process::Command::new("ps")
            .args(["-o", "comm=", "-p", &ppid.to_string()])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        let name = name.rsplit('/').next().unwrap_or("").to_string();
        format!("{ppid}:{name}")
    }
    #[cfg(not(unix))]
    {
        String::new()
    }
}

/// Sidecar recording the connected extension's version, written by the host when
/// it receives the extension's `hello` (sibling of `relay-cdp-url`). Lets
/// `doctor` surface which extension build is live without a CDP round-trip.
fn relay_ext_version_path() -> PathBuf {
    relay_url_path().with_file_name("relay-ext-version")
}

/// Version of the connected `ab-connect` extension, if the host learned it from
/// the extension's `hello`. `None` when no extension has connected since the
/// host started, or the extension predates version reporting.
pub fn relay_ext_version() -> Option<String> {
    let s = std::fs::read_to_string(relay_ext_version_path())
        .ok()?
        .trim()
        .to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Sidecar recording WHICH Chrome profile the relay is bound to, written by the
/// host from the extension's `hello` (issue #60). With many profiles, "logged
/// out" on a site is otherwise indistinguishable from "wrong profile entirely" —
/// this lets `doctor`/`extension status` name the driving profile. Sibling of
/// `relay-cdp-url`.
fn relay_ext_profile_path() -> PathBuf {
    relay_url_path().with_file_name("relay-ext-profile")
}

/// Read one version sidecar, treating blank as absent.
fn read_ext_version_file(path: PathBuf) -> Option<String> {
    let s = std::fs::read_to_string(path).ok()?.trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Choose between the two notions of "driving": the focus-based winner (same
/// source the endpoint selection uses) and the generic last-`hello` sidecar.
///
/// Pure, so the preference is testable without touching the filesystem.
/// `most_recently_focused_profile` deliberately returns `None` when the choice
/// is not clean — fewer than two profiles, any profile whose extension is too
/// old to report focus, or a tie — and in exactly those cases the generic
/// sidecar is the best answer available, so it is the fallback, not the
/// primary.
fn prefer_focused_profile(
    focused: Option<(String, Option<String>)>,
    generic: Option<(String, Option<String>)>,
) -> Option<(String, Option<String>)> {
    focused.or(generic)
}

/// The profile the CLI is actually driving, for anything that REPORTS it.
///
/// There used to be two answers in this codebase. The header line and the
/// endpoint selection used `most_recently_focused_profile()`; the `profile:`
/// line, `drivingProfileId`, `browsers`' default column, doctor, and the
/// version resolver used `relay_ext_profile()` — the generic sidecar, which
/// belongs to whoever sent `hello` last. With two profiles connected those
/// disagree, which is what #319 actually was: `status` printed
/// `driving 27ade1bc…` above `profile: 696d9cb7…`. Fixing the version's
/// per-profile storage (v1.5.122) did not help, because the lookup still used
/// the wrong id. One answer, used everywhere that reports it.
pub fn driving_profile() -> Option<(String, Option<String>)> {
    prefer_focused_profile(
        most_recently_focused_profile().map(|(id, email, _)| (id, email)),
        relay_ext_profile(),
    )
}

/// The extension version of the profile the relay is actually DRIVING.
///
/// Use this wherever a version is shown next to a profile. Falls back to the
/// generic sidecar when the driving profile is unknown or has no per-profile
/// file: an extension too old to report `profileId` writes only the generic
/// one, and reporting "unknown" for those would be a regression dressed up as
/// a fix.
pub fn relay_ext_version_driving() -> Option<String> {
    if let Some((id, _)) = driving_profile() {
        if let Some(version) = read_ext_version_file(relay_ext_version_path_for(&id)) {
            return Some(version);
        }
    }
    relay_ext_version()
}

/// The Chrome profile the relay is currently driving, as `(id, email)` learned
/// from the extension's `hello`. `id` is a stable per-profile UUID (always
/// present on a new-enough extension); `email` is the signed-in account, only
/// present when the profile granted the optional `identity` permission. `None`
/// when no profile-aware extension has connected yet.
pub fn relay_ext_profile() -> Option<(String, Option<String>)> {
    let s = std::fs::read_to_string(relay_ext_profile_path()).ok()?;
    parse_ext_profile(&s)
}

/// Parse the `relay-ext-profile` sidecar JSON into `(id, email)`. Pure, so the
/// shape can be unit-tested without touching the filesystem. Returns `None` when
/// the id is absent/blank; an empty/missing email becomes `None`.
fn parse_ext_profile(s: &str) -> Option<(String, Option<String>)> {
    let v: serde_json::Value = serde_json::from_str(s.trim()).ok()?;
    let id = v.get("id").and_then(|x| x.as_str())?.trim().to_string();
    if id.is_empty() {
        return None;
    }
    let email = v
        .get("email")
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Some((id, email))
}

// --- Per-profile relay endpoints (issue #60 `--browser` selection) -----------
//
// With several Chrome profiles, each profile's extension worker spawns its OWN
// native-messaging host, and they all clobber the single `relay-cdp-url` (last
// writer wins) — which is why the bound profile is non-deterministic. To let a
// session *pick* a profile deterministically, each host ALSO writes a stable
// per-profile sidecar keyed by the `hello`'s profileId:
//   relay-cdp-url-<id>      — that host's ws URL (unique per host/profile)
//   relay-ext-profile-<id>  — {id,email}
// removed by that host on disconnect. `--browser <id|email-substr>` resolves to
// `relay-cdp-url-<id>`; the generic file stays the (last-writer) default.

/// Milliseconds since the Unix epoch on the host clock. Used to timestamp
/// per-profile focus so profiles on the same machine are directly comparable.
fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Keep a profileId safe as a filename suffix. profileIds are UUIDs, but be
/// defensive against anything the extension might report.
fn sanitize_profile_id(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn relay_url_path_for(id: &str) -> PathBuf {
    relay_url_path().with_file_name(format!("relay-cdp-url-{}", sanitize_profile_id(id)))
}

fn relay_ext_profile_path_for(id: &str) -> PathBuf {
    relay_url_path().with_file_name(format!("relay-ext-profile-{}", sanitize_profile_id(id)))
}

/// The extension version reported by ONE profile's worker.
///
/// The generic `relay-ext-version` is written by whichever worker sent `hello`
/// last, so with several profiles connected it can describe a profile other
/// than the one being driven — `status` printed "live 0.5.21" next to a driving
/// profile that was on 0.5.26 (#319). The endpoint already had this per-profile
/// treatment (`relay_url_path_for`); the version did not. Same naming and same
/// sanitiser, so the pair stays findable together on disk.
fn relay_ext_version_path_for(id: &str) -> PathBuf {
    relay_url_path().with_file_name(format!("relay-ext-version-{}", sanitize_profile_id(id)))
}

/// Every relay endpoint the native host has published — the generic
/// `relay-cdp-url` and each `relay-cdp-url-<id>`, whether or not its profile
/// sidecar is there. Lets a daemon tell "driving a relay profile whose
/// identity is unknown" apart from "not on the relay at all".
pub fn relay_endpoints() -> Vec<String> {
    let Some(dir) = relay_url_path().parent().map(|p| p.to_path_buf()) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("relay-cdp-url"))
        })
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| s.starts_with("ws://"))
        .collect()
}

/// Every profile whose extension worker is currently connected: `(id, email,
/// ws_url)`. Reads the per-profile sidecars next to `relay-cdp-url`. Powers
/// `chrome-use browsers` and `--browser` resolution.
pub fn list_relay_profiles() -> Vec<(String, Option<String>, String)> {
    let Some(dir) = relay_url_path().parent().map(|p| p.to_path_buf()) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(suffix) = name.strip_prefix("relay-ext-profile-") else {
            continue;
        };
        // Resolve via the recorded id (not the filename suffix) so email rides along.
        let Some((id, email)) = std::fs::read_to_string(entry.path())
            .ok()
            .and_then(|s| parse_ext_profile(&s))
        else {
            continue;
        };
        // Pair with its live ws URL; skip if the endpoint file is gone (host died).
        let Some(ws) = std::fs::read_to_string(relay_url_path_for(suffix))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| s.starts_with("ws://"))
        else {
            continue;
        };
        out.push((id, email, ws));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

// --- Strict profile <-> endpoint resolution (issues #461, #472) --------------
//
// A session bound to a relay profile is bound to the profile's IDENTITY. The
// native host binds a fresh port and guid every time it starts, so the ws URL
// is only where that profile happens to be right now. These two lookups are
// what binding and reconnecting use, and unlike `list_relay_profiles` (which
// is for display and quietly drops anything it can't pair) they read EVERY
// per-profile sidecar and refuse whenever the answer isn't unique: a session
// must never land on another profile because a sidecar was missing, corrupt or
// duplicated. The generic `relay-cdp-url` / `relay-ext-profile` pair is not
// consulted — different hosts write it at different moments.

/// Every per-profile relay sidecar in the relay dir, unfiltered.
#[derive(Debug, Default, Clone)]
pub(crate) struct RelaySidecars {
    /// `relay-cdp-url-<suffix>` → its trimmed contents; `None` when unreadable.
    pub endpoints: Vec<(String, Option<String>)>,
    /// `relay-ext-profile-<suffix>` → its contents; `None` when unreadable.
    pub profiles: Vec<(String, Option<String>)>,
}

/// Why a bound profile's current endpoint could not be resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileEndpointError {
    /// The profile has no relay connected right now (its host is down or has
    /// not received the extension's `hello` yet). Worth waiting for.
    NotConnected(String),
    /// The sidecars disagree, are unreadable or corrupt. Never retried into a
    /// guess: the caller refuses.
    Ambiguous(String),
}

impl std::fmt::Display for ProfileEndpointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProfileEndpointError::NotConnected(m) | ProfileEndpointError::Ambiguous(m) => {
                f.write_str(m)
            }
        }
    }
}

fn read_relay_sidecars() -> Result<RelaySidecars, String> {
    let Some(dir) = relay_url_path().parent().map(|p| p.to_path_buf()) else {
        return Ok(RelaySidecars::default());
    };
    read_relay_sidecars_in(&dir)
}

pub(crate) fn read_relay_sidecars_in(dir: &std::path::Path) -> Result<RelaySidecars, String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(RelaySidecars::default()),
        Err(e) => {
            return Err(format!(
                "cannot read the relay directory {}: {e}",
                dir.display()
            ))
        }
    };
    let mut out = RelaySidecars::default();
    for entry in entries {
        let entry =
            entry.map_err(|e| format!("cannot list the relay directory {}: {e}", dir.display()))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            // A sidecar whose name can't be read can't be ruled out either.
            let lossy = name.to_string_lossy();
            if lossy.starts_with("relay-cdp-url-") || lossy.starts_with("relay-ext-profile-") {
                return Err(format!(
                    "the relay directory {} holds a sidecar with an unreadable name ({lossy})",
                    dir.display()
                ));
            }
            continue;
        };
        let read = || std::fs::read_to_string(entry.path()).ok();
        if let Some(suffix) = name.strip_prefix("relay-cdp-url-") {
            out.endpoints
                .push((suffix.to_string(), read().map(|s| s.trim().to_string())));
        } else if let Some(suffix) = name.strip_prefix("relay-ext-profile-") {
            out.profiles.push((suffix.to_string(), read()));
        }
    }
    out.endpoints.sort();
    out.profiles.sort();
    Ok(out)
}

fn normalize_ws(ws: &str) -> &str {
    ws.trim().trim_end_matches('/')
}

/// The current relay endpoint of the profile `id`, from the sidecars as given.
/// Pure. `Ok` only when exactly one consistent pair names it and no other
/// sidecar claims the same endpoint.
pub(crate) fn endpoint_for_profile_in(
    sc: &RelaySidecars,
    id: &str,
) -> Result<String, ProfileEndpointError> {
    use ProfileEndpointError::{Ambiguous, NotConnected};
    let id = id.trim();
    if id.is_empty() {
        return Err(Ambiguous("the bound profile id is empty".into()));
    }
    let own = sanitize_profile_id(id);
    let not_connected = || {
        NotConnected(format!(
            "Chrome profile {id} has no extension relay connected right now"
        ))
    };
    // Its own identity record must exist, parse, and name exactly this id.
    match sc.profiles.iter().find(|(s, _)| *s == own) {
        None => return Err(not_connected()),
        Some((_, None)) => {
            return Err(Ambiguous(format!(
                "the relay profile record relay-ext-profile-{own} cannot be read"
            )))
        }
        Some((_, Some(raw))) => match parse_ext_profile(raw) {
            Some((rid, _)) if rid == id => {}
            Some((rid, _)) => {
                return Err(Ambiguous(format!(
                    "the relay profile record relay-ext-profile-{own} names profile {rid}, not {id}"
                )))
            }
            None => {
                return Err(Ambiguous(format!(
                    "the relay profile record relay-ext-profile-{own} is corrupt"
                )))
            }
        },
    }
    // No other record may claim the same identity.
    if let Some((other, _)) = sc.profiles.iter().find(|(s, raw)| {
        *s != own
            && raw
                .as_deref()
                .and_then(parse_ext_profile)
                .is_some_and(|(rid, _)| rid == id)
    }) {
        return Err(Ambiguous(format!(
            "two relay profile records claim profile {id} (relay-ext-profile-{own} and relay-ext-profile-{other})"
        )));
    }
    let ws = match sc.endpoints.iter().find(|(s, _)| *s == own) {
        None => return Err(not_connected()),
        Some((_, None)) => {
            return Err(Ambiguous(format!(
                "the relay endpoint relay-cdp-url-{own} cannot be read"
            )))
        }
        Some((_, Some(ws))) if ws.starts_with("ws://") => ws.clone(),
        Some((_, Some(_))) => {
            return Err(Ambiguous(format!(
                "the relay endpoint relay-cdp-url-{own} does not hold a ws:// URL"
            )))
        }
    };
    // Every other endpoint sidecar must be readable and name a different
    // endpoint; otherwise this one might not be ours alone.
    for (s, other) in sc.endpoints.iter().filter(|(s, _)| *s != own) {
        match other {
            None => {
                return Err(Ambiguous(format!(
                    "the relay endpoint relay-cdp-url-{s} cannot be read, so it can't be ruled out"
                )))
            }
            Some(o) if !o.starts_with("ws://") => {
                return Err(Ambiguous(format!(
                "the relay endpoint relay-cdp-url-{s} holds no ws:// URL, so it can't be ruled out"
            )))
            }
            Some(o) if normalize_ws(o) == normalize_ws(&ws) => {
                return Err(Ambiguous(format!(
                "relay endpoints relay-cdp-url-{own} and relay-cdp-url-{s} name the same address"
            )))
            }
            Some(_) => {}
        }
    }
    Ok(ws)
}

/// Which relay profile owns the endpoint `ws`, from the sidecars as given.
/// Pure. `Ok(None)`: no per-profile sidecar names it (a raw CDP endpoint, or
/// the generic relay of an extension too old to report its profile).
/// `Err`: it is, or might be, a profile endpoint whose owner isn't unique.
pub(crate) fn profile_for_endpoint_in(
    sc: &RelaySidecars,
    ws: &str,
) -> Result<Option<String>, String> {
    let want = normalize_ws(ws);
    if want.is_empty() {
        return Ok(None);
    }
    // Any endpoint sidecar that is unreadable, half-written or corrupt might
    // name this endpoint, so nothing is known.
    if let Some((s, _)) = sc
        .endpoints
        .iter()
        .find(|(_, c)| !c.as_deref().is_some_and(|c| c.starts_with("ws://")))
    {
        return Err(format!(
            "the relay endpoint relay-cdp-url-{s} cannot be read or holds no ws:// URL, so the owner of {want} can't be determined"
        ));
    }
    let matches: Vec<&String> = sc
        .endpoints
        .iter()
        .filter(|(_, c)| c.as_deref().map(normalize_ws) == Some(want))
        .map(|(s, _)| s)
        .collect();
    let suffix = match matches.as_slice() {
        [] => return Ok(None),
        [one] => *one,
        many => {
            return Err(format!(
                "{} relay endpoint records name {want} ({}), so its profile can't be determined",
                many.len(),
                many.iter()
                    .map(|s| format!("relay-cdp-url-{s}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        }
    };
    let id = match sc.profiles.iter().find(|(s, _)| s == suffix) {
        None => {
            return Err(format!(
                "relay endpoint {want} has no profile record (relay-ext-profile-{suffix})"
            ))
        }
        Some((_, None)) => {
            return Err(format!(
                "the relay profile record relay-ext-profile-{suffix} cannot be read"
            ))
        }
        Some((_, Some(raw))) => match parse_ext_profile(raw) {
            Some((id, _)) if sanitize_profile_id(&id) == *suffix => id,
            Some((id, _)) => {
                return Err(format!(
                    "the relay profile record relay-ext-profile-{suffix} names profile {id}, which does not match its file"
                ))
            }
            None => {
                return Err(format!(
                    "the relay profile record relay-ext-profile-{suffix} is corrupt"
                ))
            }
        },
    };
    // Round-trip: the profile must resolve back to this endpoint and nothing
    // else may claim it (duplicate records, unreadable neighbours).
    match endpoint_for_profile_in(sc, &id) {
        Ok(back) if normalize_ws(&back) == want => Ok(Some(id)),
        Ok(back) => Err(format!("profile {id} resolves to {back}, not {want}")),
        Err(e) => Err(e.to_string()),
    }
}

/// The current relay endpoint of a bound profile, read from disk. See
/// [`endpoint_for_profile_in`].
pub fn relay_endpoint_for_profile(id: &str) -> Result<String, ProfileEndpointError> {
    let sc = read_relay_sidecars().map_err(ProfileEndpointError::Ambiguous)?;
    endpoint_for_profile_in(&sc, id)
}

/// The relay profile that owns `ws`, read from disk. See
/// [`profile_for_endpoint_in`]. Anything that is not a `ws://` URL is not a
/// relay endpoint and gives `Ok(None)` without reading the disk.
pub fn relay_profile_for_endpoint(ws: &str) -> Result<Option<String>, String> {
    if !ws.trim().starts_with("ws://") {
        return Ok(None);
    }
    let sc = read_relay_sidecars()?;
    profile_for_endpoint_in(&sc, ws)
}

/// The relay profile whose host is currently serving `endpoint`, if any.
///
/// The endpoint is a per-start `ws://127.0.0.1:<port>/<guid>`, so it changes on
/// every relay host restart while the profile id does not. Tab ownership is
/// keyed on this to survive that restart (issue #461). Only the per-profile
/// sidecars are consulted: the generic `relay-cdp-url` and `relay-ext-profile`
/// are written at different moments by whichever host ran last, so pairing
/// them could name the wrong profile, and a wrong answer here hands one
/// profile's recorded tabs to another. No match means no identity.
pub fn relay_profile_id_for_endpoint(endpoint: &str) -> Option<String> {
    let dir = relay_url_path().parent()?.to_path_buf();
    profile_id_for_endpoint_in(&dir, endpoint)
}

/// [`relay_profile_id_for_endpoint`] over the sidecars in `dir`.
///
/// The same strict resolution the session binding uses
/// ([`profile_for_endpoint_in`]): every `relay-cdp-url-<id>` in the directory
/// is checked, not just the ones that pair with a readable profile sidecar
/// ([`list_relay_profiles`] skips broken pairs, which would let one valid
/// sidecar win while a broken one claims the same endpoint). Anything that
/// cannot be ruled out refuses: an unreadable directory, entry or sidecar
/// name, an endpoint sidecar that cannot be read or does not hold a `ws://`
/// URL, two sidecars naming the endpoint, a matching sidecar whose profile
/// record is missing, corrupt or names another id, or a second record
/// claiming that id. A missing directory has no identity to offer either.
fn profile_id_for_endpoint_in(dir: &Path, endpoint: &str) -> Option<String> {
    let sc = match std::fs::metadata(dir) {
        Ok(_) => read_relay_sidecars_in(dir).ok()?,
        Err(_) => return None,
    };
    profile_for_endpoint_in(&sc, endpoint).ok().flatten()
}

/// Resolve a `--browser` selector to a profile's relay ws URL. Matches a
/// profileId (exact or prefix) or an email substring (case-insensitive).
/// Returns `Err` with the available list when nothing/ambiguous matches.
pub fn relay_url_for_browser(selector: &str) -> Result<String, String> {
    relay_profile_for_browser(selector).map(|(_, _, ws)| ws)
}

/// Never infer the user's identity from a focused window or the last host
/// to register. Call only for implicit selection, after checking bindings.
pub fn require_unambiguous_relay() -> Result<(), String> {
    if list_relay_profiles().len() > 1 {
        return Err("profile_required: Multiple Chrome profiles are connected. Run `chrome-use browsers`, then use `--browser <name|email|id>` or set `profiles.default` in ~/.chrome-use/config.json. No profile was selected.".into());
    }
    Ok(())
}

/// Resolve a relay endpoint for an optional browser selector (or `AGENT_BROWSER_PROFILE`),
/// falling back to the generic `relay_url()` when no selector is given.
pub fn relay_url_for_selector_or_default(selector: Option<&str>) -> Result<Option<String>, String> {
    if let Some(sel) = selector.filter(|s| !s.trim().is_empty()) {
        return relay_url_for_browser(sel).map(Some);
    }
    if let Ok(prof) = std::env::var("AGENT_BROWSER_PROFILE") {
        let prof = prof.trim();
        if !prof.is_empty() {
            return relay_url_for_browser(prof).map(Some);
        }
    }
    if let Some((selector, _)) = crate::profiles::load_profiles_config()
        .as_ref()
        .and_then(crate::profiles::configured_default)
    {
        return crate::profiles::resolve_connected(&selector).map(|row| row.ws);
    }
    require_unambiguous_relay()?;
    Ok(relay_url())
}

/// The same resolution, but keeping the profile's identity as well as its
/// endpoint.
///
/// `--remember` needs the *account*, not the socket: a rule is written against
/// a portable key (a gaia id) that only `Local State` can supply, and email is
/// the one field both the relay and `Local State` carry. Dropping it here and
/// re-resolving later would mean matching the selector twice and possibly
/// landing on a different profile the second time.
pub fn relay_profile_for_browser(
    selector: &str,
) -> Result<(String, Option<String>, String), String> {
    // Matching (display name, directory, email, id, name prefix) and the
    // "not connected — here's how" errors live with the profile inventory.
    crate::profiles::resolve_connected(selector).map(|row| {
        (
            row.relay_id.unwrap_or_default(),
            row.relay_email.or(row.email),
            row.ws.unwrap_or_default(),
        )
    })
}

/// Short one-line label for a profile in a warning (email if known, else id).
pub fn profile_label(id: &str, email: Option<&str>) -> String {
    match email {
        Some(e) if !e.is_empty() => format!("{e} ({id})"),
        _ => id.to_string(),
    }
}

/// A per-profile record's focus timestamp (host-clock millis). `0` when the
/// record predates focus tracking (old extension), so such profiles sort last.
fn parse_focused_at(s: &str) -> u64 {
    serde_json::from_str::<serde_json::Value>(s.trim())
        .ok()
        .and_then(|v| v.get("focusedAt").and_then(|x| x.as_u64()))
        .unwrap_or(0)
}

/// Pure default-profile selection. Given `(id, email, ws, focusedAt)` for every
/// connected profile, pick the most recently focused one — the profile the user
/// is actively using. Returns `None` (caller keeps the legacy last-writer
/// default and warns) when there are fewer than two profiles, when no profile
/// carries focus data, or when the newest focus is a tie (genuinely ambiguous —
/// never guess between equally-fresh profiles).
fn pick_focused_default(
    profiles: &[(String, Option<String>, String, u64)],
) -> Option<(String, Option<String>, String)> {
    if profiles.len() < 2 {
        return None;
    }
    // Any profile without focus data (0) makes the comparison unreliable — an
    // old-extension profile the user is actively using reports no focus, so it
    // would be silently bypassed. Fall back to the warn+legacy path instead.
    if profiles.iter().any(|p| p.3 == 0) {
        return None;
    }
    let max = profiles.iter().map(|p| p.3).max().unwrap_or(0);
    if max == 0 {
        return None;
    }
    let mut at_max = profiles.iter().filter(|p| p.3 == max);
    let winner = at_max.next()?;
    if at_max.next().is_some() {
        return None; // tie on the freshest focus → ambiguous
    }
    Some((winner.0.clone(), winner.1.clone(), winner.2.clone()))
}

/// The connected profile the CLI should drive by default when `--browser` isn't
/// given: the most recently focused one. `None` when there are fewer than two
/// profiles (unambiguous / legacy path) or the choice is ambiguous. Reads the
/// per-profile focus timestamps written by the native host.
pub fn most_recently_focused_profile() -> Option<(String, Option<String>, String)> {
    let enriched: Vec<(String, Option<String>, String, u64)> = list_relay_profiles()
        .into_iter()
        .map(|(id, email, ws)| {
            let focused = std::fs::read_to_string(relay_ext_profile_path_for(&id))
                .map(|s| parse_focused_at(&s))
                .unwrap_or(0);
            (id, email, ws, focused)
        })
        .collect();
    pick_focused_default(&enriched)
}

/// Hidden `__nm-host` mode: launched by Chrome for the ab-connect extension.
///
/// Bridges the extension (native-messaging stdio, envelope protocol) to a local
/// **CDP WebSocket endpoint** that chrome-use connects to like any Chrome.
/// `relay::RelayState` translates envelope ⇄ raw CDP and emulates browser-level
/// Target discovery. The ws URL carries an unguessable guid (written to a 600
/// file) so only this user's chrome-use — not arbitrary local processes —
/// can drive the browser. No token, no user interaction.
/// The version of the binary at this host's path, re-read only when the file
/// changes: a background upgrade replaces it while this host keeps running
/// the old image, and the extension switches over once it sees the new one.
#[derive(Default)]
struct OnDiskVersion {
    modified: Option<std::time::SystemTime>,
    version: Option<String>,
}

async fn cli_report(on_disk: &tokio::sync::Mutex<OnDiskVersion>) -> serde_json::Value {
    let modified = std::env::current_exe()
        .ok()
        .and_then(|exe| std::fs::metadata(exe).ok())
        .and_then(|m| m.modified().ok());
    let mut cached = on_disk.lock().await;
    if cached.version.is_none() || cached.modified != modified {
        cached.version = tokio::task::spawn_blocking(crate::upgrade::on_disk_version)
            .await
            .ok()
            .flatten();
        cached.modified = modified;
    }
    let version = cached.version.clone();
    drop(cached);
    tokio::task::spawn_blocking(move || crate::upgrade::host_report(version))
        .await
        .unwrap_or(serde_json::Value::Null)
}

pub fn run_nm_host() {
    std::env::set_var(crate::upgrade::UNDER_CHROME_ENV, "1");
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            nm_log(&format!("[nm-host] runtime build failed: {e}"));
            return;
        }
    };
    rt.block_on(nm_host_main());
}

/// A failed accept is not a closed native messaging port. Dropping the
/// listener here would leave Chrome receiving pongs for an unreachable relay.
/// Delay consecutive errors to avoid spinning under resource pressure.
async fn accept_relay_client<T, F, Fut>(mut accept: F, log: impl Fn(&str)) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::io::Result<T>>,
{
    let mut delay = std::time::Duration::from_millis(50);
    let mut failures = 0u64;
    loop {
        match accept().await {
            Ok(client) => return client,
            Err(error) => {
                failures += 1;
                if failures.is_power_of_two() {
                    log(&format!(
                        "[nm-host] relay accept failed ({failures}): {error}; retrying"
                    ));
                }
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(std::time::Duration::from_secs(1));
            }
        }
    }
}

async fn nm_host_main() {
    use crate::native::relay::{RelayOut, RelayState};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::{mpsc, Mutex};

    /// client_id -> unbounded sender feeding that client's ws writer.
    type ClientMap = Arc<Mutex<HashMap<u64, mpsc::UnboundedSender<String>>>>;

    nm_log(&format!(
        "[nm-host] start argv={:?}",
        std::env::args().skip(1).collect::<Vec<_>>()
    ));

    let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
        Ok(l) => l,
        Err(e) => {
            nm_log(&format!("[nm-host] bind failed: {e}"));
            return;
        }
    };
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
    let guid = random_guid();
    let url = format!("ws://127.0.0.1:{port}/{guid}");
    let url_path = relay_url_path();
    if write_relay_endpoint(&url_path, &url).is_err() {
        nm_log("[nm-host] cannot publish private endpoint");
        return;
    }
    nm_log("[nm-host] relay ready");
    let maintenance_endpoint = url.clone();
    tokio::spawn(async move {
        let mut previous = "normal";
        let mut ticks = 0;
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            let level = crate::diag::memory_pressure();
            if level != previous && level != "unknown" {
                nm_log(&format!("[nm-host] memory pressure {level}"));
                previous = level;
            }
            ticks += 1;
            if ticks < 5 && !matches!(level, "warning" | "critical") {
                continue;
            }
            ticks = 0;
            if let Some(idle) = crate::group_lifecycle::cleanup_idle() {
                let _ = tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    crate::group_lifecycle::guarded_sweep(&maintenance_endpoint, idle),
                )
                .await;
            }
        }
    });

    let state = Arc::new(Mutex::new(RelayState::new()));
    let clients: ClientMap = Arc::new(Mutex::new(HashMap::new()));
    let next_client_id = Arc::new(AtomicU64::new(1));
    let (to_ext, mut to_ext_rx) = mpsc::channel::<Vec<u8>>(4096);
    // Panel filesystem work must not block relay replies or accept unbounded
    // work. This gate is separate from CDP and never prepares a browser.
    let panel_jobs = Arc::new(tokio::sync::Semaphore::new(PANEL_JOBS));
    // Desktop recovery is a distinct, explicitly requested protocol. It never
    // borrows panel authority and serializes native operations separately.
    let native_focus = crate::native::focus_recovery::NativeFocusHost::new();
    let native_focus_jobs = Arc::new(tokio::sync::Semaphore::new(1));

    // Single writer to Chrome (extension) over stdout, native-messaging framed.
    tokio::spawn(async move {
        let mut out = tokio::io::stdout();
        while let Some(frame) = to_ext_rx.recv().await {
            let len = (frame.len() as u32).to_ne_bytes();
            if out.write_all(&len).await.is_err() || out.write_all(&frame).await.is_err() {
                break;
            }
            let _ = out.flush().await;
        }
    });

    // Accept chrome-use CDP clients on the guid-scoped ws endpoint.
    {
        let state = state.clone();
        let clients = clients.clone();
        let next_client_id = next_client_id.clone();
        let to_ext = to_ext.clone();
        let guid = guid.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = accept_relay_client(|| listener.accept(), nm_log).await;
                let st = state.clone();
                let client_id = next_client_id.fetch_add(1, Ordering::Relaxed);
                let (ctx, crx) = mpsc::unbounded_channel::<String>();
                clients.lock().await.insert(client_id, ctx);
                let tx = to_ext.clone();
                let g = guid.clone();
                let cls = clients.clone();
                tokio::spawn(async move {
                    handle_cdp_client(stream, g, st, client_id, crx, tx, cls).await;
                });
            }
        });
    }

    // Keep the CLI current for people who only use the side panel and never
    // run a command: refresh the cached latest release, and start the
    // background upgrade when it is newer (it runs outside Chrome's process
    // tree, see `upgrade::start_background_upgrade`).
    tokio::task::spawn_blocking(crate::upgrade::update_from_host);
    let cli_on_disk = Arc::new(Mutex::new(OnDiskVersion::default()));

    // Extension → host frames.
    let mut stdin = tokio::io::stdin();
    // The profileId this host got from `hello` — so we can clean up our
    // per-profile sidecars on disconnect (issue #60).
    let mut bound_profile_id: Option<String> = None;
    let mut bound_profile_email: Option<String> = None;
    let mut bound_identity = serde_json::json!({});
    loop {
        let mut len_buf = [0u8; 4];
        if stdin.read_exact(&mut len_buf).await.is_err() {
            break;
        }
        let len = u32::from_ne_bytes(len_buf) as usize;
        let mut buf = vec![0u8; len];
        if stdin.read_exact(&mut buf).await.is_err() {
            break;
        }
        let v: serde_json::Value = match serde_json::from_slice(&buf) {
            Ok(v) => v,
            Err(_) => continue,
        };
        // Answered here rather than by the relay so the reply can carry the
        // CLI's version report (`cli`), which the extension's "out of date"
        // banner reads; the extension pings again while an upgrade runs.
        if v.get("method").and_then(|m| m.as_str()) == Some("ping") {
            let tx = to_ext.clone();
            let on_disk = cli_on_disk.clone();
            tokio::spawn(async move {
                let cli = cli_report(&on_disk).await;
                let reply = serde_json::json!({"method": "pong", "params": {"cli": cli}});
                let _ = tx.send(reply.to_string().into_bytes()).await;
            });
            continue;
        }
        // The extension's "update CLI" button.
        if v.get("method").and_then(|m| m.as_str()) == Some("upgradeCli") {
            let tx = to_ext.clone();
            tokio::spawn(async move {
                let started = tokio::task::spawn_blocking(crate::upgrade::start_background_upgrade)
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
                let params = match started {
                    // false: one is already running, which is what was asked.
                    Ok(_) => serde_json::json!({"started": true}),
                    Err(error) => serde_json::json!({
                        "started": false,
                        "error": error,
                        "command": crate::upgrade::manual_upgrade_command(),
                    }),
                };
                let reply = serde_json::json!({"method": "upgradeCliResult", "params": params});
                let _ = tx.send(reply.to_string().into_bytes()).await;
            });
            continue;
        }
        if v.get("method").and_then(|m| m.as_str()) == Some("nativeFocusRevoke") {
            if let Some(token) = v
                .get("token")
                .and_then(|value| value.as_str())
                .filter(|token| token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                native_focus.revoke(token);
            }
            continue;
        }
        if v.get("method").and_then(|m| m.as_str()) == Some("nativeFocus") {
            let Some(request_id) = v
                .get("requestId")
                .and_then(|value| value.as_str())
                .filter(|id| !id.is_empty() && id.len() <= 128 && id.is_ascii())
                .map(str::to_string)
            else {
                continue;
            };
            if v["operation"].as_str() == Some("finish") {
                if let Some(token) = v["params"]["token"].as_str() {
                    native_focus.revoke(token);
                }
            }
            let host = native_focus.clone();
            let tx = to_ext.clone();
            let jobs = native_focus_jobs.clone();
            tokio::spawn(async move {
                let slot = if v["operation"].as_str() == Some("finish") {
                    match tokio::time::timeout(
                        std::time::Duration::from_secs(12),
                        jobs.acquire_owned(),
                    )
                    .await
                    {
                        Ok(Ok(slot)) => Ok(slot),
                        _ => Err(()),
                    }
                } else {
                    jobs.try_acquire_owned().map_err(|_| ())
                };
                let result = match slot {
                    Ok(_slot) => {
                        host.request(v["operation"].as_str().unwrap_or(""), &v["params"])
                            .await
                    }
                    Err(_) => {
                        Err("Native focus operation is busy; it was not replayed".to_string())
                    }
                };
                let reply = match result {
                    Ok(result) => {
                        serde_json::json!({"method":"nativeFocusReply","requestId":request_id,"result":result})
                    }
                    Err(error) => {
                        serde_json::json!({"method":"nativeFocusReply","requestId":request_id,"error":error})
                    }
                };
                let _ = tx.send(reply.to_string().into_bytes()).await;
            });
            continue;
        }
        if v.get("method").and_then(|m| m.as_str()) == Some("agentPanel") {
            let Some(request_id) = v
                .get("requestId")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty() && s.len() <= 80)
                .map(ToString::to_string)
            else {
                continue;
            };
            let operation = v
                .get("operation")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let params = v.get("params").cloned().unwrap_or(serde_json::Value::Null);
            let panel_profile = bound_profile_id.clone();
            let tx = to_ext.clone();
            let jobs = panel_jobs.clone();
            let received = std::time::Instant::now();
            tokio::spawn(async move {
                let result = run_panel_job(jobs, PANEL_QUEUE_WAIT, move || {
                    // Time queued here comes out of a waiting read's wait, so
                    // it still answers well inside the bridge's 15 s (#926).
                    let params =
                        crate::agent_panel::read_wait_left(&operation, &params, received.elapsed());
                    crate::agent_panel::handle_for_profile(
                        &operation,
                        &params,
                        panel_profile.as_deref(),
                    )
                })
                .await;
                let mut reply =
                    serde_json::json!({"method": "agentPanelReply", "requestId": request_id});
                match result {
                    Ok(result) => reply["result"] = result,
                    Err(error) => reply["error"] = error.into(),
                }
                let _ = tx.send(reply.to_string().into_bytes()).await;
            });
            continue;
        }
        // Extension version handshake: record it next to the relay URL so
        // `doctor` can report which extension build is live (and whether it's
        // behind). Best-effort; the message carries no CDP payload.
        if v.get("method").and_then(|m| m.as_str()) == Some("hello") {
            let capabilities = v
                .get("capabilities")
                .and_then(|x| x.as_array())
                .into_iter()
                .flatten()
                .filter_map(|x| x.as_str().map(ToString::to_string));
            state.lock().await.set_extension_capabilities(capabilities);
            let reported_version = v.get("version").and_then(|x| x.as_str());
            if let Some(ver) = reported_version {
                let _ = std::fs::write(relay_ext_version_path(), ver);
            }
            // Record which profile is driving (issue #60), if the extension
            // reported one. Stored as JSON so `email` can be added when present.
            if let Some(id) = v.get("profileId").and_then(|x| x.as_str()) {
                let email = v.get("profileEmail").and_then(|x| x.as_str());
                bound_identity = serde_json::json!({
                    "extensionId": v.get("extensionId"),
                    "installType": v.get("installType"),
                    "browser": v.get("browser"),
                });
                let rec = serde_json::json!({ "id": id, "email": email }).to_string();
                let _ = std::fs::write(relay_ext_profile_path(), &rec);
                // Stable per-profile endpoint so `--browser <id>` can pin to THIS
                // profile regardless of who last clobbered the generic file.
                let _ = write_relay_endpoint(&relay_url_path_for(id), &url);
                // ...and the version alongside it, for the same reason: the
                // generic file belongs to whoever said `hello` last, which is
                // not necessarily the profile we drive (#319). Only here — the
                // `focus` ping below carries no version, so it must not write
                // one and blank out a good value.
                if let Some(ver) = reported_version {
                    let _ = std::fs::write(relay_ext_version_path_for(id), ver);
                }
                // The per-profile record also carries a focus timestamp (host
                // clock, so it's comparable across profiles) — baseline it at
                // connect and refresh it on `focus` pings. Lets the CLI default to
                // the profile the user is actively using instead of the last one
                // to connect (the "wrong profile / logged out" complaint).
                let per = serde_json::json!({
                    "id": id,
                    "email": email,
                    "extensionId": bound_identity.get("extensionId"),
                    "installType": bound_identity.get("installType"),
                    "browser": bound_identity.get("browser"),
                    "focusedAt": now_millis(),
                })
                .to_string();
                let _ = std::fs::write(relay_ext_profile_path_for(id), &per);
                bound_profile_id = Some(id.to_string());
                bound_profile_email = email.map(ToString::to_string);
            }
            // Explicit panel capabilities distinguish new hosts from a legacy
            // relay that answers pings but cannot execute panel operations.
            let cli = cli_report(&cli_on_disk).await;
            let reply = serde_json::json!({"method":"pong","params":{"agentPanel":crate::agent_panel::capabilities(),"cli":cli}});
            let _ = to_ext.send(reply.to_string().into_bytes()).await;
            continue;
        }
        // The extension pings `focus` when a real window of this profile gains
        // focus. Refresh this profile's focus timestamp so the CLI's default
        // profile selection tracks the window the user is actually using.
        if v.get("method").and_then(|m| m.as_str()) == Some("focus") {
            if let Some(id) = &bound_profile_id {
                let per = serde_json::json!({
                    "id": id,
                    "email": bound_profile_email,
                    "extensionId": bound_identity.get("extensionId"),
                    "installType": bound_identity.get("installType"),
                    "browser": bound_identity.get("browser"),
                    "focusedAt": now_millis(),
                })
                .to_string();
                let _ = std::fs::write(relay_ext_profile_path_for(id), &per);
            }
            continue;
        }
        let outs = {
            let mut s = state.lock().await;
            s.handle_ext_message(&v, "")
        };
        for o in outs {
            match o {
                RelayOut::ToClient { to, msg } => {
                    let text = msg.to_string();
                    let cls = clients.lock().await;
                    match to {
                        // Command reply → only the client that issued it.
                        Some(cid) => {
                            if let Some(tx) = cls.get(&cid) {
                                let _ = tx.send(text);
                            }
                        }
                        // CDP event → fan out to every connected client.
                        None => {
                            for tx in cls.values() {
                                let _ = tx.send(text.clone());
                            }
                        }
                    }
                }
                RelayOut::GroupEvent { group, msg } => {
                    // Never hold the state lock while acquiring the client registry.
                    let excluded = state.lock().await.excluded_clients_for_group(&group);
                    let text = msg.to_string();
                    let cls = clients.lock().await;
                    for (cid, tx) in cls.iter() {
                        if !excluded.contains(cid) {
                            let _ = tx.send(text.clone());
                        }
                    }
                }
                RelayOut::ToExt(m) => {
                    let _ = to_ext.send(m.to_string().into_bytes()).await;
                }
            }
        }
    }
    nm_log("[nm-host] stdin EOF — Chrome closed the port");
    // Drop this profile's per-profile sidecars so `browsers` doesn't list a dead
    // endpoint (issue #60).
    if let Some(id) = &bound_profile_id {
        let _ = std::fs::remove_file(relay_url_path_for(id));
        let _ = std::fs::remove_file(relay_ext_profile_path_for(id));
        // The version sidecar belongs to this set too. Leaving it behind is the
        // same shape as the bug this fix is about: a per-profile file added
        // without being added to the group that gets written, read and cleaned
        // together.
        let _ = std::fs::remove_file(relay_ext_version_path_for(id));
    }
    // If other Chrome profiles are still connected, restore the generic files
    // to point to an active profile instead of breaking the relay for remaining profiles.
    let remaining = list_relay_profiles();
    if let Some((rem_id, rem_email, rem_ws)) = remaining.into_iter().next() {
        let _ = write_relay_endpoint(&relay_url_path(), &rem_ws);
        let rec = serde_json::json!({ "id": rem_id, "email": rem_email }).to_string();
        let _ = std::fs::write(relay_ext_profile_path(), &rec);
        if let Some(ver) = read_ext_version_file(relay_ext_version_path_for(&rem_id)) {
            let _ = std::fs::write(relay_ext_version_path(), &ver);
        } else {
            let _ = std::fs::remove_file(relay_ext_version_path());
        }
    } else {
        let _ = std::fs::remove_file(relay_url_path());
        let _ = std::fs::remove_file(relay_ext_version_path());
        let _ = std::fs::remove_file(relay_ext_profile_path());
    }
}

#[allow(clippy::too_many_arguments)]
// The handshake-callback Result type is dictated by tokio-tungstenite's
// accept_hdr_async contract; its Err variant (an http Response) can't be shrunk.
#[allow(clippy::result_large_err)]
async fn handle_cdp_client(
    stream: tokio::net::TcpStream,
    guid: String,
    state: std::sync::Arc<tokio::sync::Mutex<crate::native::relay::RelayState>>,
    client_id: u64,
    mut from_relay: tokio::sync::mpsc::UnboundedReceiver<String>,
    to_ext: tokio::sync::mpsc::Sender<Vec<u8>>,
    clients: std::sync::Arc<
        tokio::sync::Mutex<
            std::collections::HashMap<u64, tokio::sync::mpsc::UnboundedSender<String>>,
        >,
    >,
) {
    use crate::native::relay::ClientRoute;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let want_path = format!("/{guid}");
    let mut diagnostic = false;
    let cb = |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
              mut resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
        if req.uri().path() == want_path {
            diagnostic = req
                .headers()
                .get("x-chrome-use-diagnostic")
                .is_some_and(|v| v == "1");
            // Echo only when this host actually suppresses attachAll.
            if diagnostic {
                resp.headers_mut()
                    .insert("x-chrome-use-diagnostic", "1".parse().unwrap());
            }
            resp.headers_mut().insert(
                "x-chrome-use-host-version",
                env!("CARGO_PKG_VERSION").parse().unwrap(),
            );
            Ok(resp)
        } else {
            let mut reject = tokio_tungstenite::tungstenite::handshake::server::ErrorResponse::new(
                Some("forbidden".to_string()),
            );
            *reject.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::FORBIDDEN;
            Err(reject)
        }
    };
    let ws = match tokio_tungstenite::accept_hdr_async(stream, cb).await {
        Ok(ws) => ws,
        Err(_) => return,
    };
    nm_log("[nm-host] cdp client connected");
    // Ask the extension to (re)attach + announce every tab so this client
    // discovers the user's existing tabs instead of racing an empty list.
    if !diagnostic {
        let _ = to_ext.send(br#"{"method":"attachAll"}"#.to_vec()).await;
    }
    let (mut tx, mut rx) = ws.split();
    loop {
        tokio::select! {
            relayed = from_relay.recv() => match relayed {
                Some(text) => { if tx.send(Message::Text(text)).await.is_err() { break } }
                None => break,
            },
            incoming = rx.next() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    let v: serde_json::Value = match serde_json::from_str(&text) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    let route = { state.lock().await.route_client_command(client_id, &v) };
                    match route {
                        ClientRoute::Local(reply) => {
                            if tx.send(Message::Text(reply.to_string())).await.is_err() { break }
                        }
                        ClientRoute::Forward(env) => {
                            let _ = to_ext.send(env.to_string().into_bytes()).await;
                        }
                    }
                }
                Some(Ok(Message::Close(_))) | None => break,
                _ => {}
            },
        }
    }
    // Unregister and forget this client's in-flight commands.
    clients.lock().await.remove(&client_id);
    state.lock().await.drop_client(client_id);
    nm_log("[nm-host] cdp client disconnected");
}

/// Panel operations the native host runs at once. The panel bridge keeps at
/// most 16 requests pending (`agent-panel-bridge.js` `maxPending`), so a
/// first open that reads the list, the journal and artifact chunks together
/// fits; further work waits for a slot instead of failing.
const PANEL_JOBS: usize = 16;
/// How long a panel operation may wait for a slot before it is refused.
const PANEL_QUEUE_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

/// Run one blocking panel operation under the host's job limit, waiting up
/// to `wait` for a slot.
async fn run_panel_job<F>(
    jobs: std::sync::Arc<tokio::sync::Semaphore>,
    wait: std::time::Duration,
    job: F,
) -> Result<serde_json::Value, String>
where
    F: FnOnce() -> Result<serde_json::Value, String> + Send + 'static,
{
    let permit = match tokio::time::timeout(wait, jobs.acquire_owned()).await {
        Ok(Ok(permit)) => permit,
        _ => return Err("Too many native agent panel requests".into()),
    };
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        job()
    })
    .await
    .unwrap_or_else(|_| Err("Agent panel service failed".into()))
}
#[cfg(test)]
mod tests {
    #[cfg(unix)]
    fn path_with_executables(names_per_dir: &[&[&str]]) -> (tempfile::TempDir, std::ffi::OsString) {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let mut dirs = Vec::new();
        for (i, names) in names_per_dir.iter().enumerate() {
            let dir = temp.path().join(format!("bin{i}"));
            std::fs::create_dir_all(&dir).unwrap();
            for name in *names {
                let file = dir.join(name);
                std::fs::write(&file, "#!/bin/sh\n").unwrap();
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            dirs.push(dir);
        }
        let path = std::env::join_paths(dirs).unwrap();
        (temp, path)
    }

    #[cfg(unix)]
    #[test]
    fn linux_browser_launcher_when_only_alternate_name_is_on_path_picks_it() {
        let (_temp, path) = path_with_executables(&[&["unrelated"], &["google-chrome-stable"]]);
        assert_eq!(
            super::linux_browser_launcher_on("google-chrome", Some(&path)),
            Some("google-chrome-stable")
        );
        let (_temp, path) = path_with_executables(&[&["chromium-browser"]]);
        assert_eq!(
            super::linux_browser_launcher_on("chromium", Some(&path)),
            Some("chromium-browser")
        );
    }

    #[cfg(unix)]
    #[test]
    fn linux_browser_launcher_when_usual_name_is_on_path_prefers_it() {
        let (_temp, path) = path_with_executables(&[
            &["google-chrome-stable", "chromium-browser"],
            &["google-chrome", "chromium"],
        ]);
        assert_eq!(
            super::linux_browser_launcher_on("google-chrome", Some(&path)),
            Some("google-chrome")
        );
        assert_eq!(
            super::linux_browser_launcher_on("chromium", Some(&path)),
            Some("chromium")
        );
    }

    #[cfg(unix)]
    #[test]
    fn linux_browser_launcher_when_no_name_is_runnable_keeps_usual_name() {
        let (temp, path) = path_with_executables(&[&[]]);
        std::fs::write(temp.path().join("bin0").join("google-chrome-stable"), "").unwrap();
        assert_eq!(
            super::linux_browser_launcher_on("google-chrome", Some(&path)),
            Some("google-chrome")
        );
        assert_eq!(
            super::linux_browser_launcher_on("chromium", Some(std::ffi::OsStr::new(""))),
            Some("chromium")
        );
    }

    #[cfg(unix)]
    #[test]
    fn linux_browser_launcher_when_path_is_unset_keeps_usual_name_without_searching_cwd() {
        assert!(super::linux_launcher_search_dirs(None).is_empty());
        assert_eq!(
            super::linux_browser_launcher_on("google-chrome", None),
            Some("google-chrome")
        );
        assert_eq!(
            super::linux_browser_launcher_on("chromium", None),
            Some("chromium")
        );
        assert_eq!(
            super::linux_browser_launcher_on("microsoft-edge", None),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn linux_browser_launcher_ignores_empty_path_segments() {
        assert!(super::linux_launcher_search_dirs(Some(std::ffi::OsStr::new(""))).is_empty());
        assert!(super::linux_launcher_search_dirs(Some(std::ffi::OsStr::new("::"))).is_empty());
        assert_eq!(
            super::linux_launcher_search_dirs(Some(std::ffi::OsStr::new(":/bin::/usr/bin:"))),
            vec![
                std::path::PathBuf::from("/bin"),
                std::path::PathBuf::from("/usr/bin")
            ]
        );
        let (_temp, dir_path) = path_with_executables(&[&["google-chrome-stable"]]);
        let mut with_empty = std::ffi::OsString::from("::");
        with_empty.push(&dir_path);
        with_empty.push(":");
        assert_eq!(
            super::linux_browser_launcher_on("google-chrome", Some(&with_empty)),
            Some("google-chrome-stable")
        );
    }

    #[cfg(unix)]
    #[test]
    fn linux_browser_launcher_when_root_is_unknown_returns_none() {
        let (_temp, path) = path_with_executables(&[&["microsoft-edge", "google-chrome"]]);
        assert_eq!(
            super::linux_browser_launcher_on("microsoft-edge", Some(&path)),
            None
        );
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn custom_data_dirs_only_accept_browser_main_processes() {
        let lines = r#"501 /Applications/Google Chrome.app/Contents/MacOS/Google Chrome --user-data-dir="/tmp/Chrome Data" --remote-debugging-port=9471
501 /Applications/Google Chrome Beta.app/Contents/MacOS/Google Chrome Beta --user-data-dir='/tmp/Beta Data'
501 /Applications/Google Chrome Dev.app/Contents/MacOS/Google Chrome Dev --user-data-dir=/tmp/dev
501 /Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary --user-data-dir=/tmp/canary
501 /usr/bin/chromium --user-data-dir=/tmp/Chrome Data
501 /usr/bin/google-chrome --user-data-dir=/tmp/renderer --type=renderer
501 /Applications/Google Chrome.app/Contents/Frameworks/Google Chrome Helper --user-data-dir=/tmp/helper
501 /usr/bin/python --user-data-dir=/tmp/not-chrome
501 /usr/bin/echo /usr/bin/google-chrome --user-data-dir=/tmp/echo
501 /usr/bin/google-chrome --remote-debugging-port=9471
501 /usr/bin/google-chrome --user-data-dir /tmp/separate-form
501 /usr/bin/microsoft-edge --user-data-dir=~/Edge Data
501 /usr/bin/brave-browser --user-data-dir=/tmp/Brave Data
501 /usr/bin/chromium --user-data-dir=$UNKNOWN/profile
501 /usr/bin/chromium --user-data-dir=~other/profile
501 /usr/bin/chromium --user-data-dir=relative/profile
501 /usr/bin/chromium --user-data-dir=

502 /usr/bin/chromium --user-data-dir=/tmp/other-user
invalid /usr/bin/chromium --user-data-dir=/tmp/invalid-uid
"#;
        assert_eq!(
            super::custom_user_data_dirs(lines, 501, Some(std::path::Path::new("/home/test"))),
            [
                "/tmp/Chrome Data",
                "/tmp/Beta Data",
                "/tmp/dev",
                "/tmp/canary",
                "/home/test/Edge Data",
                "/tmp/Brave Data"
            ]
            .iter()
            .map(|path| std::path::PathBuf::from(*path))
            .collect::<Vec<_>>()
        );
        assert!(super::custom_user_data_dirs(
            "501 /usr/bin/chromium --user-data-dir=~/profile",
            501,
            None
        )
        .is_empty());
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn native_host_manifests_are_written_and_read_back_in_supplied_dirs() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let ab_dir = root.join("host");
        let data_dir = root.join("Chrome Data");
        std::fs::create_dir_all(&ab_dir).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();
        let args = vec![
            "--user-data-dir".to_string(),
            data_dir.display().to_string(),
            format!("--user-data-dir={}", data_dir.display()),
        ];
        assert_eq!(
            super::explicit_user_data_dirs(&args, None).unwrap(),
            vec![std::fs::canonicalize(&data_dir).unwrap()]
        );
        let manifest_dir = data_dir.join("NativeMessagingHosts");
        let exe = root.join("chrome-use");
        let paths = super::install_native_host_unix(
            &ab_dir,
            &exe,
            std::slice::from_ref(&manifest_dir),
            &[],
            std::slice::from_ref(&data_dir),
            &root,
            None,
        )
        .unwrap();
        assert_eq!(paths.len(), super::HOST_NAMES.len());
        assert_eq!(
            super::read_custom_host_dirs(&ab_dir.join("custom-host-dirs.json")).unwrap(),
            vec![data_dir.clone()]
        );
        let launcher = ab_dir.join("nm-host.sh");
        for host in super::HOST_NAMES {
            let path = manifest_dir.join(format!("{host}.json"));
            let manifest: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(manifest["name"].as_str(), Some(*host));
            assert_eq!(manifest["path"].as_str(), launcher.to_str());
            assert_eq!(manifest["type"], "stdio");
            assert_eq!(
                manifest["allowed_origins"],
                serde_json::json!([
                    format!("chrome-extension://{}/", super::EXTENSION_ID),
                    format!("chrome-extension://{}/", super::STORE_EXTENSION_ID),
                ])
            );
            super::verify_host_manifest(&path, host, &launcher).unwrap();
            let mut wrong = manifest.clone();
            wrong["name"] = serde_json::json!("wrong.host");
            std::fs::write(&path, serde_json::to_vec(&wrong).unwrap()).unwrap();
            assert!(super::verify_host_manifest(&path, host, &launcher).is_err());
            wrong = manifest;
            wrong["path"] = serde_json::json!("/wrong/launcher");
            std::fs::write(&path, serde_json::to_vec(&wrong).unwrap()).unwrap();
            assert!(super::verify_host_manifest(&path, host, &launcher).is_err());
            std::fs::write(&path, "not JSON").unwrap();
            assert!(super::verify_host_manifest(&path, host, &launcher).is_err());
            std::fs::remove_file(&path).unwrap();
            assert!(super::verify_host_manifest(&path, host, &launcher).is_err());
        }
        std::fs::remove_dir_all(&data_dir).unwrap();
        assert!(super::install_native_host_unix(
            &ab_dir,
            &exe,
            &[manifest_dir],
            &[],
            &[],
            &root,
            None
        )
        .is_err());
    }

    #[cfg(unix)]
    #[test]
    fn native_host_launcher_keeps_install_environment_and_literal_paths() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let home = root.join(r#"install home '$HOME' `touch injected` $(touch injected)"#);
        let ab_dir = home.join(".chrome-use");
        let profile = root.join("Chrome Data");
        std::fs::create_dir_all(&profile).unwrap();
        let exe = root.join(r#"tool "$HOME" ' `touch injected` $(touch injected) \"#);
        std::fs::write(
            &exe,
            r#"#!/bin/sh
printf '%s\000' "$HOME" "${CHROME_USE_RELAY_DIR-__unset__}" "$@"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
        let relay = root.join(r#"private relay "$HOME" `touch injected` $(touch injected)"#);
        for registry in [Some(relay.as_path()), None] {
            super::install_native_host_unix(
                &ab_dir,
                &exe,
                &[profile.join("NativeMessagingHosts")],
                &[],
                &[],
                &home,
                registry,
            )
            .unwrap();
            let launcher = ab_dir.join("nm-host.sh");
            assert_eq!(
                super::parse_launcher_target(&std::fs::read_to_string(&launcher).unwrap())
                    .as_deref(),
                exe.to_str()
            );
            let output = std::process::Command::new(&launcher)
                .env("HOME", root.join("wrong inherited home"))
                .env("CHROME_USE_RELAY_DIR", root.join("wrong inherited relay"))
                .current_dir(root)
                .args([
                    "chrome-extension://fixture/",
                    "argument with $money",
                    "quoted'argument",
                ])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8(output.stdout).unwrap();
            let values: Vec<_> = stdout.split('\0').collect();
            assert_eq!(
                values,
                [
                    home.to_str().unwrap(),
                    registry.and_then(Path::to_str).unwrap_or("__unset__"),
                    "__nm-host",
                    "chrome-extension://fixture/",
                    "argument with $money",
                    "quoted'argument",
                    ""
                ]
            );
            assert!(!root.join("injected").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn native_host_launcher_refuses_ambiguous_paths_before_writing() {
        let root = tempfile::tempdir().unwrap();
        let exe = root.path().join("tool");
        let profile = root.path().join("profile");
        std::fs::create_dir(&profile).unwrap();
        for (home, relay) in [
            (PathBuf::from("relative-home"), None),
            (root.path().join("line\nbreak"), None),
            (
                root.path().join("home"),
                Some(PathBuf::from("relative-relay")),
            ),
        ] {
            let ab_dir = root.path().join("must-not-write");
            assert!(super::install_native_host_unix(
                &ab_dir,
                &exe,
                &[profile.join("NativeMessagingHosts")],
                &[],
                &[],
                &home,
                relay.as_deref()
            )
            .is_err());
            assert!(!ab_dir.exists());
            assert!(!profile.join("NativeMessagingHosts").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn discovered_host_failures_are_optional_but_explicit_failures_are_errors() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let ab_dir = temp.path().join("host");
        let default_dir = temp.path().join("NativeMessagingHosts");
        let blocked = temp.path().join("blocked");
        std::fs::create_dir(&ab_dir).unwrap();
        std::fs::create_dir(&blocked).unwrap();
        let exe = temp.path().join("chrome-use");
        let blocked_hosts = blocked.join("NativeMessagingHosts");
        // A file at the host-directory path fails even when the test runs as root.
        std::fs::write(&blocked_hosts, "blocked").unwrap();
        let check = || {
            let written = super::install_native_host_unix(
                &ab_dir,
                &exe,
                std::slice::from_ref(&default_dir),
                std::slice::from_ref(&blocked_hosts),
                std::slice::from_ref(&blocked),
                temp.path(),
                None,
            )
            .unwrap();
            assert_eq!(written.len(), super::HOST_NAMES.len());
            assert!(written
                .iter()
                .all(|path| path.starts_with(default_dir.to_str().unwrap())));
            assert!(!ab_dir.join("custom-host-dirs.json").exists());
            assert!(super::install_native_host_unix(
                &ab_dir,
                &exe,
                std::slice::from_ref(&blocked_hosts),
                &[],
                std::slice::from_ref(&blocked),
                temp.path(),
                None,
            )
            .is_err());
        };
        check();
        std::fs::remove_file(&blocked_hosts).unwrap();
        if unsafe { libc::getuid() } != 0 {
            std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o555)).unwrap();
            check();
            std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn custom_host_records_deduplicate_and_uninstall_without_running_browsers() {
        let temp = tempfile::tempdir().unwrap();
        let record = temp.path().join("custom-host-dirs.json");
        let root = temp.path().join("custom");
        let absent = temp.path().join("gone");
        let default_dir = temp.path().join("default/NativeMessagingHosts");
        let custom_dir = root.join("NativeMessagingHosts");
        for dir in [&default_dir, &custom_dir] {
            std::fs::create_dir_all(dir).unwrap();
            for host in super::HOST_NAMES {
                std::fs::write(dir.join(format!("{host}.json")), "{}").unwrap();
            }
            std::fs::write(dir.join("unrelated.json"), "{}").unwrap();
        }
        for dir in [&root, &root, &absent] {
            super::record_custom_host_dir(&record, dir).unwrap();
        }
        let roots = super::read_custom_host_dirs(&record).unwrap();
        assert_eq!(roots.len(), 2);
        assert!(roots.contains(&root));
        assert!(roots.contains(&absent));
        let dirs =
            super::host_dirs_with_record(vec![default_dir.clone(), custom_dir.clone()], &record);
        assert_eq!(dirs.len(), 3);
        assert!(dirs.contains(&custom_dir));
        assert_eq!(
            super::remove_host_manifests_in_dirs(vec![default_dir.clone()], &record),
            2 * super::HOST_NAMES.len()
        );
        assert!(!record.exists());
        for dir in [&default_dir, &custom_dir] {
            assert!(dir.join("unrelated.json").exists());
            for host in super::HOST_NAMES {
                assert!(!dir.join(format!("{host}.json")).exists());
            }
        }
        assert_eq!(
            super::remove_host_manifests_in_dirs(vec![default_dir], &record),
            0
        );
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn incomplete_uninstall_preserves_custom_host_records() {
        let temp = tempfile::tempdir().unwrap();
        let record = temp.path().join("custom-host-dirs.json");
        let root = temp.path().join("custom");
        let hosts = root.join("NativeMessagingHosts");
        std::fs::create_dir_all(&hosts).unwrap();
        // remove_file must fail on a directory; no permissions or real HOME needed.
        std::fs::create_dir(hosts.join(format!("{}.json", super::HOST_NAMES[0]))).unwrap();
        super::record_custom_host_dir(&record, &root).unwrap();
        assert_eq!(super::remove_host_manifests_in_dirs(vec![], &record), 0);
        assert!(record.exists());
        std::fs::write(&record, "invalid json").unwrap();
        assert!(super::record_custom_host_dir(&record, &root).is_err());
        assert_eq!(super::remove_host_manifests_in_dirs(vec![], &record), 0);
        assert!(record.exists());
    }

    #[test]
    fn explicit_user_data_dir_errors_are_reported_without_process_discovery() {
        #[cfg(not(target_os = "windows"))]
        {
            for args in [
                vec!["--user-data-dir"],
                vec!["--user-data-dir="],
                vec!["--user-data-dir", "--no-open"],
                vec!["--user-data-dir=/nonexistent/chrome-use-test/profile"],
            ] {
                let args = args.into_iter().map(String::from).collect::<Vec<_>>();
                assert!(super::explicit_user_data_dirs(&args, None).is_err());
            }
        }
        #[cfg(target_os = "windows")]
        {
            for arg in ["--user-data-dir", "--user-data-dir=C:\\Chrome"] {
                let error = super::install_user_data_dirs(&[arg.into()]).unwrap_err();
                assert!(error.contains("only on macOS/Linux"));
            }
        }
    }

    #[test]
    fn relay_recovery_stops_only_idle_hosts_of_this_install() {
        let exe = "/Users/u/.local/share/chrome-use/ChromeUse.app/Contents/MacOS/chrome-use";
        let link = "/Users/u/.local/bin/chrome-use";
        let hosts = vec![
            (10, format!("{exe} __nm-host chrome-extension://x/")),
            (11, format!("{exe} __nm-host chrome-extension://x/")),
            (
                12,
                "/tmp/rig/ChromeUse.app/Contents/MacOS/chrome-use __nm-host chrome-extension://x/"
                    .to_string(),
            ),
            (13, format!("{exe} mobile serve")),
            (14, format!("{link} __nm-host chrome-extension://x/")),
            (15, format!("{exe}-old __nm-host chrome-extension://x/")),
        ];
        let serving: std::collections::HashSet<u32> = [11].into_iter().collect();
        let canonical = |p: &str| (p == link).then(|| exe.to_string());
        assert_eq!(
            super::hosts_to_reap(&hosts, &serving, exe, canonical),
            vec![10, 14]
        );
        assert_eq!(
            super::ws_port("ws://127.0.0.1:53211/devtools/browser/abc"),
            Some(53211)
        );
        assert_eq!(super::ws_port("ws://[::1]:9/x"), Some(9));
        assert_eq!(super::ws_port("http://x"), None);
    }

    #[test]
    fn chrome_is_started_only_when_it_provably_is_not_running() {
        use super::{classify_chrome_process as classify, should_launch_chrome, ChromeProcess};
        assert_eq!(classify(Some(true), None), ChromeProcess::Running);
        assert_eq!(classify(Some(false), Some(true)), ChromeProcess::NotRunning);
        // A sandbox shows only its own processes: not seeing Chrome means nothing.
        assert_eq!(classify(Some(false), Some(false)), ChromeProcess::Unknown);
        assert_eq!(classify(None, Some(true)), ChromeProcess::Unknown);
        assert_eq!(classify(Some(false), None), ChromeProcess::Unknown);
        assert!(should_launch_chrome(false, ChromeProcess::NotRunning));
        // A connected extension is proof Chrome runs.
        assert!(!should_launch_chrome(true, ChromeProcess::NotRunning));
        assert!(!should_launch_chrome(false, ChromeProcess::Unknown));
        assert!(!should_launch_chrome(false, ChromeProcess::Running));
    }

    #[test]
    fn automation_chromes_on_their_own_data_dir_are_not_the_users_chrome() {
        use super::is_side_instance;
        let fixture = tempfile::tempdir().unwrap();
        let own = fixture.path().join("user Chrome");
        let other = fixture.path().join("other Chrome");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let roots = vec![own.clone()];
        let own = own.to_string_lossy().replace('\\', "/");
        let other = other.to_string_lossy().replace('\\', "/");
        let app = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
        // A scraper's Chrome kept running for days beside the real one.
        assert!(is_side_instance(
            &format!(
                "{app} --no-startup-window --remote-debugging-address=127.0.0.1 \
                 --remote-debugging-port=9341 --user-data-dir=\"{other}\""
            ),
            &roots
        ));
        assert!(is_side_instance(
            &format!("{app} --headless=new --user-data-dir=\"{other}\" --disable-gpu"),
            &roots
        ));
        // The user's own Chrome, however it was started.
        assert!(!is_side_instance(
            &format!("{app} --profile-directory=Default chrome://extensions"),
            &roots
        ));
        assert!(!is_side_instance(
            &format!(
                "{app} --remote-debugging-port=9222 \
                 --user-data-dir=\"{own}/\""
            ),
            &roots
        ));
        assert!(!is_side_instance(
            &format!("{app} --user-data-dir=/Users/u/Chrome Work"),
            &roots
        ));
        assert!(!is_side_instance(
            &format!("{app} --remote-debugging-port=9222"),
            &roots
        ));
    }

    #[test]
    fn recovery_hardening_ambiguous_data_dirs_never_hide_a_user_browser() {
        let root = "/Users/u/Library/Application Support/Google/Chrome";
        let roots = vec![PathBuf::from(root)];
        for args in [
            format!("--user-data-dir={root} https://example.invalid"),
            format!("--user-data-dir=\"{root}\" https://example.invalid"),
            format!("--user-data-dir='{root}/' --disable-gpu"),
            "--user-data-dir=/tmp/scratch dir/prof --disable-gpu".into(),
            "--user-data-dir=/tmp/profile https://example.invalid".into(),
            "--user-data-dir=\"/tmp/unclosed".into(),
            "--user-data-dir=\"/tmp/profile\"suffix".into(),
            "--user-data-dir=/tmp/one --user-data-dir=/tmp/two".into(),
            "https://example.invalid/--user-data-dir=/tmp/profile".into(),
        ] {
            assert!(
                !super::is_side_instance(
                    &format!("Chrome --remote-debugging-port=9222 {args}"),
                    &roots
                ),
                "{args}"
            );
        }
    }

    #[test]
    fn recovery_hardening_directory_identity_not_lexical_aliases() {
        let fixture = tempfile::tempdir().unwrap();
        let own = fixture.path().join("user");
        let other = fixture.path().join("other");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let roots = vec![own.clone()];
        let command = |path: &str| format!("Chrome --headless --user-data-dir=\"{path}\"");
        let own_arg = own.to_string_lossy().replace('\\', "/");
        let other_arg = other.to_string_lossy().replace('\\', "/");
        assert!(!super::is_side_instance(&command("."), &roots));
        assert!(!super::is_side_instance(&command("../user"), &roots));
        assert!(!super::is_side_instance(
            &command(&format!("{own_arg}/.")),
            &roots
        ));
        assert!(!super::is_side_instance(
            &command(&format!("{other_arg}/../user")),
            &roots
        ));
        assert!(super::is_side_instance(&command(&other_arg), &roots));
        assert!(!super::is_side_instance(
            &command(&format!("{other_arg}/missing")),
            &roots
        ));
        #[cfg(unix)]
        {
            let alias = fixture.path().join("alias");
            std::os::unix::fs::symlink(&own, &alias).unwrap();
            assert!(!super::is_side_instance(
                &command(alias.to_str().unwrap()),
                &roots
            ));
        }
    }

    #[test]
    fn lsappinfo_values_are_read_from_their_quoted_form() {
        use super::{is_chrome_bundle, lsappinfo_value};
        assert_eq!(
            lsappinfo_value("\"CFBundleIdentifier\"=\"com.netease.uuremote\"\n"),
            Some("com.netease.uuremote".to_string())
        );
        assert_eq!(lsappinfo_value("\"CFBundleIdentifier\"=NULL"), None);
        assert_eq!(lsappinfo_value(""), None);
        assert!(is_chrome_bundle("com.google.Chrome"));
        assert!(is_chrome_bundle("com.google.Chrome.canary"));
        assert!(!is_chrome_bundle("com.apple.Terminal"));
    }

    #[test]
    fn a_profile_has_a_window_only_while_local_state_lists_it_active() {
        use super::profile_listed_active as listed;
        let state = |list: serde_json::Value| serde_json::json!({ "profile": { "last_active_profiles": list } });
        assert_eq!(
            listed(&state(serde_json::json!([])), "Default"),
            Some(false)
        );
        assert_eq!(
            listed(&state(serde_json::json!(["Profile 1"])), "Default"),
            Some(false)
        );
        assert_eq!(
            listed(
                &state(serde_json::json!(["Default", "Profile 1"])),
                "Default"
            ),
            Some(true)
        );
        assert_eq!(
            listed(&serde_json::json!({ "profile": {} }), "Default"),
            None
        );
        assert_eq!(
            listed(&state(serde_json::json!("Default")), "Default"),
            None
        );
    }

    #[test]
    fn recovery_hardening_malformed_active_profile_members_are_unknown() {
        for list in [
            serde_json::json!([null]),
            serde_json::json!([123]),
            serde_json::json!([""]),
            serde_json::json!([" "]),
            serde_json::json!(["Other", null]),
            serde_json::json!(["Default", 123]),
            serde_json::json!(["Default", ""]),
        ] {
            let state = serde_json::json!({"profile": {"last_active_profiles": list}});
            assert_eq!(super::profile_listed_active(&state, "Default"), None);
        }
    }

    #[test]
    fn a_closed_relay_profile_is_reported_as_profile_not_open() {
        let profile = super::ChromeProfileInfo {
            root: "/Users/u/Library/Application Support/Google/Chrome".to_string(),
            dir: "Default".to_string(),
            name: Some("Work".to_string()),
            email: Some("u@example.com".to_string()),
            gaia_name: None,
            last_active: None,
            extension: None,
            extension_unknown: false,
        };
        let message = super::closed_relay_profile_message(&profile, true);
        assert!(message.starts_with("profile not open: "));
        assert!(message.contains("Default (u@example.com)"));
        assert_eq!(
            crate::error_envelope::classify_error(&message).code,
            "profile_not_open"
        );
    }

    #[tokio::test]
    async fn panel_jobs_beyond_the_limit_wait_for_a_slot_instead_of_failing() {
        let jobs = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let (release, hold) = std::sync::mpsc::channel::<()>();
        let first = tokio::spawn(run_panel_job(
            jobs.clone(),
            std::time::Duration::from_secs(5),
            move || {
                let _ = hold.recv();
                Ok(serde_json::json!(1))
            },
        ));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let second = tokio::spawn(run_panel_job(
            jobs.clone(),
            std::time::Duration::from_secs(5),
            || Ok(serde_json::json!(2)),
        ));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        release.send(()).unwrap();
        assert_eq!(first.await.unwrap().unwrap(), 1);
        assert_eq!(second.await.unwrap().unwrap(), 2);
        // A slot that never frees in time is refused, not hung.
        let _held = jobs.clone().acquire_owned().await.unwrap();
        let refused = run_panel_job(jobs, std::time::Duration::from_millis(50), || {
            Ok(serde_json::json!(3))
        })
        .await;
        assert_eq!(refused.unwrap_err(), "Too many native agent panel requests");
        assert_eq!(PANEL_JOBS, 16);
    }

    #[test]
    fn live_host_notice_distinguishes_installed_and_running_versions() {
        let mut health = super::RelayHealth {
            transport_responsive: true,
            host_diagnostic: true,
            native_host_version: Some(env!("CARGO_PKG_VERSION").into()),
            ..Default::default()
        };
        assert!(health.host_notice().is_none());
        health.native_host_version = Some("1.5.75".into());
        assert!(health
            .host_notice()
            .unwrap()
            .contains("running native host 1.5.75 differs"));
        health.native_host_version = None;
        assert!(health
            .host_notice()
            .unwrap()
            .contains("could not be verified"));
        health.transport_responsive = false;
        assert!(health.host_notice().is_none());
    }
    use super::*;
    use serde_json::json;
    use std::path::Path;

    #[test]
    fn connection_log_omits_endpoint_credentials() {
        let line = connect_mode_line(
            "s",
            "direct",
            false,
            false,
            "wss://user:secret@host.example:9443/secret?token=secret#secret",
            "t",
            1,
            "",
            None,
            None,
        );
        assert!(line.contains(" ws=wss://host.example:9443 "));
        assert!(!line.contains("secret"));
    }

    #[test]
    fn connect_mode_line_keeps_the_old_prefix_and_names_the_caller() {
        let line = connect_mode_line(
            "default",
            "launched(debug-port)",
            true,
            true,
            "ws://127.0.0.1:1/devtools/browser/x",
            "2026-10-08T03:00:00.000Z",
            42,
            "chrome_use-0123abcd",
            Some("7:claude code"),
            Some(true),
        );
        assert!(line.starts_with(
            "session=default mode=launched(debug-port) relay_up=true CONSENT-MODAL-RISK ws="
        ));
        assert!(line.ends_with(
            " ts=2026-10-08T03:00:00.000Z pid=42 proc=chrome_use-0123abcd headless=true by=7:claude_code\n"
        ));
        let relay = connect_mode_line("s", "relay", true, false, "ws://r", "t", 1, "", None, None);
        assert_eq!(
            relay,
            "session=s mode=relay relay_up=true ws=ws://r ts=t pid=1 proc=?\n"
        );
    }

    #[test]
    fn relay_version_skew_wording_uses_install_metadata() {
        let newer = ext_version_line_for_install("0.5.31", "0.5.30", None, Some("normal"));
        assert!(newer.contains("newer than this CLI expects (0.5.30)"));
        assert!(newer.contains("chrome-use upgrade"));
        assert!(!newer.contains("unpacked"));
        assert!(
            ext_version_line_for_install("0.5.31", "0.5.30", None, Some("development"))
                .contains("unpacked dev build")
        );
        assert!(ext_version_line("0.5.29", "0.5.30", Some("0.5.30")).contains("OUTDATED"));
        assert_eq!(
            ext_version_line("0.5.30", "0.5.30", None),
            "✓ live extension version: 0.5.30"
        );
    }

    /// #524: `status`/`doctor` say when a downloaded update waits and what
    /// holds it back, for 0.5.35 (applies once quiet), 0.5.34 (applies only
    /// with nothing attached) and older extensions (say nothing).
    #[test]
    fn pending_extension_update_is_reported_with_what_blocks_it() {
        let notice =
            |state: serde_json::Value| update_notice(extension_update_from_state(&state).as_ref());
        // Older than 0.5.34: no fields, no notice.
        assert!(extension_update_from_state(&json!({"ownedTabs": [1]})).is_none());
        assert!(notice(json!({"ownedTabs": [1]})).is_none());
        // Nothing pending.
        assert!(notice(json!({"updatePending": false, "updateBlockedBy": 2})).is_none());
        assert!(notice(json!({"update": {"pending": false, "reason": null}})).is_none());

        // 0.5.34 with an attached tab: blocked until released.
        let n = notice(json!({"updatePending": true, "updateBlockedBy": 2})).unwrap();
        assert!(n.blocked);
        assert_eq!(n.message, "extension update downloaded but held back by 2 attached tabs: this extension version applies an update only when no tab is attached");
        assert_eq!(
            n.fix.as_deref(),
            Some("chrome-use close --all   # ends the sessions holding the tabs; or reload the chrome-use extension at chrome://extensions")
        );
        let n = notice(json!({"updatePending": true, "updateBlockedBy": 0})).unwrap();
        assert!(!n.blocked);
        assert!(n.fix.is_none());

        // 0.5.35: waits for quiet, never blocked for good.
        let state = |reason: &str, inflight: u64, attached: u64, applies: serde_json::Value| {
            json!({
                "updatePending": true,
                "updateBlockedBy": attached,
                "update": {
                    "pending": true, "version": "0.5.36", "reason": reason,
                    "commandsInFlight": inflight, "attachedTabs": attached,
                    "idleForMs": 15000, "appliesAfterIdleMs": 60000, "appliesInMs": applies,
                },
            })
        };
        let compact =
            extension_update_from_state(&state("recent_activity", 0, 1, json!(45000))).unwrap();
        assert_eq!(compact["appliesWhen"], "idle");
        assert_eq!(compact["version"], "0.5.36");
        let n = notice(state("recent_activity", 0, 1, json!(45000))).unwrap();
        assert!(!n.blocked);
        assert_eq!(n.message, "extension update 0.5.36 downloaded; applies in about 45s once chrome-use has sent no command for 60s; 1 attached tab is released then and re-attached on the next command");
        assert_eq!(
            n.fix.as_deref(),
            Some("nothing to do, it applies on its own; to apply it now, reload the chrome-use extension at chrome://extensions")
        );
        let n = notice(state("command_in_flight", 2, 3, json!(null))).unwrap();
        assert!(!n.blocked);
        assert_eq!(n.message, "extension update 0.5.36 downloaded; waits for 2 commands in flight, then applies after 60s without commands; 3 attached tabs are released then and re-attached on the next command");
        let n = notice(state("idle", 0, 0, json!(0))).unwrap();
        assert_eq!(
            n.message,
            "extension update 0.5.36 downloaded; applying now"
        );
        // Compact: only the update facts, never the whole state reply.
        let s = serde_json::to_value(RelayHealth {
            extension_update: extension_update_from_state(&state("idle", 0, 0, json!(0))),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(s["extensionUpdate"]["reason"], "idle");
        assert!(s["extensionUpdate"].get("ownedTabs").is_none());
        let s = serde_json::to_value(RelayHealth::default()).unwrap();
        assert!(s.get("extensionUpdate").is_none());

        // The last Web Store check, so a Chrome that never found the update
        // can be told from one where it waits.
        let checked = |check: serde_json::Value| {
            update_check_summary(
                extension_update_from_state(
                    &json!({"update": {"pending": false, "lastCheck": check}}),
                )
                .as_ref(),
            )
        };
        assert_eq!(
            checked(json!({"at": 1, "status": "no_update", "ageMs": 600000})).as_deref(),
            Some("extension update check: last asked Chrome 10 min ago: no update published beyond the installed version")
        );
        assert_eq!(
            checked(json!({"status": "update_available", "version": "0.5.36", "ageMs": 5000}))
                .as_deref(),
            Some("extension update check: last asked Chrome 5s ago: update 0.5.36 available")
        );
        assert_eq!(
            checked(json!({"status": "error", "error": "no update url", "ageMs": 1000})).as_deref(),
            Some("extension update check: last asked Chrome 1s ago: the check failed (no update url)")
        );
        assert!(update_check_summary(
            extension_update_from_state(&json!({"update": {"pending": false, "lastCheck": null}}))
                .as_ref()
        )
        .is_none());
        // With the time the running version arrived.
        let both = extension_update_from_state(&json!({"update": {"pending": false,
            "installed": {"version": "0.5.35", "reason": "update", "previousVersion": "0.5.34",
                          "at": 1, "ageMs": 3 * 3_600_000},
            "lastCheck": {"status": "no_update", "ageMs": 1_200_000}}}));
        assert_eq!(
            update_check_summary(both.as_ref()).as_deref(),
            Some("extension 0.5.35 arrived 3 h ago (updated from 0.5.34); extension update check: last asked Chrome 20 min ago: no update published beyond the installed version")
        );
        let only = extension_update_from_state(&json!({"update": {"pending": false,
            "installed": {"version": "0.5.35", "reason": "install", "ageMs": 3 * 86_400_000}}}));
        assert_eq!(
            update_check_summary(only.as_ref()).as_deref(),
            Some("extension 0.5.35 arrived 3 days ago (installed fresh)")
        );
        assert!(update_check_summary(
            extension_update_from_state(&json!({"updatePending": false})).as_ref()
        )
        .is_none());
    }

    #[test]
    fn debugger_summary_covers_passive_states_and_json_is_compact() {
        assert_eq!(
            debugger_summary(None),
            "debugger: no health data (extension predates health reporting)"
        );
        assert_eq!(
            debugger_summary(Some(
                &json!({"workerAgeMs":30000,"answered":0,"timedOut":0})
            )),
            "debugger: not exercised since the extension worker started 30s ago"
        );
        assert_eq!(
            debugger_summary(Some(
                &json!({"workerAgeMs":900000,"answered":3,"timedOut":0})
            )),
            "debugger: 3 commands answered, none timed out in the last 10 min"
        );
        assert_eq!(debugger_summary(Some(&json!({"workerAgeMs":60000,"answered":3,"timedOut":2,"lastTimeout":{"method":"Page.enable","ageMs":1200}}))), "debugger: 2 of 5 commands timed out since the extension worker started 60s ago (last: Page.enable, 1.2s ago); if commands keep failing, reload the chrome-use extension at chrome://extensions or restart Chrome");
        assert_eq!(
            RelayHealth::default().debugger,
            "debugger: unknown (relay transport did not answer)"
        );
        for (age, period) in [
            (0, "since the extension worker started 0s ago"),
            (45_999, "since the extension worker started 45s ago"),
            (119_999, "since the extension worker started 119s ago"),
            (120_000, "since the extension worker started 2 min ago"),
            (180_999, "since the extension worker started 3 min ago"),
            (599_999, "since the extension worker started 9 min ago"),
            (600_000, "in the last 10 min"),
            (900_000, "in the last 10 min"),
        ] {
            for (answered, timed_out, prefix) in [
                (0, 0, "debugger: not exercised"),
                (3, 0, "debugger: 3 commands answered, none timed out"),
                (3, 2, "debugger: 2 of 5 commands timed out"),
            ] {
                let summary = debugger_summary(Some(
                    &json!({"workerAgeMs":age,"windowMs":600000,"answered":answered,"timedOut":timed_out}),
                ));
                let expected = format!("{prefix} {period}");
                if timed_out > 0 {
                    assert!(
                        summary.starts_with(&format!("{expected} (last:")),
                        "{summary}"
                    );
                } else {
                    assert_eq!(summary, expected);
                }
            }
        }
        let serialized = serde_json::to_value(RelayHealth::default()).unwrap();
        assert_eq!(serialized.as_object().unwrap().len(), 5);
        assert_eq!(serialized["nativeHostVersion"], json!(null));
        assert!(serialized.get("state").is_none());
        assert_eq!(serialized["extensionHealth"], json!(null));
        assert_eq!(serialized["hostDiagnostic"], false);
    }

    #[test]
    fn duplicate_extensions_require_live_identities_and_distinct_extension_ids() {
        let a = json!({"id":"profile-a","email":"Person@example.test", "browser":"chrome", "extensionId":"store-id", "installType":"normal"});
        let b = json!({"id":"profile-b","email":"person@example.test", "browser":"chrome", "extensionId":"dev-id", "installType":"development"});
        let live = live_profile_identities([
            (Some(a.clone()), true),
            (Some(b.clone()), true),
            (None, true),
        ]);
        let warnings = duplicate_extension_warnings(&live);
        assert_eq!(warnings, vec!["possible duplicate chrome-use extensions: profiles profile-b (development, extension dev-id) and profile-a (normal, extension store-id) report the same account person@example.test in chrome; if both are installed in the same Chrome profile, disable one at chrome://extensions"]);
        assert!(duplicate_extension_warnings(&live_profile_identities([
            (Some(a.clone()), true),
            (Some(b.clone()), false)
        ]))
        .is_empty());
        let mut same_id = b.clone();
        same_id["extensionId"] = a["extensionId"].clone();
        assert!(duplicate_extension_warnings(&[a.clone(), same_id]).is_empty());
        for key in ["email", "browser", "extensionId", "id"] {
            for empty in [json!(null), json!(""), json!("  ")] {
                let mut invalid = b.clone();
                invalid[key] = empty;
                assert!(duplicate_extension_warnings(&[a.clone(), invalid]).is_empty());
            }
        }
        for (key, other) in [("email", "other@example.test"), ("browser", "edge")] {
            let mut different = b.clone();
            different[key] = json!(other);
            assert!(duplicate_extension_warnings(&[a.clone(), different]).is_empty());
        }
    }

    #[tokio::test]
    async fn relay_health_delayed_state_and_fallback_share_one_connection() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        for fallback in [false, true] {
            for diagnostic_host in [false, true] {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let url = format!("ws://{}", listener.local_addr().unwrap());
                let server = tokio::spawn(async move {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut ws = tokio_tungstenite::accept_hdr_async(stream,
                        |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                         mut resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                            assert_eq!(req.headers()["x-chrome-use-diagnostic"], "1");
                            if diagnostic_host {
                                resp.headers_mut().insert("x-chrome-use-diagnostic", "1".parse().unwrap());
                                resp.headers_mut().insert("x-chrome-use-host-version", env!("CARGO_PKG_VERSION").parse().unwrap());
                            }
                            Ok(resp)
                        }).await.unwrap();
                    let cmd: serde_json::Value =
                        serde_json::from_str(ws.next().await.unwrap().unwrap().to_text().unwrap())
                            .unwrap();
                    assert_eq!(cmd, json!({"id":1,"method":"ABExt.state","params":{}}));
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    ws.send(Message::Text(
                        json!({"method":"Target.targetCreated"}).to_string(),
                    ))
                    .await
                    .unwrap();
                    let reply = if fallback {
                        json!({"id":1,"error":{"message":"unsupported"}})
                    } else {
                        json!({"id":1,"result":{"ownedTabs":[99],"relayHealth":{"answered":2,"timedOut":0,"workerAgeMs":60000}}})
                    };
                    ws.send(Message::Text(reply.to_string())).await.unwrap();
                    if fallback {
                        let cmd: serde_json::Value = serde_json::from_str(
                            ws.next().await.unwrap().unwrap().to_text().unwrap(),
                        )
                        .unwrap();
                        assert_eq!(cmd, json!({"id":2,"method":"ABExt.inspectTab","params":{}}));
                        ws.send(Message::Text(json!({"id":2,"error":{"message":"inspectTab: no tab matches the requested session or target"}}).to_string())).await.unwrap();
                    }
                    if let Some(Ok(Message::Text(extra))) = ws.next().await {
                        panic!("unexpected command {extra}")
                    }
                    assert!(tokio::time::timeout(
                        std::time::Duration::from_millis(20),
                        listener.accept()
                    )
                    .await
                    .is_err());
                });
                let health = probe_relay_health(&url, std::time::Duration::from_secs(1)).await;
                assert!(health.transport_responsive);
                assert_eq!(health.host_diagnostic, diagnostic_host);
                assert_eq!(
                    health.native_host_version.as_deref(),
                    diagnostic_host.then_some(env!("CARGO_PKG_VERSION"))
                );
                assert_eq!(health.host_notice().is_some(), !diagnostic_host);
                assert_eq!(health.extension_health.is_none(), fallback);
                // An extension that predates update reporting says nothing.
                assert!(health.extension_update.is_none());
                assert!(health.update_notice().is_none());
                if fallback {
                    assert_eq!(health.debugger, debugger_summary(None));
                }
                server.await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn relay_health_budget_and_exact_fallback_validation() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        for mode in ["silent", "success", "wrong_error"] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                let _ = ws.next().await;
                if mode != "silent" {
                    ws.send(Message::Text(json!({"id":1,"error":{}}).to_string()))
                        .await
                        .unwrap();
                    let _ = ws.next().await;
                    let reply = if mode == "success" {
                        json!({"id":2,"result":{}})
                    } else {
                        json!({"id":2,"error":{"message":"extension disconnected"}})
                    };
                    ws.send(Message::Text(reply.to_string())).await.unwrap();
                }
                let _ = ws.next().await;
            });
            let health = probe_relay_health(&url, std::time::Duration::from_millis(100)).await;
            assert!(!health.transport_responsive);
            assert_eq!(health.debugger, RelayHealth::default().debugger);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn diagnostic_host_handler_echoes_header_and_suppresses_attach_all() {
        use std::sync::Arc;
        use tokio::sync::{mpsc, Mutex};
        for diagnostic in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("ws://{}/test", listener.local_addr().unwrap());
            let (to_ext, mut extension) = mpsc::channel(8);
            let (relay_tx, relay_rx) = mpsc::unbounded_channel();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                handle_cdp_client(
                    stream,
                    "test".into(),
                    Arc::new(Mutex::new(crate::native::relay::RelayState::new())),
                    1,
                    relay_rx,
                    to_ext,
                    Arc::new(Mutex::new(std::collections::HashMap::new())),
                )
                .await;
            });
            let (mut ws, response) = if diagnostic {
                diagnostic_socket(&url).await.unwrap()
            } else {
                tokio_tungstenite::connect_async(&url).await.unwrap()
            };
            assert_eq!(
                response.headers().get("x-chrome-use-diagnostic").is_some(),
                diagnostic
            );
            assert_eq!(
                response.headers()["x-chrome-use-host-version"],
                env!("CARGO_PKG_VERSION")
            );
            if diagnostic {
                assert!(tokio::time::timeout(
                    std::time::Duration::from_millis(50),
                    extension.recv()
                )
                .await
                .is_err());
            } else {
                let msg = tokio::time::timeout(std::time::Duration::from_secs(1), extension.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&msg).unwrap(),
                    json!({"method":"attachAll"})
                );
            }
            ws.close(None).await.unwrap();
            server.await.unwrap();
            drop(relay_tx);
        }
    }

    #[tokio::test]
    async fn relay_accept_survives_connection_and_resource_errors() {
        let mut attempts = [
            Err(std::io::Error::from(std::io::ErrorKind::ConnectionAborted)),
            Err(std::io::Error::other("temporary resource exhaustion")),
            Ok(42),
        ]
        .into_iter();
        let client =
            accept_relay_client(|| std::future::ready(attempts.next().unwrap()), |_| {}).await;
        assert_eq!(client, 42);
    }

    #[tokio::test]
    async fn profile_liveness_connects_without_handshake() {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/unused", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut byte = [0];
            assert_eq!(stream.read(&mut byte).await.unwrap(), 0);
        });
        assert!(relay_tcp_live(&url).await);
        server.await.unwrap();
        assert!(!relay_tcp_live(&url).await);
    }

    #[test]
    fn profiles_behind_the_newest_extension_are_marked_with_how_long_ago_they_were_opened() {
        let mut old = profile("Profile 6", None, true);
        old.last_active = Some(1_000_000.0);
        let mut current = profile("Default", None, true);
        if let Some(e) = current.extension.as_mut() {
            e.version = Some("0.5.54".to_string());
        }
        let profiles = vec![current, old];
        // Store unknown: the newest local version is the yardstick.
        assert_eq!(
            newest_extension_version(&profiles, None).as_deref(),
            Some("0.5.54")
        );
        // A newer Store build wins.
        assert_eq!(
            newest_extension_version(&profiles, Some("0.5.58")).as_deref(),
            Some("0.5.58")
        );
        let now = 1_000_000.0 + 93.0 * 86_400.0;
        assert_eq!(
            stale_note(Some("0.5.58"), Some(1_000_000.0), now, true),
            "  （旧版，最新 0.5.58；93 天前用过）"
        );
        assert_eq!(
            stale_note(Some("0.5.58"), None, now, false),
            "  (outdated, newest 0.5.58)"
        );
        assert_eq!(stale_note(None, Some(1_000_000.0), now, false), "");
    }

    #[test]
    fn local_state_active_time_becomes_last_active() {
        let state = serde_json::json!({"profile": {"info_cache": {"Profile 6": {"name": "lisa", "active_time": 1783322085.369827}, "Default": {"name": "Leo"}}}});
        let profiles = parse_local_state_profiles(Path::new("/root"), &state);
        assert_eq!(profiles[0].last_active, None);
        assert_eq!(profiles[1].last_active, Some(1783322085.369827));
    }

    fn profile(dir: &str, email: Option<&str>, with_ext: bool) -> ChromeProfileInfo {
        ChromeProfileInfo {
            root: "/Users/x/Library/Application Support/Google/Chrome".to_string(),
            dir: dir.to_string(),
            name: Some(format!("name-{dir}")),
            email: email.map(ToString::to_string),
            gaia_name: None,
            last_active: None,
            extension: with_ext.then(|| ChromeExtensionStatus {
                id: "knfcmbamhjmaonkfnjhldjedeobeafmk".to_string(),
                name: Some("chrome-use".to_string()),
                version: Some("0.5.20".to_string()),
                path: None,
                profile_file: "Secure Preferences".to_string(),
                idle_version: None,
                idle_path: None,
                active_permissions: Vec::new(),
                disable_reasons: Vec::new(),
                active_bit: Some(true),
                from_webstore: Some(true),
                location: None,
            }),
            extension_unknown: false,
        }
    }

    // #213: with Chrome quit, `open` waited the full relay deadline and then
    // failed without ever starting the browser. When we do start it, the
    // profile choice decides whether the relay can come up at all (only a
    // profile with the extension has one) and whether the multi-profile
    // picker — a tabless window the relay never appears behind — is skipped.
    #[test]
    fn relay_registry_discovery_is_scoped() {
        const KEY: &str = "CHROME_USE_TEST_PRIVATE_REGISTRY";
        if std::env::var_os(KEY).is_some() {
            let profiles = list_relay_profiles();
            assert!(
                profiles.len() == 1 && profiles[0].0 == "fixture-only-profile",
                "discovery escaped the isolated registry"
            );
            assert!(relay_url_for_browser("fixture-only-profile").is_ok());
            assert!(relay_url_for_browser("unregistered-profile").is_err());
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("relay-ext-profile-fixture-only-profile"),
            r#"{"id":"fixture-only-profile","email":null}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("relay-cdp-url-fixture-only-profile"),
            "ws://127.0.0.1:1/fixture-not-a-real-endpoint",
        )
        .unwrap();
        // No generic relay-cdp-url file exists: explicit discovery must not fall
        // back to the user's ordinary registry just because this one is new.
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "connect::tests::relay_registry_discovery_is_scoped",
                "--nocapture",
            ])
            .env(KEY, "1")
            .env("CHROME_USE_RELAY_DIR", dir.path())
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "isolated registry subprocess failed"
        );
    }

    #[test]
    fn an_explicit_relay_directory_does_not_use_the_default_registry() {
        let root = std::env::temp_dir().join("candidate-relay-registry");
        assert_eq!(
            relay_url_override(Some(root.clone().into_os_string())),
            Ok(Some(root.join("relay-cdp-url")))
        );
        assert_eq!(relay_url_override(None), Ok(None));
        assert_eq!(
            relay_url_override(Some(std::ffi::OsString::new())),
            Ok(None)
        );
        assert!(relay_url_override(Some("relative-path".into())).is_err());
    }

    #[test]
    fn launch_profile_prefers_browser_selector_then_extension_then_default() {
        let profiles = vec![
            profile("Default", Some("personal@gmail.com"), false),
            profile("Profile 2", Some("work@example.com"), true),
            profile("Profile 7", Some("other@example.com"), true),
        ];
        // --browser matches by email substring, dir, or display name.
        assert_eq!(
            pick_launch_profile(&profiles, Some("other@")).unwrap().dir,
            "Profile 7"
        );
        assert_eq!(
            pick_launch_profile(&profiles, Some("profile 2"))
                .unwrap()
                .dir,
            "Profile 2"
        );
        assert_eq!(
            pick_launch_profile(&profiles, Some("name-Default"))
                .unwrap()
                .dir,
            "Default"
        );
        // An unknown selector must not pick something random: fall back to the
        // first profile that has the extension, since that is the only one a
        // relay can come from.
        assert_eq!(
            pick_launch_profile(&profiles, Some("nobody")).unwrap().dir,
            "Profile 2"
        );
        assert_eq!(
            pick_launch_profile(&profiles, None).unwrap().dir,
            "Profile 2"
        );
        // No extension anywhere: Chrome's own order (Default first).
        let bare = vec![
            profile("Profile 3", None, false),
            profile("Default", None, false),
        ];
        let mut sorted = bare.clone();
        sorted.sort_by_key(|p| p.sort_key());
        assert_eq!(pick_launch_profile(&sorted, None).unwrap().dir, "Default");
        // Nothing to launch from an empty list.
        assert!(pick_launch_profile(&[], None).is_none());
    }

    #[test]
    fn parse_launcher_target_quoted() {
        let script =
            "#!/bin/sh\n# comment\nexec \"/Users/leo/.local/bin/chrome-use\" __nm-host \"$@\"\n";
        assert_eq!(
            parse_launcher_target(script).as_deref(),
            Some("/Users/leo/.local/bin/chrome-use")
        );
    }

    #[test]
    fn parse_launcher_target_handles_spaces_in_path() {
        let script = "exec \"/Users/leo/Application Support/chrome-use\" __nm-host \"$@\"";
        assert_eq!(
            parse_launcher_target(script).as_deref(),
            Some("/Users/leo/Application Support/chrome-use")
        );
    }

    #[test]
    fn parse_launcher_target_unquoted_fallback() {
        let script = "#!/bin/sh\nexec /opt/bin/chrome-use __nm-host \"$@\"\n";
        assert_eq!(
            parse_launcher_target(script).as_deref(),
            Some("/opt/bin/chrome-use")
        );
    }

    #[test]
    fn parse_launcher_target_none_without_exec() {
        assert_eq!(parse_launcher_target("#!/bin/sh\necho hi\n"), None);
    }

    #[test]
    fn parse_launcher_target_detects_dev_build_path() {
        // The exact shape that stranded the agent: a deleted debug build.
        let script =
            "exec \"/Users/leo/github.com/agent-browser-stealth/cli/target/debug/chrome-use\" __nm-host \"$@\"";
        let bin = parse_launcher_target(script).unwrap();
        assert!(bin.contains("/target/debug/"));
    }

    #[test]
    fn native_host_report_is_healthy_requires_executable_launcher_and_target() {
        let mut r = NativeHostReport {
            launcher_exists: true,
            launcher_executable: true,
            target_exists: true,
            target_executable: true,
            ..Default::default()
        };
        assert!(r.is_healthy());
        r.launcher_executable = false;
        assert!(!r.is_healthy());
        r.launcher_executable = true;
        r.target_exists = false;
        assert!(!r.is_healthy());
    }

    #[test]
    fn sanitize_profile_id_keeps_safe_chars() {
        assert_eq!(
            sanitize_profile_id("cedc799c-9af4-4718"),
            "cedc799c-9af4-4718"
        );
        assert_eq!(sanitize_profile_id("a/b c..d"), "a_b_c..d");
        assert_eq!(sanitize_profile_id("../etc/passwd"), ".._etc_passwd");
    }

    #[test]
    fn parse_focused_at_reads_timestamp_or_zero() {
        assert_eq!(
            parse_focused_at(r#"{"id":"a","focusedAt":1700000000000}"#),
            1700000000000
        );
        assert_eq!(parse_focused_at(r#"{"id":"a","email":"x@y.z"}"#), 0); // old record
        assert_eq!(parse_focused_at("not json"), 0);
    }

    #[test]
    fn pick_focused_default_picks_most_recent() {
        let p = |id: &str, at: u64| (id.to_string(), None, format!("ws://{id}"), at);

        // fewer than two → None (single profile is unambiguous, handled elsewhere)
        assert_eq!(pick_focused_default(&[p("a", 5)]), None);

        // clear winner → the freshest focus
        let got = pick_focused_default(&[p("a", 10), p("b", 30), p("c", 20)]);
        assert_eq!(got.map(|w| w.0), Some("b".to_string()));

        // no focus data at all (old extension on every profile) → None (warn+legacy)
        assert_eq!(pick_focused_default(&[p("a", 0), p("b", 0)]), None);

        // tie on the freshest → ambiguous → None (never guess)
        assert_eq!(pick_focused_default(&[p("a", 30), p("b", 30)]), None);

        // partial focus data (a profile with no data may be the focused one on an
        // old extension) → ambiguous → None, so we warn + keep the legacy default
        assert_eq!(pick_focused_default(&[p("a", 0), p("b", 7)]), None);
    }

    #[test]
    fn profile_label_prefers_email() {
        assert_eq!(profile_label("uuid", Some("me@x.com")), "me@x.com (uuid)");
        assert_eq!(profile_label("uuid", None), "uuid");
        assert_eq!(profile_label("uuid", Some("")), "uuid");
    }
    #[test]
    fn the_reported_driving_profile_prefers_focus_over_the_last_hello_writer() {
        let focused = || Some(("focused".to_string(), Some("f@x".to_string())));
        let generic = || Some(("last-hello".to_string(), None));

        // The whole point: when the two disagree, focus wins — that is the one
        // the endpoint selection actually binds (#319).
        assert_eq!(
            super::prefer_focused_profile(focused(), generic()).map(|(id, _)| id),
            Some("focused".to_string())
        );
        // `most_recently_focused_profile` returns None whenever the choice is
        // not clean (one profile, an extension too old to report focus, a tie).
        // Those are exactly the cases where the generic sidecar is right, so it
        // must still be used rather than reporting nothing.
        assert_eq!(
            super::prefer_focused_profile(None, generic()).map(|(id, _)| id),
            Some("last-hello".to_string())
        );
        assert_eq!(super::prefer_focused_profile(None, None), None);
    }

    fn write_sidecars(dir: &Path, id: &str, ws: &str) {
        std::fs::write(dir.join(format!("relay-cdp-url-{id}")), ws).unwrap();
        std::fs::write(
            dir.join(format!("relay-ext-profile-{id}")),
            json!({ "id": id, "email": null }).to_string(),
        )
        .unwrap();
    }

    #[test]
    fn relay_endpoint_resolves_to_its_profile_only_when_unambiguous() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        // The generic pair is never consulted, even when it names the endpoint.
        std::fs::write(d.join("relay-cdp-url"), "ws://127.0.0.1:4002/guid-b").unwrap();
        std::fs::write(d.join("relay-ext-profile"), r#"{"id":"profile-a"}"#).unwrap();
        write_sidecars(d, "profile-a", "ws://127.0.0.1:4001/guid-a");
        write_sidecars(d, "profile-b", "ws://127.0.0.1:4002/guid-b");
        assert_eq!(
            super::profile_id_for_endpoint_in(d, "ws://127.0.0.1:4002/guid-b"),
            Some("profile-b".to_string())
        );
        // A restarted host's old endpoint, a launched browser, or nothing at
        // all has no relay identity.
        assert_eq!(
            super::profile_id_for_endpoint_in(d, "ws://127.0.0.1:4001/old-guid"),
            None
        );
        assert_eq!(super::profile_id_for_endpoint_in(d, ""), None);
        // A missing directory is not "no other claims".
        assert_eq!(
            super::profile_id_for_endpoint_in(&d.join("missing"), "ws://127.0.0.1:4002/guid-b"),
            None
        );
    }

    #[test]
    fn relay_endpoint_claimed_twice_resolves_to_nobody() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        write_sidecars(d, "profile-a", "ws://127.0.0.1:4001/guid");
        write_sidecars(d, "profile-b", "ws://127.0.0.1:4001/guid");
        assert_eq!(
            super::profile_id_for_endpoint_in(d, "ws://127.0.0.1:4001/guid"),
            None
        );
    }

    #[test]
    fn a_corrupt_profile_sidecar_does_not_let_the_other_claimant_win() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        write_sidecars(d, "profile-a", "ws://127.0.0.1:4001/guid");
        // profile-b claims the same endpoint but its profile record is corrupt,
        // so list_relay_profiles drops it; the lookup must still see the claim.
        std::fs::write(
            d.join("relay-cdp-url-profile-b"),
            "ws://127.0.0.1:4001/guid",
        )
        .unwrap();
        std::fs::write(d.join("relay-ext-profile-profile-b"), "{not json").unwrap();
        assert_eq!(
            super::profile_id_for_endpoint_in(d, "ws://127.0.0.1:4001/guid"),
            None
        );
        // Same with the profile record missing entirely.
        std::fs::remove_file(d.join("relay-ext-profile-profile-b")).unwrap();
        assert_eq!(
            super::profile_id_for_endpoint_in(d, "ws://127.0.0.1:4001/guid"),
            None
        );
    }

    #[test]
    fn an_unknown_endpoint_sidecar_or_profile_record_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        write_sidecars(d, "profile-a", "ws://127.0.0.1:4001/guid-a");
        assert_eq!(
            super::profile_id_for_endpoint_in(d, "ws://127.0.0.1:4001/guid-a"),
            Some("profile-a".to_string())
        );
        // Another endpoint sidecar is half-written or corrupt: it might name
        // this endpoint, so nothing is known.
        std::fs::write(d.join("relay-cdp-url-profile-b"), "").unwrap();
        assert_eq!(
            super::profile_id_for_endpoint_in(d, "ws://127.0.0.1:4001/guid-a"),
            None
        );
        std::fs::write(d.join("relay-cdp-url-profile-b"), "garbage").unwrap();
        assert_eq!(
            super::profile_id_for_endpoint_in(d, "ws://127.0.0.1:4001/guid-a"),
            None
        );
        // Unreadable (a directory in its place).
        std::fs::remove_file(d.join("relay-cdp-url-profile-b")).unwrap();
        std::fs::create_dir(d.join("relay-cdp-url-profile-b")).unwrap();
        assert_eq!(
            super::profile_id_for_endpoint_in(d, "ws://127.0.0.1:4001/guid-a"),
            None
        );
        std::fs::remove_dir(d.join("relay-cdp-url-profile-b")).unwrap();
        // The matching sidecar's own profile record is corrupt, or names
        // a different profile than its file name.
        std::fs::write(d.join("relay-ext-profile-profile-a"), "{").unwrap();
        assert_eq!(
            super::profile_id_for_endpoint_in(d, "ws://127.0.0.1:4001/guid-a"),
            None
        );
        std::fs::write(
            d.join("relay-ext-profile-profile-a"),
            r#"{"id":"profile-z"}"#,
        )
        .unwrap();
        assert_eq!(
            super::profile_id_for_endpoint_in(d, "ws://127.0.0.1:4001/guid-a"),
            None
        );
    }

    #[test]
    fn the_per_profile_version_sidecar_is_named_like_its_endpoint_sibling() {
        // This bug was exactly "the endpoint got per-profile treatment, the
        // version did not" (#319). Pin the pair so they cannot drift apart
        // again: same directory, same sanitiser, matching prefixes.
        let id = "27ade1bc-9f/00 XX";
        let endpoint = super::relay_url_path_for(id);
        let version = super::relay_ext_version_path_for(id);
        let profile = super::relay_ext_profile_path_for(id);

        assert_eq!(
            endpoint.parent(),
            version.parent(),
            "the version sidecar must sit next to the endpoint it describes"
        );
        assert_eq!(
            version.file_name().and_then(|n| n.to_str()),
            Some("relay-ext-version-27ade1bc-9f_00_XX"),
            "unexpected name — the id must be sanitised the same way as the siblings"
        );
        assert_eq!(
            profile.file_name().and_then(|n| n.to_str()),
            Some("relay-ext-profile-27ade1bc-9f_00_XX")
        );
        // A path separator in a profile id must never escape the directory.
        assert!(
            !version
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap()
                .contains('/'),
            "a sanitised id must not reintroduce a path separator"
        );
    }

    #[test]
    fn parse_ext_profile_reads_id_and_optional_email() {
        // id + email present
        assert_eq!(
            parse_ext_profile(r#"{"id":"uuid-1","email":"me@example.com"}"#),
            Some(("uuid-1".to_string(), Some("me@example.com".to_string())))
        );
        // id only (no identity permission) → email None
        assert_eq!(
            parse_ext_profile(r#"{"id":"uuid-2","email":null}"#),
            Some(("uuid-2".to_string(), None))
        );
        assert_eq!(
            parse_ext_profile(r#"{"id":"uuid-3"}"#),
            Some(("uuid-3".to_string(), None))
        );
        // blank email is treated as absent
        assert_eq!(
            parse_ext_profile(r#"{"id":"uuid-4","email":"  "}"#),
            Some(("uuid-4".to_string(), None))
        );
        // missing/blank id → None; malformed → None
        assert_eq!(parse_ext_profile(r#"{"email":"x@y.z"}"#), None);
        assert_eq!(parse_ext_profile(r#"{"id":"   "}"#), None);
        assert_eq!(parse_ext_profile("not json"), None);
    }

    #[test]
    fn profile_id_is_leeguoo_branded_and_distinct_from_the_stale_ones() {
        // The product is leeguoo.com's; the pwtk-era ids live ONLY in
        // OLD_PROFILE_IDS so cleanup keeps recognizing them.
        assert!(PROFILE_ID.starts_with("com.leeguoo."));
        assert!(!PROFILE_ID.contains("pwtk"));
        for old in OLD_PROFILE_IDS {
            assert_ne!(PROFILE_ID, *old);
            // substring collisions would corrupt `profiles list` detection
            assert!(!old.contains(PROFILE_ID) && !PROFILE_ID.contains(old));
        }
        // Fresh UUIDs: reusing the pwtk-era ones made macOS treat the fixed
        // payload as the already-approved (broken) one.
        assert!(!force_install_mobileconfig().contains("A1B2C3D4"));
    }

    #[test]
    fn mobileconfig_forcelist_uses_the_store_id_and_store_update_url() {
        let cfg = force_install_mobileconfig();
        // Chrome 149 blocks off-store force-installs on unmanaged machines; the
        // ONLY working silent path is Web Store id + Web Store update URL. The
        // stale shipped profile broke exactly this way (dev id + self-hosted
        // updates.xml).
        assert!(cfg.contains(&format!("{STORE_EXTENSION_ID};{UPDATE_URL}")));
        assert!(
            !cfg.contains(EXTENSION_ID),
            "dev id must not be force-installed"
        );
        assert!(!cfg.contains("updates.xml"), "no self-hosted update feed");
        assert!(cfg.contains(PROFILE_ID));
        assert!(cfg.contains("leeguoo.com"));
    }

    #[test]
    fn no_profile_opts_out_of_the_managed_policy_route() {
        // #187: approving the policy makes Chrome managed, which locks Secure
        // DNS — `--no-profile` must mean we never write or queue it, whatever
        // the current policy state is.
        for policy in [
            PolicyState::Absent,
            PolicyState::Stale("x;y".into()),
            PolicyState::Unknown,
        ] {
            assert!(
                wants_policy_profile(&policy, false, false),
                "{policy:?} with no opt-out should still offer the policy"
            );
            assert!(!wants_policy_profile(&policy, false, true), "--no-profile");
            assert!(
                !wants_policy_profile(&policy, true, false),
                "--all-profiles picks the Web Store route"
            );
        }
        // Already doing its job — nothing to write.
        assert!(!wants_policy_profile(&PolicyState::Active, false, false));
    }

    #[test]
    fn a_policy_installed_extension_is_never_told_to_accept_permissions() {
        // #190: a forcelist install has no per-extension update control and no
        // permission prompt — Chrome grants them itself. The Store wording sends
        // that user hunting for a button their greyed-out row does not have.
        let managed = stale_extension_hint("0.5.12", "0.5.17", true);
        assert!(
            !managed.contains("accept pending permissions"),
            "managed hint must not name a prompt that never appears: {managed}"
        );
        assert!(managed.contains("Developer mode"), "{managed}");
        assert!(managed.contains("without asking"), "{managed}");

        // The Store install keeps the actionable wording.
        let store = stale_extension_hint("0.5.12", "0.5.17", false);
        assert!(store.contains("accept pending permissions"), "{store}");
    }

    #[test]
    fn a_pending_update_only_mentions_permissions_for_store_installs() {
        let managed = pending_update_hint("0.5.12", "0.5.17", true);
        assert!(managed.contains("restart Chrome"), "{managed}");
        assert!(
            !managed.contains("or accept pending permissions"),
            "{managed}"
        );

        let store = pending_update_hint("0.5.12", "0.5.17", false);
        assert!(store.contains("accept pending permissions"), "{store}");
    }

    #[test]
    fn a_live_extension_is_only_outdated_when_a_newer_one_is_published() {
        // #186: the bundled build runs ahead of the Web Store whenever a
        // release is waiting on review (0.5.16 bundled while the Store still
        // served 0.5.12). A Web Store user IS up to date there; calling it
        // OUTDATED and pointing at Update chases a build that does not exist.
        // The versions below stay as a fixture — the gap reopens with the next
        // unpublished build, so this case must keep working.
        assert_eq!(
            classify_ext_version("0.5.12", "0.5.16", Some("0.5.12")),
            ExtVersionVerdict::NewestPublished {
                store: "0.5.12".into()
            }
        );
        assert_eq!(
            classify_ext_version("0.5.10", "0.5.16", Some("0.5.12")),
            ExtVersionVerdict::BehindStore {
                store: "0.5.12".into()
            }
        );
        assert_eq!(
            classify_ext_version("0.5.16", "0.5.16", Some("0.5.12")),
            ExtVersionVerdict::Current
        );
        assert_eq!(
            classify_ext_version("0.5.17", "0.5.16", Some("0.5.12")),
            ExtVersionVerdict::AheadOfBundled
        );
        // Offline: don't invent a verdict either way.
        assert_eq!(
            classify_ext_version("0.5.12", "0.5.16", None),
            ExtVersionVerdict::BehindBundledStoreUnknown
        );

        // The line the user reads must not say OUTDATED for the published build,
        // and must say it when a newer build really is out there.
        let published = ext_version_line("0.5.12", "0.5.16", Some("0.5.12"));
        assert!(!published.contains("OUTDATED"), "{published}");
        assert!(published.starts_with('✓'), "{published}");
        assert!(ext_version_line("0.5.10", "0.5.16", Some("0.5.12")).contains("OUTDATED"));
    }

    #[test]
    fn store_update_response_yields_the_published_version() {
        let xml = concat!(
            r#"<?xml version="1.0" encoding="UTF-8"?><gupdate protocol="2.0">"#,
            r#"<app appid="knfcmbamhjmaonkfnjhldjedeobeafmk" status="ok">"#,
            r#"<updatecheck codebase="https://x/KNFC_0_5_12_0.crx" status="ok" version="0.5.12"/>"#,
            r#"</app></gupdate>"#,
        );
        assert_eq!(
            parse_store_update_version(xml).as_deref(),
            Some("0.5.12"),
            "must read the updatecheck version, not the codebase filename"
        );
        // No update element (unlisted/removed item) → no claim.
        assert_eq!(parse_store_update_version("<gupdate></gupdate>"), None);
        assert_eq!(parse_store_update_version(""), None);
    }

    #[test]
    fn managed_mode_texts_name_both_costs_and_the_way_out() {
        // Both issues this text answers must stay answerable from the output
        // alone: what managed mode costs (#186 no manual update/remove, #187
        // Secure DNS locked) and the exact command that undoes it.
        for zh in [false, true] {
            let notice = managed_mode_notice(zh);
            let tradeoff = managed_mode_tradeoff(zh);
            for text in [&notice, &tradeoff] {
                assert!(text.contains(PROFILE_ID), "removal command must be shown");
                assert!(text.contains("DNS"), "the DoH lockdown must be named");
            }
            assert!(
                notice.contains("chrome://extensions"),
                "status must say how to force an update now"
            );
            assert!(
                notice.contains(STORE_URL),
                "status must say how to keep the extension after un-managing"
            );
            assert!(
                tradeoff.contains("--no-profile"),
                "the pre-approval text must offer the opt-out"
            );
        }
    }

    #[test]
    fn store_url_points_at_the_published_store_build_not_the_dev_id() {
        // Must be the published Store id, not the dev/unpacked id, or
        // "Add to Chrome" 404s — that exact mix-up shipped a wrong link to a user.
        assert!(STORE_URL.contains(STORE_EXTENSION_ID));
        assert!(
            !STORE_URL.contains(EXTENSION_ID),
            "STORE_URL must not use the dev id"
        );
        assert!(STORE_URL.starts_with("https://chromewebstore.google.com/"));
        // The install-URL alias stays in sync.
        assert_eq!(STORE_INSTALL_URL, STORE_URL);
    }

    #[test]
    fn not_installed_message_guides_to_store_never_restarts_chrome() {
        let m = extension_not_installed_message();
        assert!(m.contains(STORE_INSTALL_URL));
        // The whole point of this rework: no "quit/restart Chrome with a debug port".
        assert!(!m.contains("--remote-debugging-port"));
        assert!(!m.to_lowercase().contains("quit chrome"));
    }

    #[test]
    fn parses_active_and_pending_store_extension_versions() {
        let settings = json!({
            "from_webstore": true,
            "active_bit": false,
            "path": "knfcmbamhjmaonkfnjhldjedeobeafmk/0.4.12_1",
            "manifest": { "name": "chrome-use", "version": "0.4.12" },
            "active_permissions": { "api": ["debugger", "nativeMessaging"] },
            "idle_install_info": {
                "path": "knfcmbamhjmaonkfnjhldjedeobeafmk/0.5.1_0",
                "manifest": { "name": "chrome-use", "version": "0.5.1" }
            }
        });

        let status = parse_chrome_extension_status(
            STORE_EXTENSION_ID,
            &settings,
            Path::new("/tmp/Secure Preferences"),
        );

        assert_eq!(status.id, STORE_EXTENSION_ID);
        assert_eq!(status.name.as_deref(), Some("chrome-use"));
        assert_eq!(status.version.as_deref(), Some("0.4.12"));
        assert_eq!(status.idle_version.as_deref(), Some("0.5.1"));
        assert_eq!(
            status.idle_path.as_deref(),
            Some("knfcmbamhjmaonkfnjhldjedeobeafmk/0.5.1_0")
        );
        assert_eq!(
            status.active_permissions,
            vec!["debugger", "nativeMessaging"]
        );
        assert_eq!(status.from_webstore, Some(true));
    }

    fn ext_with(reasons: serde_json::Value) -> ChromeExtensionStatus {
        parse_chrome_extension_status(
            STORE_EXTENSION_ID,
            &json!({
                "manifest": { "name": "chrome-use", "version": "0.5.111" },
                "disable_reasons": reasons
            }),
            Path::new("/tmp/Secure Preferences"),
        )
    }

    fn profile_with(dir: &str, ext: Option<ChromeExtensionStatus>) -> ChromeProfileInfo {
        let mut p = parse_local_state_profiles(
            Path::new("/root"),
            &json!({"profile": {"info_cache": {dir: {"name": dir}}}}),
        )
        .pop()
        .unwrap();
        p.extension = ext;
        p
    }

    /// The field report: macOS 15.3.1 on a Mac mini, `disable_reasons: [1024]`.
    /// Per extensions/browser/disable_reason.h that is DISABLE_CORRUPTED
    /// (1 << 10), and its fix is Repair / a Web Store reinstall, not a toggle.
    #[test]
    fn decodes_1024_as_corrupted_with_a_reinstall_fix() {
        let ext = ext_with(json!([1024]));
        assert_eq!(ext.disable_reasons, vec!["1024"]);
        assert!(extension_disabled(&ext));
        let described = describe_disable_reasons(&ext.disable_reasons);
        assert!(described.starts_with("1024 = corrupted"), "{described}");
        let fix = disabled_extension_fix(&ext);
        assert!(fix.contains("Repair"), "{fix}");
        assert!(fix.contains(STORE_URL), "{fix}");
        assert!(fix.contains(&format!("chrome://extensions/?id={STORE_EXTENSION_ID}")));
    }

    /// Older Chrome wrote one OR-ed integer instead of a list. It used to be
    /// dropped, so a disabled extension read as enabled.
    #[test]
    fn a_legacy_bitmask_is_kept_and_split_into_its_reasons() {
        let ext = ext_with(json!(1 | 2));
        assert_eq!(ext.disable_reasons, vec!["3"]);
        let described = describe_disable_reasons(&ext.disable_reasons);
        assert!(described.contains("1 = user_action"), "{described}");
        assert!(
            described.contains("2 = permissions_increase"),
            "{described}"
        );
        assert!(disabled_extension_fix(&ext).contains("accept the new permissions"));
        assert!(!extension_disabled(&ext_with(json!(0))));
        assert!(!extension_disabled(&ext_with(json!([]))));
        // Unknown bits and named values are reported, not swallowed.
        assert!(describe_disable_reasons(&["4096".into()]).contains("4096 = unknown"));
        assert_eq!(
            describe_disable_reasons(&["permissions_increase".into()]),
            "permissions_increase"
        );
    }

    #[test]
    fn presence_matches_how_browsers_classifies_profiles() {
        let disabled = profile_with("Default", Some(ext_with(json!([1024]))));
        let enabled = profile_with("Profile 1", Some(ext_with(json!([]))));
        let none = profile_with("Profile 2", None);
        assert_eq!(extension_presence(&[]), ExtensionPresence::Absent);
        assert_eq!(
            extension_presence(&[none.clone()]),
            ExtensionPresence::Absent
        );
        assert_eq!(
            extension_presence(&[disabled.clone(), none.clone()]),
            ExtensionPresence::Disabled
        );
        assert_eq!(
            extension_presence(&[disabled, enabled, none]),
            ExtensionPresence::Enabled
        );
    }

    /// `open` with the relay down used to wait in silence while Chrome had
    /// the extension disabled; the blocker is what it fails with instead.
    #[test]
    fn a_disabled_extension_is_a_blocker_only_where_nothing_else_can_connect() {
        let disabled = profile_with("Default", Some(ext_with(json!([1024]))));
        let enabled = profile_with("Profile 1", Some(ext_with(json!([]))));
        let none = profile_with("Profile 2", None);

        let all = [disabled.clone(), none.clone()];
        let msg = disabled_extension_blocker(&all, None).expect("disabled everywhere");
        assert!(is_disabled_extension_blocker(&msg), "{msg}");
        assert!(msg.contains("1024 = corrupted"), "{msg}");
        assert!(msg.contains("Default"), "{msg}");
        assert!(msg.contains("not waiting"), "{msg}");

        // Enabled in another profile: the relay may still come up from there.
        let mixed = [disabled.clone(), enabled.clone()];
        assert_eq!(disabled_extension_blocker(&mixed, None), None);
        // But a command aimed at the disabled profile cannot be served.
        assert!(disabled_extension_blocker(&mixed, Some(&disabled)).is_some());
        assert_eq!(disabled_extension_blocker(&mixed, Some(&enabled)), None);
        // Absent is the install path's business, not this one.
        assert_eq!(disabled_extension_blocker(&[none.clone()], None), None);
        assert_eq!(
            disabled_extension_blocker(&[none.clone()], Some(&none)),
            None
        );
    }

    #[test]
    fn an_enabled_unpacked_copy_wins_over_a_disabled_web_store_copy() {
        let prefs = serde_json::json!({"extensions": {"settings": {
            STORE_EXTENSION_ID: {"disable_reasons": [1024], "manifest": {"version": "0.5.1"}},
            EXTENSION_ID: {"manifest": {"version": "0.5.113"}},
        }}});
        let ext = running_extension_status(&prefs, Path::new("/p/Preferences")).unwrap();
        assert_eq!(ext.id, EXTENSION_ID);
        assert!(!extension_disabled(&ext));
        let only_disabled = serde_json::json!({"extensions": {"settings": {
            STORE_EXTENSION_ID: {"disable_reasons": [1024]},
        }}});
        let ext = running_extension_status(&only_disabled, Path::new("/p/Preferences")).unwrap();
        assert_eq!(ext.id, STORE_EXTENSION_ID);
        assert!(extension_disabled(&ext));
        let both_enabled = serde_json::json!({"extensions": {"settings": {
            STORE_EXTENSION_ID: {}, EXTENSION_ID: {},
        }}});
        let ext = running_extension_status(&both_enabled, Path::new("/p/Preferences")).unwrap();
        assert_eq!(ext.id, STORE_EXTENSION_ID);
    }

    #[test]
    fn parses_numeric_disable_reasons_for_permission_prompts() {
        let settings = json!({
            "path": "knfcmbamhjmaonkfnjhldjedeobeafmk/0.5.1_0",
            "manifest": { "name": "chrome-use", "version": "0.5.1" },
            "disable_reasons": [4, "permissions_increase"]
        });

        let status = parse_chrome_extension_status(
            STORE_EXTENSION_ID,
            &settings,
            Path::new("/tmp/Secure Preferences"),
        );

        assert_eq!(status.version.as_deref(), Some("0.5.1"));
        assert_eq!(status.disable_reasons, vec!["4", "permissions_increase"]);
    }

    /// #910: Chrome records how each profile got the extension. 7
    /// (EXTERNAL_POLICY_DOWNLOAD, what a forcelist install writes) and 9
    /// (EXTERNAL_POLICY) are policy installs with no Update button on the row.
    #[test]
    fn preferences_location_says_whether_policy_installed_it() {
        let status = |location: serde_json::Value| {
            parse_chrome_extension_status(
                STORE_EXTENSION_ID,
                &json!({ "manifest": { "version": "0.5.12" }, "location": location }),
                Path::new("/tmp/Secure Preferences"),
            )
        };
        assert!(status(json!(7)).policy_installed());
        assert!(status(json!(9)).policy_installed());
        assert!(!status(json!(1)).policy_installed());
        assert!(!status(json!(4)).policy_installed());
        assert!(!status(serde_json::Value::Null).policy_installed());
    }

    /// #910: what the extension reports wins, then that profile's own
    /// Preferences, and only then this Mac's forcelist.
    #[test]
    fn policy_install_is_decided_per_profile_first() {
        assert_eq!(
            decide_policy_installed(Some("admin"), Some(false), false),
            Some(true)
        );
        assert_eq!(
            decide_policy_installed(Some("normal"), Some(true), true),
            Some(false)
        );
        assert_eq!(decide_policy_installed(None, Some(true), false), Some(true));
        assert_eq!(
            decide_policy_installed(None, Some(false), true),
            Some(false)
        );
        assert_eq!(
            decide_policy_installed(Some("unknown"), None, true),
            Some(true)
        );
        assert_eq!(decide_policy_installed(None, None, false), None);
    }

    /// #910: the policy steps are things a user can do with no Update button
    /// on the extension's row.
    #[test]
    fn policy_update_steps_need_no_row_button() {
        assert!(POLICY_UPDATE_STEPS.contains("chrome://policy"));
        assert!(POLICY_UPDATE_STEPS.contains("Reload policies"));
        assert!(POLICY_UPDATE_STEPS.contains("toolbar"));
        assert!(POLICY_UPDATE_STEPS.contains("quit Chrome"));
    }

    /// #910: a recorded endpoint nobody listens on is not "connected".
    #[test]
    fn a_closed_relay_port_does_not_accept() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(relay_endpoint_accepts(&format!(
            "ws://127.0.0.1:{port}/devtools/browser/x"
        )));
        let url = format!("ws://127.0.0.1:{port}/devtools/browser/x");
        assert_eq!(
            relay_endpoint_accepts_within(&url, std::time::Duration::ZERO),
            None
        );
        assert_eq!(
            relay_endpoint_accepts_within("not a url", std::time::Duration::from_secs(1)),
            None
        );
        drop(listener);
        // On Windows the TCP stack can take over a second to report a
        // loopback refusal. Keep the production deadline and the separate
        // timeout assertion above. This check needs a conclusive refusal.
        let seconds = if cfg!(windows) { 5 } else { 1 };
        assert_eq!(
            relay_endpoint_accepts_within(&url, std::time::Duration::from_secs(seconds)),
            Some(false)
        );
        // Port 1 (outside the ephemeral range, so no self-connect): refused.
        assert!(!relay_endpoint_accepts(
            "ws://127.0.0.1:1/devtools/browser/x"
        ));
        assert!(!relay_endpoint_accepts("not a url"));
    }

    /// Only "a newer build exists in the store" is actionable. Being behind the
    /// bundled build while sitting on the newest published one is the normal
    /// state for Web Store users, and nagging about it sends people to an
    /// Update button that does nothing (#186).
    #[test]
    fn the_outdated_note_only_fires_when_something_installable_is_newer() {
        assert!(matches!(
            classify_ext_version("0.5.20", "0.5.22", Some("0.5.21")),
            ExtVersionVerdict::BehindStore { .. }
        ));
        assert!(!matches!(
            classify_ext_version("0.5.21", "0.5.22", Some("0.5.21")),
            ExtVersionVerdict::BehindStore { .. }
        ));
        // Store unreachable: we do not know that anything is installable, so
        // there is nothing honest to say.
        assert!(!matches!(
            classify_ext_version("0.5.20", "0.5.22", None),
            ExtVersionVerdict::BehindStore { .. }
        ));
    }

    /// A policy install has no update control on the extension's own row, so
    /// the two audiences need different instructions. Sending a managed user
    /// to a button that is not there is what got reported as "chrome-use
    /// 管理之后就没法手动升级了".
    #[test]
    fn the_update_instruction_names_a_control_that_exists() {
        let managed = "this profile has the extension installed by policy";
        let plain = "chrome://extensions → Developer mode → Update";
        let text = update_instruction();
        // Whichever branch this machine is on, the text must name a real path
        // and never claim the row-level control on a policy install.
        assert!(
            text.contains("chrome://extensions") || text.contains("restart Chrome"),
            "{text}"
        );
        if text.starts_with(managed) {
            assert!(
                text.contains("toolbar"),
                "must point at the toolbar button: {text}"
            );
            assert!(text.contains("restart Chrome"), "{text}");
        } else {
            assert!(text.starts_with(plain), "{text}");
        }
    }

    // --- #472: a relay-bound session follows its profile, never another ---

    fn sidecars(
        endpoints: &[(&str, Option<&str>)],
        profiles: &[(&str, Option<&str>)],
    ) -> RelaySidecars {
        RelaySidecars {
            endpoints: endpoints
                .iter()
                .map(|(s, c)| (s.to_string(), c.map(String::from)))
                .collect(),
            profiles: profiles
                .iter()
                .map(|(s, c)| (s.to_string(), c.map(String::from)))
                .collect(),
        }
    }

    fn rec(id: &str) -> String {
        format!(r#"{{"id":"{id}","email":null}}"#)
    }

    #[test]
    fn a_bound_profile_resolves_to_its_new_endpoint_after_a_restart() {
        let (p1, p2) = (rec("p1"), rec("p2"));
        // Before: p1 on port 1. After the host restarted: p1 on port 3.
        let before = sidecars(
            &[
                ("p1", Some("ws://127.0.0.1:1/a")),
                ("p2", Some("ws://127.0.0.1:2/b")),
            ],
            &[("p1", Some(&p1)), ("p2", Some(&p2))],
        );
        let after = sidecars(
            &[
                ("p1", Some("ws://127.0.0.1:3/c")),
                ("p2", Some("ws://127.0.0.1:2/b")),
            ],
            &[("p1", Some(&p1)), ("p2", Some(&p2))],
        );
        assert_eq!(
            endpoint_for_profile_in(&before, "p1").unwrap(),
            "ws://127.0.0.1:1/a"
        );
        assert_eq!(
            endpoint_for_profile_in(&after, "p1").unwrap(),
            "ws://127.0.0.1:3/c"
        );
        assert_eq!(
            endpoint_for_profile_in(&after, "p2").unwrap(),
            "ws://127.0.0.1:2/b"
        );
        // Both endpoints map back to their own profile.
        assert_eq!(
            profile_for_endpoint_in(&after, "ws://127.0.0.1:3/c").unwrap(),
            Some("p1".to_string())
        );
        assert_eq!(
            profile_for_endpoint_in(&after, "ws://127.0.0.1:2/b/").unwrap(),
            Some("p2".to_string())
        );
        // The old endpoint is nobody's now; a raw CDP endpoint never was.
        assert_eq!(
            profile_for_endpoint_in(&after, "ws://127.0.0.1:1/a").unwrap(),
            None
        );
        assert_eq!(
            profile_for_endpoint_in(&after, "ws://127.0.0.1:9222/x").unwrap(),
            None
        );
    }

    #[test]
    fn a_disconnected_profile_is_waited_for_not_replaced() {
        let (p1, p2) = (rec("p1"), rec("p2"));
        // p1's host is down: only p2 is left. Never answer with p2's endpoint.
        let sc = sidecars(&[("p2", Some("ws://127.0.0.1:2/b"))], &[("p2", Some(&p2))]);
        assert!(matches!(
            endpoint_for_profile_in(&sc, "p1"),
            Err(ProfileEndpointError::NotConnected(_))
        ));
        // Record present, endpoint not yet written: still just "not connected".
        let sc = sidecars(
            &[("p2", Some("ws://127.0.0.1:2/b"))],
            &[("p1", Some(&p1)), ("p2", Some(&p2))],
        );
        assert!(matches!(
            endpoint_for_profile_in(&sc, "p1"),
            Err(ProfileEndpointError::NotConnected(_))
        ));
        assert!(matches!(
            endpoint_for_profile_in(&sc, "  "),
            Err(ProfileEndpointError::Ambiguous(_))
        ));
    }

    #[test]
    fn corrupt_or_unreadable_sidecars_fail_closed() {
        let (p1, p2) = (rec("p1"), rec("p2"));
        let ok_eps = [
            ("p1", Some("ws://127.0.0.1:3/c")),
            ("p2", Some("ws://127.0.0.1:2/b")),
        ];
        let ambiguous = |sc: &RelaySidecars| {
            matches!(
                endpoint_for_profile_in(sc, "p1"),
                Err(ProfileEndpointError::Ambiguous(_))
            )
        };
        // Own record: corrupt, unreadable, names someone else, blank id.
        for bad in [
            Some("{not json"),
            None,
            Some(r#"{"id":"p2"}"#),
            Some(r#"{"id":""}"#),
        ] {
            let sc = sidecars(&ok_eps, &[("p1", bad), ("p2", Some(&p2))]);
            assert!(ambiguous(&sc), "own record {bad:?}");
            assert!(profile_for_endpoint_in(&sc, "ws://127.0.0.1:3/c").is_err());
        }
        // Own endpoint: unreadable or not a ws URL.
        for bad in [None, Some(""), Some("garbage")] {
            let sc = sidecars(
                &[("p1", bad), ("p2", Some("ws://127.0.0.1:2/b"))],
                &[("p1", Some(&p1)), ("p2", Some(&p2))],
            );
            assert!(ambiguous(&sc), "own endpoint {bad:?}");
        }
        // Someone else's endpoint sidecar unreadable, empty or garbage: it
        // can't be ruled out.
        for bad in [None, Some(""), Some("garbage")] {
            let sc = sidecars(
                &[("p1", Some("ws://127.0.0.1:3/c")), ("p2", bad)],
                &[("p1", Some(&p1)), ("p2", Some(&p2))],
            );
            assert!(ambiguous(&sc), "other endpoint {bad:?}");
            assert!(profile_for_endpoint_in(&sc, "ws://127.0.0.1:3/c").is_err());
        }
        // An endpoint with no profile record has no owner we could name.
        let sc = sidecars(&[("p1", Some("ws://127.0.0.1:3/c"))], &[]);
        assert!(profile_for_endpoint_in(&sc, "ws://127.0.0.1:3/c").is_err());
    }

    #[test]
    fn duplicate_sidecars_fail_closed() {
        let (p1, p2) = (rec("p1"), rec("p2"));
        // Two endpoint sidecars name the same address.
        let sc = sidecars(
            &[
                ("p1", Some("ws://127.0.0.1:3/c")),
                ("p2", Some("ws://127.0.0.1:3/c/")),
            ],
            &[("p1", Some(&p1)), ("p2", Some(&p2))],
        );
        assert!(matches!(
            endpoint_for_profile_in(&sc, "p1"),
            Err(ProfileEndpointError::Ambiguous(_))
        ));
        assert!(matches!(
            endpoint_for_profile_in(&sc, "p2"),
            Err(ProfileEndpointError::Ambiguous(_))
        ));
        assert!(profile_for_endpoint_in(&sc, "ws://127.0.0.1:3/c").is_err());
        // Two profile records claim the same id, one under another file name.
        // p1's own endpoint is unique, but its identity is not.
        let sc = sidecars(
            &[
                ("p1", Some("ws://127.0.0.1:3/c")),
                ("p9", Some("ws://127.0.0.1:9/z")),
            ],
            &[("p1", Some(&p1)), ("p9", Some(&p1))],
        );
        assert!(matches!(
            endpoint_for_profile_in(&sc, "p1"),
            Err(ProfileEndpointError::Ambiguous(_))
        ));
        assert!(profile_for_endpoint_in(&sc, "ws://127.0.0.1:3/c").is_err());
        // The impostor's record says p1 but its file name doesn't.
        assert!(profile_for_endpoint_in(&sc, "ws://127.0.0.1:9/z").is_err());
    }

    #[test]
    fn sidecars_are_read_unfiltered_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let w = |n: &str, c: &str| std::fs::write(dir.path().join(n), c).unwrap();
        w("relay-cdp-url", "ws://127.0.0.1:5/generic");
        w("relay-ext-profile", &rec("p2"));
        w("relay-ext-version-p1", "0.5.30");
        w("relay-cdp-url-p1", "ws://127.0.0.1:3/c\n");
        w("relay-ext-profile-p1", &rec("p1"));
        // An endpoint whose profile record is gone still counts.
        w("relay-cdp-url-orphan", "ws://127.0.0.1:3/c");
        let sc = read_relay_sidecars_in(dir.path()).unwrap();
        assert_eq!(
            sc.endpoints,
            vec![
                ("orphan".to_string(), Some("ws://127.0.0.1:3/c".to_string())),
                ("p1".to_string(), Some("ws://127.0.0.1:3/c".to_string())),
            ]
        );
        assert_eq!(sc.profiles.len(), 1);
        assert!(matches!(
            endpoint_for_profile_in(&sc, "p1"),
            Err(ProfileEndpointError::Ambiguous(_))
        ));
        std::fs::remove_file(dir.path().join("relay-cdp-url-orphan")).unwrap();
        let sc = read_relay_sidecars_in(dir.path()).unwrap();
        assert_eq!(
            endpoint_for_profile_in(&sc, "p1").unwrap(),
            "ws://127.0.0.1:3/c"
        );
        // The generic pair is ignored either way.
        assert_eq!(
            profile_for_endpoint_in(&sc, "ws://127.0.0.1:5/generic").unwrap(),
            None
        );
        // A missing relay dir is "nothing connected", not an error.
        let sc = read_relay_sidecars_in(&dir.path().join("nope")).unwrap();
        assert!(matches!(
            endpoint_for_profile_in(&sc, "p1"),
            Err(ProfileEndpointError::NotConnected(_))
        ));
    }
}
