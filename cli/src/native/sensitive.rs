//! Fields whose value must not be printed by default (#372).
//!
//! `snapshot` and `get value` used to print whatever a field held, so a card
//! number or CVV typed into Stripe Elements landed verbatim in the agent's
//! transcript. A field counts as sensitive when its DOM says so
//! (`type=password`, an `autocomplete` token for card data, passwords or
//! one-time codes, or a telling `name`/`id`) or, when the DOM cannot be read,
//! when its accessible name does. Callers print [`masked`] instead of the value
//! unless the caller passed `--reveal-values`.

use serde_json::{json, Value};

use super::cdp::client::CdpClient;

/// `autocomplete` tokens for values that must stay out of the transcript.
pub(crate) const SENSITIVE_AUTOCOMPLETE: &[&str] = &[
    "cc-number",
    "cc-csc",
    "cc-exp",
    "cc-exp-month",
    "cc-exp-year",
    "current-password",
    "new-password",
    "one-time-code",
];

/// Lowercased substrings of a `name` / `id` attribute that mark a sensitive field.
pub(crate) const SENSITIVE_IDENTIFIERS: &[&str] = &[
    "cardnumber",
    "card-number",
    "card_number",
    "ccnumber",
    "cc-number",
    "cc_number",
    "cvc",
    "cvv",
    "csc",
    "securitycode",
    "security-code",
    "security_code",
    "password",
    "passwd",
    "passcode",
    "otp",
    "one-time-code",
    "exp-date",
    "expdate",
    "expiry",
    "expiration",
];

/// Lowercased substrings of an accessible name that mark a sensitive field.
pub(crate) const SENSITIVE_NAMES: &[&str] = &[
    "card number",
    "credit card",
    "debit card",
    "security code",
    "cvc",
    "cvv",
    "csc",
    "expiration",
    "expiry",
    "password",
    "passcode",
    "one-time code",
    "one time code",
    "verification code",
    "卡号",
    "信用卡",
    "安全码",
    "有效期",
    "密码",
    "验证码",
    "口令",
];

tokio::task_local! {
    /// Set for the whole of a command that carries a secret (`fill
    /// --from-env`): every field counts as sensitive while it runs, so the
    /// value cannot surface in a fill error, a read-back, or the `--observe`
    /// snapshot of a field that does not look like a password.
    pub static SECRET_COMMAND: bool;
}

/// Whether the running command carries a secret.
pub fn secret_command() -> bool {
    SECRET_COMMAND.try_with(|v| *v).unwrap_or(false)
}

/// What to print in place of a sensitive value.
pub fn masked(value: &str) -> String {
    format!("<filled {} chars>", value.chars().count())
}

/// Whether an accessible name marks the field as sensitive.
pub fn sensitive_by_name(name: &str) -> bool {
    if secret_command() {
        return true;
    }
    let n = name.to_lowercase();
    SENSITIVE_NAMES.iter().any(|s| n.contains(s)) || has_word(&n, "pin")
}

/// Whether a selector, locator, label or field name written by an agent
/// names a sensitive field. The agent panel uses this to mask what a `fill`
/// or `type` tool call entered, with the same lists the DOM checks use.
pub(crate) fn sensitive_reference(text: &str) -> bool {
    let t = text.to_lowercase();
    SENSITIVE_IDENTIFIERS.iter().any(|s| t.contains(s))
        || SENSITIVE_NAMES.iter().any(|s| t.contains(s))
        || SENSITIVE_AUTOCOMPLETE.iter().any(|s| t.contains(s))
        || has_word(&t, "pin")
}

fn has_word(haystack: &str, word: &str) -> bool {
    haystack
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| w == word)
}

/// Whether DOM attributes (a flat `[name, value, name, value, ...]` list, as
/// CDP returns them) mark the field as sensitive.
pub fn sensitive_by_attributes(attrs: &[String]) -> bool {
    for pair in attrs.chunks(2) {
        let [key, value] = pair else { continue };
        let value = value.to_lowercase();
        match key.as_str() {
            "type" if value == "password" => return true,
            "autocomplete" => {
                // The token list may carry section-/shipping prefixes.
                if value
                    .split_whitespace()
                    .any(|t| SENSITIVE_AUTOCOMPLETE.contains(&t))
                {
                    return true;
                }
            }
            "name" | "id" | "data-elements-stable-field-name" => {
                if SENSITIVE_IDENTIFIERS.iter().any(|s| value.contains(s)) {
                    return true;
                }
            }
            "aria-label" | "placeholder" | "title" if sensitive_by_name(&value) => return true,
            _ => {}
        }
    }
    false
}

