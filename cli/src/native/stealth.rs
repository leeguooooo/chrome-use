//! Stealth anti-detection module.
//!
//! Injects browser-level patches to evade bot detection (creepjs, sannysoft,
//! Cloudflare Turnstile, etc.) by normalizing fingerprint signals that betray
//! headless or automated Chrome instances.

use serde_json::json;

use super::cdp::client::CdpClient;

/// Full stealth JS payload compiled at build time (for --launch mode).
const STEALTH_SCRIPTS_RAW: &str = include_str!("stealth_scripts.js");
const OPTIONAL_SCRIPTS: &str = include_str!("stealth_optional.js");

/// Minimal stealth script for CDP-attach mode (connecting to user's real Chrome).
/// Only removes navigator.webdriver — the browser's own fingerprint is already real.
/// Minimal stealth script for CDP-attach mode.
/// Emulation.setAutomationOverride handles navigator.webdriver at the native
/// level, so no JS patching is needed in CdpAttach mode. An empty script
/// avoids creating any detectable lie-props artifacts.
const MINIMAL_STEALTH_SCRIPT: &str = "";

/// Chrome launch arguments that reduce automation fingerprint surface.
pub const STEALTH_CHROMIUM_ARGS: &[&str] = &[
    "--disable-blink-features=AutomationControlled",
    "--use-gl=angle",
    "--use-angle=default",
];

/// Connection mode determines which stealth patches to apply.
#[derive(Clone, Copy, PartialEq)]
pub enum StealthMode {
    /// Connected to user's real Chrome — minimal patches only (webdriver removal).
    /// The browser already has a real fingerprint; heavy patches would create detectable lies.
    CdpAttach,
    /// Headed Chrome uses its native fingerprint in pages and workers.
    NativeLaunch,
    /// Explicit headless fallback. Legacy page patches cannot hide workers.
    FullLaunch,
}

/// Build the stealth JS payload for the given mode and locale.
pub fn build_stealth_script(mode: StealthMode, locale: Option<&str>) -> String {
    if mode == StealthMode::CdpAttach {
        return MINIMAL_STEALTH_SCRIPT.to_string();
    }

    if mode == StealthMode::NativeLaunch {
        return native_launch_script(hide_canvas_enabled(), disable_devtool_shim_enabled());
    }

    // Full launch mode: inject all patches. Languages are never patched in
    // JS: a main-world override disagrees with workers and the Accept-Language
    // header, a mismatch Cloudflare rejects. AGENT_BROWSER_LOCALE is applied
    // natively via Chrome's --accept-lang switch instead.
    let locale = locale.unwrap_or("en-US");
    let config_line = format!(
        r#"const __abStealth = {{ locale: "{}", languages: [], allowWebGLContextFallback: false, hideCanvas: {}, canvasSeed: {}, disableIframeProxy: {}, disableDevtoolShim: {} }};"#,
        locale,
        hide_canvas_enabled(),
        canvas_noise_seed(),
        disable_iframe_proxy_enabled(),
        disable_devtool_shim_enabled(),
    );

    // NB: this prefix MUST match the first line of stealth_scripts.js verbatim,
    // otherwise the fallback below prepends a SECOND `const __abStealth`
    // declaration and the whole script dies with a redeclaration SyntaxError.
    let body = if let Some(rest) = STEALTH_SCRIPTS_RAW.strip_prefix(
        r#"const __abStealth = { locale: "en-US", languages: ["en-US", "en"], allowWebGLContextFallback: false, hideCanvas: false, canvasSeed: 0, disableIframeProxy: false, disableDevtoolShim: false };"#,
    ) {
        format!("{}{}", config_line, rest)
    } else {
        format!("{}\n{}", config_line, STEALTH_SCRIPTS_RAW)
    };
    // The guard runs in the new document, where `location` is already the
    // frame's real URL. Rust can't decide this at attach time: an OOPIF
    // attaches before its navigation commits, with an empty URL.
    format!("if (!{CHALLENGE_FRAME_GUARD_JS}) {{\n{body}\n}}")
}

fn native_launch_script(hide_canvas: bool, devtool_shim: bool) -> String {
    if !hide_canvas && !devtool_shim {
        return String::new();
    }
    format!(
        "if (!{CHALLENGE_FRAME_GUARD_JS}) {{\nconst __abStealth = {{ hideCanvas: {hide_canvas}, canvasSeed: {}, disableDevtoolShim: {devtool_shim} }};\n{OPTIONAL_SCRIPTS}\n}}",
        canvas_noise_seed()
    )
}

