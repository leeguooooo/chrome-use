//! Human-readable name for a session's Chrome tab group.
//!
//! A session can store its own name. Once it joins a project group, the
//! project title takes precedence and setting a name also renames that group.
//! Clearing a session's name leaves the shared title in place.
//!
//! Safe to rename because the group title is **presentation only**: the
//! extension's `groupIdByName` is a local cache inside `groupTabInto`, and tab
//! ownership is tracked by target id, not by group. Verified before building
//! this, not assumed.
//!
//! Lives in a `<session>.title` sidecar beside `<session>.owner`, so it
//! survives the daemon being recycled for idleness mid-task.

use crate::connection::get_socket_dir;
use std::path::PathBuf;

/// Chrome renders roughly this much of a group title before eliding it, and a
/// title is a label rather than a description. Longer input is cut rather than
/// rejected: the caller's intent is clear, and failing here would be pedantry.
pub const MAX_TITLE_CHARS: usize = 60;

pub fn title_path(session: &str) -> PathBuf {
    get_socket_dir().join(format!("{session}.title"))
}

/// Normalise a requested title into what Chrome will actually show.
///
/// Returns `None` for anything that would render as a blank tab group, so the
/// caller falls back to the session id rather than displaying an empty label
/// the user cannot associate with anything.
pub fn sanitize_title(raw: &str) -> Option<String> {
    // A tab group title is a single line; embedded newlines and control
    // characters come from copy-paste accidents and would corrupt the sidecar's
    // one-line format.
    let flattened: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = flattened.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let truncated: String = collapsed.chars().take(MAX_TITLE_CHARS).collect();
    Some(truncated)
}

/// Put in front of every group title so the user can tell our groups from
/// their own at a glance now that agent tabs share their window. A tab group
/// title is text-only, so a character stands in for an icon; a monochrome one
/// takes the group's colour instead of adding its own.
pub const GROUP_MARK: &str = "✦";

/// The label to put on this session's tab group, starting with
/// [`GROUP_MARK`]: its project group's title when it has one (every session
/// of the project shares that group), otherwise the chosen title, otherwise
/// the session id.
pub fn display_name(session: &str) -> String {
    let label = crate::group_lifecycle::group_title(session)
        .or_else(|| title_of(session))
        .unwrap_or_else(|| session.to_string());
    with_mark(&label)
}

/// A title the user already started with the mark keeps a single one. The
/// label is cut to make room, so the result stays within the length cap.
fn with_mark(label: &str) -> String {
    if label.starts_with(GROUP_MARK) {
        return label.to_string();
    }
    let room = MAX_TITLE_CHARS - 1 - GROUP_MARK.chars().count();
    let label: String = label.chars().take(room).collect();
    format!("{GROUP_MARK} {}", label.trim_end())
}

pub fn title_of(session: &str) -> Option<String> {
    let raw = std::fs::read_to_string(title_path(session)).ok()?;
    sanitize_title(&raw)
}

pub fn set_title(session: &str, raw: &str) -> Result<String, String> {
    let title = sanitize_title(raw)
        .ok_or_else(|| "a session name needs at least one visible character".to_string())?;
    let path = title_path(session);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    std::fs::write(&path, &title).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    // In a project group the name is the group's, shared by its sessions.
    crate::group_lifecycle::set_group_title(session, &title)?;
    Ok(title)
}