/// Decide for one element: its DOM attributes when they can be read, plus its
/// accessible name.
pub async fn is_sensitive_node(
    client: &CdpClient,
    session_id: &str,
    backend_node_id: i64,
    accessible_name: &str,
) -> bool {
    if sensitive_by_name(accessible_name) {
        return true;
    }
    describe_is_sensitive(
        client,
        session_id,
        json!({ "backendNodeId": backend_node_id }),
    )
    .await
}

/// [`is_sensitive_node`] for an element already resolved to a remote object.
/// Judges the element a read or fill actually touches (the input inside a
/// wrapper, via [`EDITABLE_ATTRIBUTES_JS`]), and masks when that cannot be
/// read (deny by default).
pub async fn is_sensitive_object(client: &CdpClient, session_id: &str, object_id: &str) -> bool {
    if secret_command() {
        return true;
    }
    let result: Result<Value, String> = client
        .send_command(
            "Runtime.callFunctionOn",
            Some(json!({
                "functionDeclaration": EDITABLE_ATTRIBUTES_JS,
                "objectId": object_id,
                "returnByValue": true,
            })),
            Some(session_id),
        )
        .await;
    let attrs: Option<Vec<String>> = result.ok().and_then(|r| {
        if r.get("exceptionDetails").is_some() {
            return None;
        }
        r.pointer("/result/value")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(str::to_string))
                    .collect()
            })
    });
    match attrs {
        Some(attrs) => sensitive_by_attributes(&attrs),
        None => true,
    }
}

async fn describe_is_sensitive(client: &CdpClient, session_id: &str, target: Value) -> bool {
    if secret_command() {
        return true;
    }
    let described: Result<Value, String> = client
        .send_command("DOM.describeNode", Some(target), Some(session_id))
        .await;
    // Deny by default: a node that cannot be inspected (it re-rendered away
    // between the AX read and now) might be the card field, so it is masked.
    let Ok(described) = described else {
        return true;
    };
    let attrs: Vec<String> = described
        .pointer("/node/attributes")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|s| s.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    sensitive_by_attributes(&attrs)
}

/// JS run on the element `get value` was given. It picks the same editable
/// element `READ_EDITABLE_VALUE_TEMPLATE` reads (the element itself, or the
/// first input/textarea/select/contenteditable inside it) and returns its
/// attributes as a flat `[name, value, ...]` list, so a password inside a
/// wrapper is judged by the password field, not by the wrapper (#372).
pub const EDITABLE_ATTRIBUTES_JS: &str = r#"function() {
    let el = this;
    const editable = n => n && (n.tagName === 'INPUT' || n.tagName === 'TEXTAREA'
        || n.tagName === 'SELECT' || n.isContentEditable);
    if (!editable(el) && el.querySelector) {
        const inner = el.querySelector('input, textarea, select, [contenteditable]');
        if (inner) el = inner;
    }
    const out = [];
    for (const k of ['type', 'autocomplete', 'name', 'id', 'aria-label', 'placeholder', 'title',
                     'data-elements-stable-field-name']) {
        const v = el.getAttribute && el.getAttribute(k);
        if (v != null) out.push(k, String(v));
    }
    return out;
}"#;

/// Replace each of `secrets` in every string of `value` (not keys) with its
/// masked form, including the JSON- and Rust-escaped spellings an error may
/// quote it in. Works on the tree, so a short secret cannot corrupt the
/// document.
pub fn scrub_value(value: &mut Value, secrets: &[String]) {
    match value {
        Value::String(s) => *s = scrub_text(s, secrets),
        Value::Array(items) => items.iter_mut().for_each(|v| scrub_value(v, secrets)),
        Value::Object(map) => map.values_mut().for_each(|v| scrub_value(v, secrets)),
        _ => {}
    }
}