/// True inside an anti-bot challenge frame (Cloudflare Turnstile / managed
/// challenge, hCaptcha, reCAPTCHA, DataDome, Arkose). Those frames
/// integrity-check their own runtime: with our patches evaluated into them,
/// Cloudflare's managed challenge spins forever. They keep only the native
/// overrides (e.g. Emulation.setAutomationOverride).
const CHALLENGE_FRAME_GUARD_JS: &str = r#"(function(){try{var h=String(location.hostname||'').toLowerCase(),p=String(location.pathname||'');return /(^|\.)(challenges\.cloudflare\.com|hcaptcha\.com|recaptcha\.net|captcha-delivery\.com|arkoselabs\.com|funcaptcha\.com)$/.test(h)||((h==='www.google.com'||h==='google.com')&&p.indexOf('/recaptcha/')===0)||p.indexOf('/cdn-cgi/challenge-platform/')!==-1}catch(e){return false}})()"#;

/// Whether canvas/audio fingerprint noise is opted into (FullLaunch only).
/// OFF by default: injecting noise is a deliberate "lie" that can itself be a
/// tell, so it's reserved for users who explicitly want it via
/// `AGENT_BROWSER_HIDE_CANVAS=1`.
fn hide_canvas_enabled() -> bool {
    std::env::var("AGENT_BROWSER_HIDE_CANVAS")
        .ok()
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// Whether to DROP the srcdoc-iframe `contentWindow` Proxy patch (FullLaunch).
/// That patch masks automation in srcdoc iframes, but the JS `Proxy` is itself a
/// fingerprintable tell (CreepJS `hasIframeProxy` → ~20% stealth). Off by default
/// (keep the patch); `AGENT_BROWSER_DISABLE_IFRAME_PROXY=1` drops it for a clean
/// 0% CreepJS at the cost of that niche srcdoc-iframe masking.
/// `AGENT_BROWSER_DISABLE_DEVTOOL_SHIM=1`: wrap querySelector so the
/// disable-devtool library's auto-start selector never matches. Off by
/// default (stealth first): the wrapper is a detectable non-native function.
fn disable_devtool_shim_enabled() -> bool {
    std::env::var("AGENT_BROWSER_DISABLE_DEVTOOL_SHIM")
        .ok()
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

fn disable_iframe_proxy_enabled() -> bool {
    std::env::var("AGENT_BROWSER_DISABLE_IFRAME_PROXY")
        .ok()
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// A per-process seed so canvas/audio noise is STABLE within a session (a real
/// device returns the same hash on repeated reads) but differs from the
/// headless-stable default. 0 is avoided so the JS can treat it as "unset".
fn canvas_noise_seed() -> u32 {
    use std::sync::OnceLock;
    static SEED: OnceLock<u32> = OnceLock::new();
    *SEED.get_or_init(|| {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0x9e3779b9);
        // mix the bits a little, then force non-zero
        let mixed = nanos ^ nanos.rotate_left(13).wrapping_mul(2654435761);
        mixed | 1
    })
}

/// Apply stealth patches to a browser session.
///
/// In `CdpAttach` mode (user's real Chrome): only removes `navigator.webdriver`.
/// Headed launches preserve native page/worker fingerprints. Explicit headless
/// launches retain compatibility patches, which do not guarantee undetectability.
pub async fn apply_stealth(
    client: &CdpClient,
    session_id: &str,
    mode: StealthMode,
    locale: Option<&str>,
) -> Result<(), String> {
    // First: disable the automation flag at the CDP protocol level.
    // This tells Chrome to natively set navigator.webdriver = false,
    // which is undetectable by lie-detection systems like CreepJS.
    // Falls back gracefully on older Chrome versions that don't support this.
    let _ = client
        .send_command(
            "Emulation.setAutomationOverride",
            Some(json!({ "enabled": false })),
            Some(session_id),
        )
        .await;

    let script = build_stealth_script(mode, locale);

    // Inject stealth scripts to run before page JS
    if !script.is_empty() || mode == StealthMode::CdpAttach {
        client
            .send_command(
                "Page.addScriptToEvaluateOnNewDocument",
                Some(json!({ "source": script })),
                Some(session_id),
            )
            .await?;
    }

    // In full launch mode, also override UA to remove HeadlessChrome marker
    if mode == StealthMode::FullLaunch {
        let ua = get_browser_user_agent(client, session_id).await;
        if let Some(ua) = ua {
            apply_headless_user_agent(client, session_id, &ua, locale).await?;
        }
    }

    if mode != StealthMode::CdpAttach {
        // Align the timezone for fresh launches when explicitly requested.
        // Headless/launched Chrome often reports UTC (or the host's zone), which
        // can contradict a proxy's geolocation or a spoofed locale.
        // `Emulation.setTimezoneOverride` is a NATIVE override — Intl.DateTimeFormat
        // and Date both follow it with no detectable JS lie. Opt-in only:
        //   AGENT_BROWSER_TIMEZONE=<IANA id>  -> use that zone (e.g. align to proxy)
        //   AGENT_BROWSER_TIMEZONE=auto       -> derive a default from the locale
        //   (unset)                           -> leave the real timezone untouched
        if let Some(tz) = resolve_timezone(locale) {
            let _ = client
                .send_command(
                    "Emulation.setTimezoneOverride",
                    Some(json!({ "timezoneId": tz })),
                    Some(session_id),
                )
                .await;
        }
    }

    Ok(())
}

/// Chrome `--accept-lang` list for a locale: `zh-CN` -> `zh-CN,zh`.
// This configures Chrome's preferences, not the exact navigator.languages
// result. Chrome's native language reduction may expose only the first entry
// in both pages and workers; do not disable it to force the expanded list.
pub fn accept_lang_list(locale: &str) -> Option<String> {
    let locale = locale.trim();
    if locale.is_empty() {
        return None;
    }
    Some(match locale.split_once('-') {
        Some((base, _)) if !base.is_empty() => format!("{locale},{base}"),
        _ => locale.to_string(),
    })
}

/// Resolve the timezone to emulate for a fresh-launch session, if any.
/// Controlled by `AGENT_BROWSER_TIMEZONE`: an explicit IANA id, or `auto` to
/// derive a sensible default from the locale. Returns `None` (leave the real
/// timezone) when unset, empty, or when `auto` can't map the locale.
fn resolve_timezone(locale: Option<&str>) -> Option<String> {
    let raw = std::env::var("AGENT_BROWSER_TIMEZONE").ok()?;
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.eq_ignore_ascii_case("auto") {
        return locale.and_then(locale_default_timezone).map(str::to_string);
    }
    Some(raw.to_string())
}

/// Best-effort IANA timezone for a locale. Used only for
/// `AGENT_BROWSER_TIMEZONE=auto`; unknown locales return `None` so the real
/// timezone is left untouched rather than guessing a wrong one.
fn locale_default_timezone(locale: &str) -> Option<&'static str> {
    let tz = match locale.to_ascii_lowercase().as_str() {
        "en-us" => "America/New_York",
        "en-ca" => "America/Toronto",
        "en-gb" => "Europe/London",
        "en-au" => "Australia/Sydney",
        "ja" | "ja-jp" => "Asia/Tokyo",
        "ko" | "ko-kr" => "Asia/Seoul",
        "zh-cn" | "zh-hans" | "zh-hans-cn" => "Asia/Shanghai",
        "zh-tw" | "zh-hant" | "zh-hant-tw" => "Asia/Taipei",
        "zh-hk" => "Asia/Hong_Kong",
        "de" | "de-de" => "Europe/Berlin",
        "fr" | "fr-fr" => "Europe/Paris",
        "es" | "es-es" => "Europe/Madrid",
        "it" | "it-it" => "Europe/Rome",
        "nl" | "nl-nl" => "Europe/Amsterdam",
        "pt-br" => "America/Sao_Paulo",
        "pt" | "pt-pt" => "Europe/Lisbon",
        "ru" | "ru-ru" => "Europe/Moscow",
        _ => return None,
    };
    Some(tz)
}

/// Apply only FullLaunch's existing UA compatibility rule, without installing
/// scripts or changing any other stealth setting. Callers supply a trusted UA.
pub async fn apply_headless_user_agent(
    client: &CdpClient,
    session_id: &str,
    user_agent: &str,
    locale: Option<&str>,
) -> Result<String, String> {
    let cleaned = user_agent.replace("HeadlessChrome", "Chrome");
    if cleaned != user_agent {
        let full = browser_full_version(client).await;
        let mut params = user_agent_override_params(&cleaned, full.as_deref());
        // Match the ordinary FullLaunch policy; do not invent a language.
        if let Some(languages) = locale.and_then(accept_lang_list) {
            params["acceptLanguage"] = json!(languages);
        }
        client
            .send_command(
                "Emulation.setUserAgentOverride",
                Some(params),
                Some(session_id),
            )
            .await?;
    }
    Ok(cleaned)
}

/// Get the browser's User-Agent string via CDP.
async fn get_browser_user_agent(client: &CdpClient, session_id: &str) -> Option<String> {
    let result = client
        .send_command(
            "Runtime.evaluate",
            Some(json!({ "expression": "navigator.userAgent", "returnByValue": true })),
            Some(session_id),
        )
        .await
        .ok()?;
    result
        .get("result")
        .and_then(|r| r.get("value"))
        .and_then(|v| v.as_str())
        .map(String::from)
}

/// Also run stealth script on the current page (for already-loaded pages after CDP attach).
pub async fn apply_stealth_to_current_page(
    client: &CdpClient,
    session_id: &str,
    mode: StealthMode,
    locale: Option<&str>,
) -> Result<(), String> {
    let script = build_stealth_script(mode, locale);
    if script.is_empty() {
        return Ok(());
    }
    client
        .send_command(
            "Runtime.evaluate",
            Some(json!({
                "expression": script,
                "returnByValue": true,
            })),
            Some(session_id),
        )
        .await?;
    Ok(())
}

/// Strip sourceURL comments from CDP expressions to avoid leaking
/// automation-framework identifiers in stack traces.
pub fn strip_source_url_labels(input: &str) -> String {
    // Remove //# sourceURL=... and //@ sourceURL=...
    let re_line = regex_lite::Regex::new(r"(?i)\n?\s*//[@#]\s*sourceURL=[^\n\r]*").unwrap();
    let output = re_line.replace_all(input, "");
    // Remove /*# sourceURL=...*/ block comments
    let re_block = regex_lite::Regex::new(r"(?is)\n?\s*/\*[@#]\s*sourceURL=[\s\S]*?\*/").unwrap();
    re_block.replace_all(&output, "").to_string()
}

/// The OS a user-agent string claims, as far as client hints care.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UaOs {
    MacOs,
    Windows,
    Linux,
    ChromeOs,
    Android,
    Iphone,
    Ipad,
}