/// Remove only the session's own name. Another session may have renamed
/// the project in the meantime.
pub fn clear_title(session: &str) -> Result<(), String> {
    let path = title_path(session);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("cannot remove {}: {e}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An emoji-prefixed task name is the whole point; multi-byte characters
    /// must survive both the length cap and the round trip.
    #[test]
    fn keeps_emoji_and_cjk() {
        assert_eq!(
            sanitize_title("🔎 查快递单号").as_deref(),
            Some("🔎 查快递单号")
        );
    }

    /// The cap counts characters, not bytes: cutting a 3-byte character in half
    /// would put invalid UTF-8 on the tab strip.
    #[test]
    fn truncates_by_characters_not_bytes() {
        let long = "查".repeat(MAX_TITLE_CHARS + 20);
        let out = sanitize_title(&long).unwrap();
        assert_eq!(out.chars().count(), MAX_TITLE_CHARS);
        assert!(out.chars().all(|c| c == '查'));
    }

    /// A pasted title carrying a newline would corrupt the one-line sidecar and
    /// render as a mangled label.
    #[test]
    fn flattens_newlines_and_collapses_runs_of_space() {
        assert_eq!(
            sanitize_title("book\na  flight\t now").as_deref(),
            Some("book a flight now")
        );
    }

    /// Whitespace-only input would leave an unreadable blank group, so it is
    /// not a title — the caller falls back to the session id.
    #[test]
    fn blank_input_is_not_a_title() {
        for raw in ["", "   ", "\n\t "] {
            assert_eq!(sanitize_title(raw), None, "{raw:?}");
        }
    }

    /// With no title set, the group keeps the session id. Silently showing an
    /// empty label would be worse than showing the routing key.
    #[test]
    fn display_name_falls_back_to_the_session_id() {
        let session = "no-such-session-for-title-test";
        clear_title(session).unwrap();
        assert_eq!(display_name(session), format!("✦ {session}"));
    }

    /// Every group we create starts with the mark, once — also when the
    /// user's own title already starts with it.
    #[test]
    fn group_label_starts_with_a_single_mark() {
        let session = "chrome-use-title-mark-test";
        set_title(session, "✦ 查快递").unwrap();
        assert_eq!(display_name(session), "✦ 查快递");
        clear_title(session).unwrap();
    }

    /// A title at the length cap still gets the mark, inside the cap.
    #[test]
    fn a_long_title_keeps_the_mark_within_the_cap() {
        let label = with_mark(&"查".repeat(MAX_TITLE_CHARS));
        assert!(label.starts_with("✦ "), "{label}");
        assert_eq!(label.chars().count(), MAX_TITLE_CHARS);
    }

    /// Without a project group, clearing restores the session id.
    #[test]
    fn clearing_restores_the_session_id_as_the_label() {
        let session = "chrome-use-title-clear-test";
        set_title(session, "🔎 old task").unwrap();
        assert_eq!(display_name(session), "✦ 🔎 old task");
        clear_title(session).unwrap();
        assert_eq!(title_of(session), None);
        assert_eq!(display_name(session), format!("✦ {session}"));
    }

    /// A label must survive the stale-file cleanup that runs whenever a daemon
    /// is found missing or old — including on a session's very first command.
    ///
    /// Regression: `session name` wrote the sidecar, then its own best-effort
    /// rename went through `send_command`, which reached that cleanup and
    /// deleted the file before the success line printed. Setting a name
    /// reported ✓ and left nothing behind.
    #[test]
    fn a_label_survives_stale_file_cleanup() {
        let session = "chrome-use-title-survives-cleanup-test";
        set_title(session, "🔎 keep me").unwrap();
        crate::connection::cleanup_stale_files(session);
        assert_eq!(
            title_of(session).as_deref(),
            Some("🔎 keep me"),
            "cleanup must not discard a label the user chose"
        );
        clear_title(session).unwrap();
    }

    /// Round trip through the sidecar, including the emoji, because that is the
    /// path the daemon reads on every tab it creates.
    #[test]
    fn set_then_read_round_trips() {
        let session = "chrome-use-title-round-trip-test";
        let stored = set_title(session, "  🔎  查快递单号 \n").unwrap();
        assert_eq!(stored, "🔎 查快递单号");
        assert_eq!(title_of(session).as_deref(), Some("🔎 查快递单号"));
        assert_eq!(display_name(session), "✦ 🔎 查快递单号");
        clear_title(session).unwrap();
        assert_eq!(title_of(session), None);
    }
}