/// [`scrub_value`] for a plain string. Every secret is looked for in the
/// original text before any is replaced: masked one after another, a secret
/// inside another (a username inside the password) would change the text so
/// that the other no longer matches, and the rest of it would stay in view.
/// Matches that overlap are masked together, as one span.
pub fn scrub_text(text: &str, secrets: &[String]) -> String {
    let mut spans: Vec<(usize, usize, String)> = Vec::new();
    for secret in secrets.iter().filter(|s| !s.is_empty()) {
        let mask = masked(secret);
        let json = serde_json::to_string(secret).unwrap_or_default();
        let debug = format!("{secret:?}");
        let forms = [
            json.trim_matches('"'),
            debug.trim_matches('"'),
            secret.as_str(),
        ];
        for (i, form) in forms.iter().enumerate() {
            // The spellings are often the same; one search each is enough.
            if form.is_empty() || forms[..i].contains(form) {
                continue;
            }
            for start in occurrences(text, form) {
                spans.push((start, start + form.len(), mask.clone()));
            }
        }
    }
    if spans.is_empty() {
        return text.to_string();
    }
    // By position, the longer match first, so one inside another is skipped.
    spans.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut next = 0;
    while next < spans.len() {
        let (start, mut end, first_mask) = spans[next].clone();
        next += 1;
        let mut extended = false;
        while next < spans.len() && spans[next].0 < end {
            if spans[next].1 > end {
                end = spans[next].1;
                extended = true;
            }
            next += 1;
        }
        let mask = if extended {
            masked(&text[start..end])
        } else {
            first_mask
        };
        out.push_str(&text[copied..start]);
        out.push_str(&mask);
        copied = end;
    }
    out.push_str(&text[copied..]);
    out
}