fn ua_os(ua: &str) -> Option<UaOs> {
    // Order matters: Android UAs say "Linux", iPad/iPhone UAs say "Mac OS X".
    if ua.contains("iPad") {
        Some(UaOs::Ipad)
    } else if ua.contains("iPhone") || ua.contains("iPod") {
        Some(UaOs::Iphone)
    } else if ua.contains("Android") {
        Some(UaOs::Android)
    } else if ua.contains("CrOS") {
        Some(UaOs::ChromeOs)
    } else if ua.contains("Windows") {
        Some(UaOs::Windows)
    } else if ua.contains("Macintosh") || ua.contains("Mac OS X") {
        Some(UaOs::MacOs)
    } else if ua.contains("Linux") || ua.contains("X11") {
        Some(UaOs::Linux)
    } else {
        None
    }
}

fn host_os() -> UaOs {
    if cfg!(target_os = "macos") {
        UaOs::MacOs
    } else if cfg!(target_os = "windows") {
        UaOs::Windows
    } else {
        UaOs::Linux
    }
}

/// The legacy `navigator.platform` real browsers report for this OS (the
/// `platform` field of `Emulation.setUserAgentOverride`). Not the UA-CH
/// platform: Chrome reports `MacIntel` on macOS, never "macOS".
fn navigator_platform(os: UaOs) -> &'static str {
    match os {
        UaOs::MacOs => "MacIntel",
        UaOs::Windows => "Win32",
        UaOs::Linux | UaOs::ChromeOs => "Linux x86_64",
        UaOs::Android => "Linux armv81",
        UaOs::Iphone => "iPhone",
        UaOs::Ipad => "iPad",
    }
}

/// macOS product version of this machine ("26.5.2"), which is what real
/// Chrome reports as `platformVersion` there. Read once.
fn host_macos_version() -> Option<&'static str> {
    static VERSION: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    VERSION
        .get_or_init(|| {
            if !cfg!(target_os = "macos") {
                return None;
            }
            let out = std::process::Command::new("/usr/bin/sw_vers")
                .arg("-productVersion")
                .output()
                .ok()?;
            let raw = String::from_utf8(out.stdout).ok()?;
            let parts: Vec<&str> = raw.trim().split('.').collect();
            if parts.is_empty() || parts.iter().any(|p| p.parse::<u32>().is_err()) {
                return None;
            }
            let mut padded: Vec<&str> = parts.into_iter().take(3).collect();
            while padded.len() < 3 {
                padded.push("0");
            }
            Some(padded.join("."))
        })
        .as_deref()
}

/// `ua` with its `Chrome/<version>` replaced by the running browser's major
/// in reduced form (`Chrome/158.0.0.0`), so a device preset's UA does not
/// claim an engine older than the one answering feature checks.
pub fn ua_with_browser_major(ua: &str, browser_full_version: &str) -> String {
    let (Some(old), Some(major)) = (
        ua_token_version(ua, "Chrome/"),
        browser_full_version.split('.').next(),
    ) else {
        return ua.to_string();
    };
    ua.replacen(
        &format!("Chrome/{old}"),
        &format!("Chrome/{major}.0.0.0"),
        1,
    )
}