/// Where `needle` starts in `haystack`: every occurrence, also those that
/// overlap, found in time linear in both (Knuth-Morris-Pratt). A search that
/// starts again after each match compares a long, repetitive secret anew at
/// each of its occurrences. The search runs on bytes; a match starts and ends
/// on a character boundary, since in UTF-8 a character's first byte is never
/// another character's continuation byte.
fn occurrences(haystack: &str, needle: &str) -> Vec<usize> {
    let (text, pattern) = (haystack.as_bytes(), needle.as_bytes());
    if pattern.is_empty() || pattern.len() > text.len() {
        return Vec::new();
    }
    // border[i]: the length of the longest proper prefix of pattern[..=i]
    // that is also its suffix.
    let mut border = vec![0usize; pattern.len()];
    let mut k = 0;
    for (i, &byte) in pattern.iter().enumerate().skip(1) {
        while k > 0 && byte != pattern[k] {
            k = border[k - 1];
        }
        if byte == pattern[k] {
            k += 1;
        }
        border[i] = k;
    }
    let mut starts = Vec::new();
    let mut k = 0;
    for (i, &byte) in text.iter().enumerate() {
        while k > 0 && byte != pattern[k] {
            k = border[k - 1];
        }
        if byte == pattern[k] {
            k += 1;
        }
        if k == pattern.len() {
            starts.push(i + 1 - k);
            k = border[k - 1];
        }
    }
    starts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attrs(pairs: &[(&str, &str)]) -> Vec<String> {
        pairs
            .iter()
            .flat_map(|(k, v)| [k.to_string(), v.to_string()])
            .collect()
    }

    #[test]
    fn stripe_elements_fields_are_sensitive() {
        // Attributes as Stripe's card iframe renders them.
        assert!(sensitive_by_attributes(&attrs(&[
            ("name", "cardnumber"),
            ("autocomplete", "cc-number")
        ])));
        assert!(sensitive_by_attributes(&attrs(&[
            ("name", "cvc"),
            ("autocomplete", "cc-csc")
        ])));
        assert!(sensitive_by_attributes(&attrs(&[
            ("name", "exp-date"),
            ("autocomplete", "cc-exp")
        ])));
        assert!(sensitive_by_attributes(&attrs(&[(
            "autocomplete",
            "section-pay billing cc-number"
        )])));
    }

    #[test]
    fn passwords_and_codes_are_sensitive() {
        assert!(sensitive_by_attributes(&attrs(&[("type", "password")])));
        assert!(sensitive_by_attributes(&attrs(&[(
            "autocomplete",
            "one-time-code"
        )])));
        assert!(sensitive_by_attributes(&attrs(&[("id", "login-passwd")])));
        assert!(sensitive_by_attributes(&attrs(&[(
            "placeholder",
            "MM / YY 有效期"
        )])));
        assert!(sensitive_by_attributes(&attrs(&[(
            "aria-label",
            "Credit or debit card number"
        )])));
    }

    #[test]
    fn ordinary_fields_are_not() {
        assert!(!sensitive_by_attributes(&attrs(&[
            ("type", "text"),
            ("name", "email"),
            ("autocomplete", "email")
        ])));
        assert!(!sensitive_by_attributes(&attrs(&[
            ("name", "postal"),
            ("autocomplete", "postal-code")
        ])));
        assert!(!sensitive_by_attributes(&attrs(&[(
            "autocomplete",
            "cc-name"
        )])));
    }

    #[test]
    fn names_decide_when_the_dom_cannot() {
        assert!(sensitive_by_name("Card number"));
        assert!(sensitive_by_name("Security code"));
        assert!(sensitive_by_name("Expiration date"));
        assert!(sensitive_by_name("请输入密码"));
        assert!(sensitive_by_name("短信验证码"));
        assert!(sensitive_by_name("PIN"));
        assert!(!sensitive_by_name("Pinterest handle"));
        assert!(!sensitive_by_name("Email"));
        assert!(!sensitive_by_name("Full name"));
    }

    #[test]
    fn masked_counts_characters_not_bytes() {
        assert_eq!(masked("4242 4242 4242 4242"), "<filled 19 chars>");
        assert_eq!(masked("密码"), "<filled 2 chars>");
    }

    #[test]
    fn scrubbing_catches_escaped_spellings_and_keeps_the_document_valid() {
        let secret = "pa\"ss\\word";
        let mut v = serde_json::json!({
            "error": format!("read back {:?} after writing {:?}", "x", secret),
            "n": 1,
            "list": [secret],
        });
        scrub_value(&mut v, &[secret.to_string()]);
        let text = v.to_string();
        assert!(!text.contains("pa\\\"ss"), "{text}");
        assert!(text.contains("<filled 10 chars>"), "{text}");
        assert_eq!(v["n"], 1);
        // A one-letter secret must not touch keys or break the document.
        let mut w = serde_json::json!({ "data": { "note": "n" } });
        scrub_value(&mut w, &["n".to_string()]);
        assert!(w.get("data").is_some());
        assert_eq!(w["data"]["note"], "<filled 1 chars>");
    }

    /// A secret inside another (a username inside the password) is masked
    /// with the other, and two that overlap are masked as one span, in either
    /// order.
    #[test]
    fn overlapping_secrets_are_masked_in_either_order() {
        let both = |a: &str, b: &str| [a.to_string(), b.to_string()];
        for secrets in [
            both("alice", "alice-private-x"),
            both("alice-private-x", "alice"),
        ] {
            assert_eq!(
                scrub_text("Password alice-private-x for alice", &secrets),
                "Password <filled 15 chars> for <filled 5 chars>",
                "{secrets:?}"
            );
        }
        for secrets in [both("abc123", "123xyz"), both("123xyz", "abc123")] {
            assert_eq!(
                scrub_text("token abc123xyz end", &secrets),
                "token <filled 9 chars> end",
                "{secrets:?}"
            );
        }
    }

    /// Two occurrences of one secret that overlap are masked over both;
    /// separate occurrences keep the secret's own mask.
    #[test]
    fn overlapping_occurrences_of_one_secret_are_masked_together() {
        let secret = ["XlongpasswordX".to_string()];
        assert_eq!(
            scrub_text("seen XlongpasswordXlongpasswordX here", &secret),
            "seen <filled 27 chars> here"
        );
        assert_eq!(
            scrub_text("XlongpasswordX and XlongpasswordX", &secret),
            "<filled 14 chars> and <filled 14 chars>"
        );
        // A secret of multi-byte characters.
        assert_eq!(
            scrub_text(
                "seen \u{e9}\u{e9}\u{e9} here",
                &["\u{e9}\u{e9}".to_string()]
            ),
            "seen <filled 3 chars> here"
        );
    }

    /// A long secret that repeats itself, in a text that repeats it too, has
    /// an occurrence at almost every position. Finding them all must not
    /// compare the secret anew at each one: at these lengths that took
    /// seconds.
    #[test]
    fn a_long_repetitive_secret_is_masked_in_linear_time() {
        let secret = ["a".repeat(32_768)];
        let text = "a".repeat(65_536);
        let started = std::time::Instant::now();
        let scrubbed = scrub_text(&text, &secret);
        let took = started.elapsed();
        assert_eq!(scrubbed, "<filled 65536 chars>");
        assert!(took < std::time::Duration::from_secs(2), "took {took:?}");
    }

    #[tokio::test]
    async fn a_secret_command_makes_every_field_sensitive() {
        assert!(!sensitive_by_name("Email"));
        let inside = SECRET_COMMAND
            .scope(true, async { sensitive_by_name("Email") })
            .await;
        assert!(inside);
    }
}