/// The version after `token` ("Chrome/" → "158.0.0.0").
fn ua_token_version<'a>(ua: &'a str, token: &str) -> Option<&'a str> {
    let rest = ua.split(token).nth(1)?;
    let version = rest
        .split(|c: char| c.is_whitespace() || c == ';' || c == ')')
        .next()?;
    (!version.is_empty() && version.split('.').all(|p| p.parse::<u32>().is_ok())).then_some(version)
}

/// Chromium's GREASE brand for a major version (user_agent_utils.cc
/// `GetGreasedUserAgentBrandVersion`, seed = major): Chrome 158 sends
/// "Not.A/Brand" version 24, matching a real Chrome 158.
fn greased_brand(seed: u32) -> (String, &'static str) {
    const CHARS: [&str; 11] = [" ", "(", ":", "-", ".", "/", ")", ";", "=", "?", "_"];
    const VERSIONS: [&str; 3] = ["8", "99", "24"];
    let n = CHARS.len() as u32;
    (
        format!(
            "Not{}A{}Brand",
            CHARS[(seed % n) as usize],
            CHARS[((seed + 1) % n) as usize]
        ),
        VERSIONS[(seed % 3) as usize],
    )
}

/// Brand lists in Chromium's seeded order (`ShuffleBrandList`): the GREASE
/// brand, Chromium and the product brand are placed by `seed % 6`.
fn brand_lists(
    seed: u32,
    chromium_full: &str,
    product: (&str, &str),
) -> (serde_json::Value, serde_json::Value) {
    const ORDERS: [[usize; 3]; 6] = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    let (grease, grease_major) = greased_brand(seed);
    let grease_full = format!("{grease_major}.0.0.0");
    let major = |v: &str| v.split('.').next().unwrap_or(v).to_string();
    let entries = [
        (grease.clone(), grease_major.to_string(), grease_full),
        (
            "Chromium".to_string(),
            major(chromium_full),
            chromium_full.to_string(),
        ),
        (
            product.0.to_string(),
            major(product.1),
            product.1.to_string(),
        ),
    ];
    let order = ORDERS[(seed % 6) as usize];
    let mut slots: [Option<&(String, String, String)>; 3] = [None; 3];
    for (entry, &slot) in entries.iter().zip(order.iter()) {
        slots[slot] = Some(entry);
    }
    let brands: Vec<_> = slots
        .iter()
        .flatten()
        .map(|(b, m, _)| json!({ "brand": b, "version": m }))
        .collect();
    let full: Vec<_> = slots
        .iter()
        .flatten()
        .map(|(b, _, f)| json!({ "brand": b, "version": f }))
        .collect();
    (json!(brands), json!(full))
}

/// Full `Emulation.setUserAgentOverride` parameters for `ua`.
///
/// A bare `{userAgent}` override leaves `navigator.platform`, `Sec-CH-UA-*`
/// and `navigator.userAgentData` describing the real browser (or empty), so a
/// mobile UA arrives with `Sec-CH-UA-Platform: "macOS"` — a classic
/// anti-detect tell. This derives all of them from the UA itself:
/// - `platform` (`navigator.platform`) for every UA whose OS is known;
/// - `userAgentMetadata` only for Chromium UAs (`Chrome/`), since Safari and
///   Firefox send no client hints. Brands follow Chromium's GREASE order for
///   the UA's major version, plus "Microsoft Edge" / "Opera" for `Edg/` and
///   `OPR/`.
///
/// `browser_full_version` is the running browser's full version ("158.0.8127.109",
/// from `Browser.getVersion`): when the UA has the same major with a reduced
/// version ("158.0.0.0"), the real full version is reported, as Chrome does.
/// When the UA's OS is the host's, the host's real OS version and CPU
/// architecture are used. An empty `ua` clears the override.
pub fn user_agent_override_params(
    ua: &str,
    browser_full_version: Option<&str>,
) -> serde_json::Value {
    let mut params = json!({ "userAgent": ua });
    if ua.is_empty() {
        return params;
    }
    let Some(os) = ua_os(ua) else {
        return params;
    };
    params["platform"] = json!(navigator_platform(os));

    let Some(chrome) = ua_token_version(ua, "Chrome/") else {
        return params;
    };
    if matches!(os, UaOs::Iphone | UaOs::Ipad) {
        // Chrome on iOS is WebKit: no client hints.
        return params;
    }
    let seed: u32 = chrome
        .split('.')
        .next()
        .and_then(|m| m.parse().ok())
        .unwrap_or(0);
    let chrome_full = match browser_full_version {
        Some(real)
            if real.split('.').next() == chrome.split('.').next() && chrome.ends_with(".0.0.0") =>
        {
            real.to_string()
        }
        _ => chrome.to_string(),
    };
    let product = if let Some(v) = ua_token_version(ua, "Edg/") {
        ("Microsoft Edge", v.to_string())
    } else if let Some(v) = ua_token_version(ua, "OPR/") {
        ("Opera", v.to_string())
    } else {
        ("Google Chrome", chrome_full.clone())
    };
    let (brands, full_version_list) = brand_lists(seed, &chrome_full, (product.0, &product.1));

    let same_os = os == host_os();
    let host_arm = cfg!(target_arch = "aarch64");
    let (platform, platform_version, architecture, bitness, model, mobile, form_factor) = match os {
        UaOs::Android => {
            let version = ua
                .split("Android ")
                .nth(1)
                .and_then(|r| r.split([';', ')']).next())
                .map(str::trim)
                .unwrap_or("");
            let model = ua
                .split("Android ")
                .nth(1)
                .and_then(|r| r.split(')').next())
                .and_then(|r| r.split(';').nth(1))
                .map(str::trim)
                .unwrap_or("");
            let mobile = ua.contains("Mobile");
            (
                "Android",
                version.to_string(),
                "",
                "",
                model.to_string(),
                mobile,
                if mobile { "Mobile" } else { "Tablet" },
            )
        }
        UaOs::MacOs => (
            "macOS",
            if same_os {
                host_macos_version().unwrap_or("15.0.0").to_string()
            } else {
                "15.0.0".to_string()
            },
            if same_os && !host_arm { "x86" } else { "arm" },
            "64",
            String::new(),
            false,
            "Desktop",
        ),
        UaOs::Windows => (
            "Windows",
            "10.0.0".to_string(),
            if same_os && host_arm { "arm" } else { "x86" },
            "64",
            String::new(),
            false,
            "Desktop",
        ),
        UaOs::ChromeOs => (
            "Chrome OS",
            ua_token_version(ua, "CrOS x86_64 ")
                .unwrap_or("")
                .to_string(),
            "x86",
            "64",
            String::new(),
            false,
            "Desktop",
        ),
        UaOs::Linux | UaOs::Iphone | UaOs::Ipad => (
            "Linux",
            String::new(),
            if same_os && host_arm { "arm" } else { "x86" },
            "64",
            String::new(),
            false,
            "Desktop",
        ),
    };
    params["userAgentMetadata"] = json!({
        "brands": brands,
        "fullVersionList": full_version_list,
        "fullVersion": chrome_full,
        "platform": platform,
        "platformVersion": platform_version,
        "architecture": architecture,
        "model": model,
        "mobile": mobile,
        "bitness": bitness,
        "wow64": false,
        "formFactors": [form_factor],
    });
    params
}

/// The running browser's full version ("158.0.8127.109") from
/// `Browser.getVersion`, or `None` where the connection does not allow it.
pub async fn browser_full_version(client: &CdpClient) -> Option<String> {
    let version = client
        .send_command("Browser.getVersion", None, None)
        .await
        .ok()?;
    let product = version.get("product")?.as_str()?;
    let full = product.rsplit('/').next()?;
    full.split('.')
        .all(|p| p.parse::<u32>().is_ok())
        .then(|| full.to_string())
}

/// Apply `ua` with matching `navigator.platform` and client hints (see
/// `user_agent_override_params`).
pub async fn set_user_agent_override(
    client: &CdpClient,
    session_id: &str,
    ua: &str,
) -> Result<serde_json::Value, String> {
    let full = if ua.is_empty() {
        None
    } else {
        browser_full_version(client).await
    };
    client
        .send_command(
            "Emulation.setUserAgentOverride",
            Some(user_agent_override_params(ua, full.as_deref())),
            Some(session_id),
        )
        .await
}

#[cfg(test)]
mod locale_tests {
    use super::{build_stealth_script, StealthMode};

    #[test]
    fn headed_defaults_preserve_native_page_and_worker_fingerprints() {
        assert!(super::native_launch_script(false, false).is_empty());
        for (canvas, shim) in [(true, false), (false, true), (true, true)] {
            let script = super::native_launch_script(canvas, shim);
            for property in [
                "hardwareConcurrency",
                "userAgentData",
                "outerWidth",
                "contentWindow",
                "getParameter",
            ] {
                assert!(
                    !script.contains(property),
                    "optional patches must not replace {property}"
                );
            }
            if let Ok(node) = which_node() {
                let out = std::process::Command::new(node)
                    .arg("-e")
                    .arg(format!("new Function({script:?})"))
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "{}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        }
    }

    #[test]
    fn challenge_frames_skip_js_patches() {
        // Evaluate the generated guard under node with a stubbed `location`.
        let Ok(node) = which_node() else { return };
        let guard = super::CHALLENGE_FRAME_GUARD_JS;
        for (url, expect) in [
            (
                "https://challenges.cloudflare.com/cdn-cgi/challenge-platform/h/b/turnstile/if",
                true,
            ),
            (
                "https://newassets.hcaptcha.com/captcha/v1/x/static/hcaptcha.html",
                true,
            ),
            ("https://www.google.com/recaptcha/api2/anchor?k=x", true),
            (
                "https://geo.captcha-delivery.com/captcha/?initialCid=x",
                true,
            ),
            ("https://www.google.com/maps/embed", false),
            ("https://js.stripe.com/v3/elements-inner", false),
            ("https://notcloudflare.com.evil.test/", false),
        ] {
            let src = format!("var location=new URL({url:?});console.log({guard})");
            let out = std::process::Command::new(&node)
                .arg("-e")
                .arg(src)
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim(),
                expect.to_string(),
                "{url}"
            );
        }
        // The whole payload must still parse once wrapped in the guard block.
        let script = build_stealth_script(StealthMode::FullLaunch, None);
        let out = std::process::Command::new(&node)
            .arg("-e")
            .arg(format!("new Function({:?})", script))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn which_node() -> Result<std::path::PathBuf, ()> {
        std::env::var_os("PATH")
            .and_then(|p| {
                std::env::split_paths(&p)
                    .map(|d| d.join("node"))
                    .find(|n| n.is_file())
            })
            .ok_or(())
    }

    #[test]
    fn cdp_languages_are_a_list_without_header_weights() {
        assert_eq!(
            super::accept_lang_list("zh-CN").as_deref(),
            Some("zh-CN,zh")
        );
        assert_eq!(super::accept_lang_list("en").as_deref(), Some("en"));
        assert_eq!(
            super::accept_lang_list("ja-JP").as_deref(),
            Some("ja-JP,ja")
        );
        assert_eq!(super::accept_lang_list(" "), None);
    }

    #[test]
    fn languages_are_never_patched_in_js() {
        for locale in [None, Some("ja-JP")] {
            let script = build_stealth_script(StealthMode::FullLaunch, locale);
            assert!(script.contains("languages: [], "));
            assert!(!script.contains("__abRedefineNavProto('languages'"));
        }
    }

    #[test]
    fn android_only_apis_are_not_faked() {
        let script = build_stealth_script(StealthMode::FullLaunch, None);
        for needle in [
            "downlinkMax",
            "ContentIndex",
            "ContactsManager",
            "NativeWorker",
        ] {
            // The explanatory comment names them; no code may define them.
            let code: String = script
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .collect();
            assert!(!code.contains(needle), "{needle} is faked again");
        }
    }
}

#[cfg(test)]
mod timezone_tests {
    use super::{locale_default_timezone, resolve_timezone};

    #[test]
    fn maps_common_locales_case_insensitively() {
        assert_eq!(locale_default_timezone("en-US"), Some("America/New_York"));
        assert_eq!(locale_default_timezone("ja-JP"), Some("Asia/Tokyo"));
        assert_eq!(locale_default_timezone("zh-CN"), Some("Asia/Shanghai"));
        assert_eq!(locale_default_timezone("ZH-TW"), Some("Asia/Taipei"));
        assert_eq!(locale_default_timezone("ja"), Some("Asia/Tokyo"));
    }

    #[test]
    fn unknown_locale_returns_none() {
        assert_eq!(locale_default_timezone("xx-YY"), None);
        assert_eq!(locale_default_timezone(""), None);
    }

    #[test]
    fn resolve_timezone_honors_env() {
        // Serialized via a single test to avoid cross-test env races on this key.
        std::env::remove_var("AGENT_BROWSER_TIMEZONE");
        assert_eq!(resolve_timezone(Some("en-US")), None);

        std::env::set_var("AGENT_BROWSER_TIMEZONE", "Europe/Berlin");
        assert_eq!(resolve_timezone(None), Some("Europe/Berlin".to_string()));

        std::env::set_var("AGENT_BROWSER_TIMEZONE", "  ");
        assert_eq!(resolve_timezone(Some("en-US")), None);

        std::env::set_var("AGENT_BROWSER_TIMEZONE", "auto");
        assert_eq!(
            resolve_timezone(Some("ja-JP")),
            Some("Asia/Tokyo".to_string())
        );
        assert_eq!(resolve_timezone(Some("xx-YY")), None);
        assert_eq!(resolve_timezone(None), None);

        std::env::remove_var("AGENT_BROWSER_TIMEZONE");
    }
}

#[cfg(test)]
mod ua_override_tests {
    use super::{greased_brand, ua_with_browser_major, user_agent_override_params};
    use serde_json::json;

    const MAC_158: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Safari/537.36";

    #[test]
    fn grease_matches_real_chrome_158() {
        // Measured on Google Chrome 158.0.8127.109 (build, 2026-12-10):
        // brands [Chromium 158, Not.A/Brand 24, Google Chrome 158].
        assert_eq!(greased_brand(158), ("Not.A/Brand".to_string(), "24"));
        let p = user_agent_override_params(MAC_158, Some("158.0.8127.109"));
        let m = &p["userAgentMetadata"];
        assert_eq!(
            m["brands"],
            json!([
                {"brand":"Chromium","version":"158"},
                {"brand":"Not.A/Brand","version":"24"},
                {"brand":"Google Chrome","version":"158"},
            ])
        );
        assert_eq!(
            m["fullVersionList"],
            json!([
                {"brand":"Chromium","version":"158.0.8127.109"},
                {"brand":"Not.A/Brand","version":"24.0.0.0"},
                {"brand":"Google Chrome","version":"158.0.8127.109"},
            ])
        );
        assert_eq!(m["fullVersion"], "158.0.8127.109");
        assert_eq!(m["platform"], "macOS");
        assert_eq!(m["mobile"], false);
        assert_eq!(p["platform"], "MacIntel");
    }

    #[test]
    fn android_ua_reports_android_mobile() {
        let ua = "Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Mobile Safari/537.36";
        let p = user_agent_override_params(ua, Some("158.0.8127.109"));
        let m = &p["userAgentMetadata"];
        assert_eq!(p["platform"], "Linux armv81");
        assert_eq!(m["platform"], "Android");
        assert_eq!(m["platformVersion"], "15");
        assert_eq!(m["model"], "Pixel 9");
        assert_eq!(m["mobile"], true);
        assert_eq!(m["formFactors"], json!(["Mobile"]));
        assert_eq!(m["architecture"], "");
    }

    #[test]
    fn safari_and_ios_send_platform_but_no_client_hints() {
        let iphone = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1";
        let p = user_agent_override_params(iphone, Some("158.0.8127.109"));
        assert_eq!(p["platform"], "iPhone");
        assert!(p.get("userAgentMetadata").is_none());
        let crios = "Mozilla/5.0 (iPad; CPU OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) CriOS/158.0.0.0 Mobile/15E148 Safari/604.1";
        let p = user_agent_override_params(crios, None);
        assert_eq!(p["platform"], "iPad");
        assert!(p.get("userAgentMetadata").is_none());
    }

    #[test]
    fn edge_windows_ua() {
        let ua = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/157.0.0.0 Safari/537.36 Edg/157.0.3456.7";
        let p = user_agent_override_params(ua, Some("158.0.8127.109"));
        let m = &p["userAgentMetadata"];
        assert_eq!(p["platform"], "Win32");
        assert_eq!(m["platform"], "Windows");
        // Different major from the running browser: the UA's version is kept.
        assert_eq!(m["fullVersion"], "157.0.0.0");
        let brands: Vec<&str> = m["brands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["brand"].as_str().unwrap())
            .collect();
        assert!(brands.contains(&"Microsoft Edge"));
        assert!(brands.contains(&"Chromium"));
        assert_eq!(brands.len(), 3);
    }

    #[test]
    fn empty_and_unknown_uas() {
        assert_eq!(
            user_agent_override_params("", None),
            json!({"userAgent":""})
        );
        assert_eq!(
            user_agent_override_params("curl/8.0", None),
            json!({"userAgent":"curl/8.0"})
        );
    }

    #[test]
    fn device_presets_take_the_browser_major() {
        let ua = "Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Mobile Safari/537.36";
        assert_eq!(
            ua_with_browser_major(ua, "158.0.8127.109"),
            ua.replace("Chrome/130.0.0.0", "Chrome/158.0.0.0")
        );
        let safari =
            "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) Version/18.0 Safari/604.1";
        assert_eq!(ua_with_browser_major(safari, "158.0.8127.109"), safari);
    }
}
