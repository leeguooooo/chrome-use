//! Native browser dialogs the DevTools Protocol cannot see.
//!
//! CDP exposes JavaScript dialogs (`alert`, `confirm`, `prompt`,
//! `beforeunload`) as `Page.javascriptDialogOpening`. Chrome's native
//! dialogs have no CDP surface at all: the TLS client-certificate picker
//! emits no event, the tab stays `status: loading`, and CDP commands time
//! out while the picker blocks the handshake. Observed on macOS 2026-12:
//! the picker is a standalone on-screen window ("Select a certificate",
//! localized titles exist) owned by the browser process pid, a regular
//! window in the CG window list, not a sheet and not in the DOM.
//!
//! This module bridges it in two layers, both loaded with `dlopen` the
//! same way [`super::focus_restore`] does:
//!
//! - Detection ([`detect`]) via `CGWindowListCopyWindowInfo` over ALL
//!   windows of the browser pid (a picker sitting on a Space the display
//!   is not showing is still listed there, with `onScreen: false`), matched
//!   case-insensitively against localized picker titles. Needs no
//!   permission and works on a locked screen.
//! - Acting ([`inspect`], [`select`], [`dismiss`]) via the Accessibility
//!   API (`AXUIElementCreateApplication`, `AXUIElementCopyAttributeValue`,
//!   `AXUIElementPerformAction`), gated on `AXIsProcessTrusted`. When
//!   untrusted the result says so instead of pretending: rows stay empty
//!   and a warning names the fallback.
//!
//! macOS is the only supported platform for now; elsewhere every entry
//! point degrades to `None` / `SUPPORTED == false` rather than guessing.
//!
//! Title matching, row extraction and the JSON payloads are plain
//! functions over plain structs, unit-tested without a live Chrome.

use serde_json::{json, Value};

/// Whether this platform has native dialog support at all. Detection is
/// macOS-only for now (the window list bridge); Windows detection via
/// `EnumWindows`/`GetWindowText` is a later change.
pub const SUPPORTED: bool = cfg!(target_os = "macos");

// ---------------------------------------------------------------------------
// Data types
// ---------------------------------------------------------------------------

/// Window bounds in points, as the CG window list reports them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DialogBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl DialogBounds {
    /// The JSON shape shared by `dialog status` (`nativeDialog.bounds`) and
    /// the `dialog cert` payloads.
    pub fn to_json(self) -> Value {
        json!({ "x": self.x, "y": self.y, "width": self.width, "height": self.height })
    }
}

/// A detected native dialog window owned by the browser process.
///
/// `owner_pid` is the browser pid whose window list contained it; it is
/// used to open the Accessibility tree for acting, and deliberately not
/// serialized (callers pin the pid, the payload does not need it).
#[derive(Debug, Clone, PartialEq)]
pub struct NativeDialog {
    pub owner_pid: u32,
    pub title: String,
    pub window_id: u32,
    pub bounds: DialogBounds,
    /// Whether the window is on a Space the display is currently showing.
    /// Reported, never filtered on: a picker on another Space still owns
    /// the blocked handshake.
    pub on_screen: bool,
    /// False when the dialog was discovered via the AX-only fallback (no
    /// Screen Recording permission), so `windowId`, `bounds`, and `onScreen`
    /// were not observed from Core Graphics and serialize as `null`.
    pub cg_metadata_available: bool,
}

impl NativeDialog {
    /// The `nativeDialog` JSON object: `{title, windowId, bounds, onScreen}`.
    pub fn to_json(&self) -> Value {
        if self.cg_metadata_available {
            json!({
                "title": self.title,
                "windowId": self.window_id,
                "bounds": self.bounds.to_json(),
                "onScreen": self.on_screen,
            })
        } else {
            json!({
                "title": self.title,
                "windowId": Value::Null,
                "bounds": Value::Null,
                "onScreen": Value::Null,
            })
        }
    }
}

/// One window of the CG window list, before title matching.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowInfo {
    pub owner_pid: u32,
    pub window_id: u32,
    pub name: String,
    pub bounds: DialogBounds,
    pub on_screen: bool,
    /// Whether `bounds` was readable: an unreadable record defaults to zero
    /// and must not pass for a real window rectangle in ownership scans.
    pub bounds_readable: bool,
}

/// An owned `AXUIElementRef` handle on macOS (retained on creation and
/// clone, released on drop), or a null (`0`) placeholder in unit tests and
/// on non-macOS targets.
#[derive(Debug, PartialEq, Eq)]
pub struct AxHandle(usize);

impl AxHandle {
    /// A null handle (no underlying AX element; used in unit tests).
    pub const fn null() -> Self {
        Self(0)
    }

    pub const fn as_raw(&self) -> usize {
        self.0
    }
}

impl Clone for AxHandle {
    fn clone(&self) -> Self {
        if self.0 != 0 {
            platform::retain(self.0);
        }
        Self(self.0)
    }
}

impl Drop for AxHandle {
    fn drop(&mut self) {
        if self.0 != 0 {
            platform::release(self.0);
        }
    }
}

/// A node of the picker's Accessibility tree, materialized so the pure
/// extraction and matching functions below can run over it (and be
/// unit-tested) without a live Chrome.
#[derive(Debug, Clone, PartialEq)]
pub struct AxNode {
    pub role: String,
    /// Title, falling back to value then description, whichever is non-empty.
    pub label: String,
    /// `AXSelected`, when the attribute is readable at all.
    pub selected: Option<bool>,
    pub children: Vec<AxNode>,
    pub handle: AxHandle,
}

/// One certificate row of the picker.
///
/// `detail` holds the row's secondary column text (for example the Issuer
/// column) when Chrome exposes more than one column, so two identities
/// sharing a Subject can be told apart. `None` when the picker shows a
/// single column or the extra column is empty.
#[derive(Debug, Clone, PartialEq)]
pub struct CertRow {
    pub name: String,
    pub detail: Option<String>,
    pub role: String,
    pub selected: Option<bool>,
    pub handle: AxHandle,
}

/// One button of the picker (Cancel, OK, Select).
#[derive(Debug, Clone, PartialEq)]
pub struct ButtonInfo {
    pub label: String,
    pub handle: AxHandle,
}

// ---------------------------------------------------------------------------
// Title matching (pure)
// ---------------------------------------------------------------------------

/// Lowercase phrases that identify a localized TLS certificate picker
/// title. Keep phrases specific enough that normal browser tabs mentioning
/// "certificate" / "certificado" / "zertifikat" do not falsely match.
pub const PICKER_TITLE_MARKERS: &[&str] = &[
    "select a certificate",
    "zertifikat auswählen",
    "seleccionar certificado",
    "seleccionar un certificado",
    "sélectionner un certificat",
    "seleziona un certificato",
];

/// Maximum window dimensions (in points) for a native certificate picker.
/// Observed pickers are ~544x310; capping at 1200x900 prevents a full
/// browser window whose page title happens to contain a marker phrase from
/// being mistaken for a picker when no dialog is open.
const MAX_PICKER_WIDTH: f64 = 1200.0;
const MAX_PICKER_HEIGHT: f64 = 900.0;

/// Whether a window name matches a localized certificate picker title.
/// Exact case-insensitive match (after trimming) against [`PICKER_TITLE_MARKERS`]
/// so normal browser tabs whose page title happens to mention certificates
/// (e.g. "Select a certificate - Docs" at 800x600) do not falsely match.
pub fn matches_picker_title(name: &str) -> bool {
    let lower = name.trim().to_lowercase();
    PICKER_TITLE_MARKERS.contains(&lower.as_str())
}

/// All dialog-sized windows of `pid` that match a localized picker title.
/// Filters out full-size browser windows via [`MAX_PICKER_WIDTH`] /
/// [`MAX_PICKER_HEIGHT`]. The `on_screen` flag is reported on the result,
/// never used to filter.
pub fn find_dialogs_in(windows: &[WindowInfo], pid: u32) -> Vec<WindowInfo> {
    windows
        .iter()
        .filter(|w| {
            w.owner_pid == pid
                && matches_picker_title(&w.name)
                && w.bounds.width <= MAX_PICKER_WIDTH
                && w.bounds.height <= MAX_PICKER_HEIGHT
        })
        .cloned()
        .collect()
}

/// Within the windows of one browser pid, find the smallest matching
/// certificate picker window.
pub fn find_dialog_in(windows: &[WindowInfo], pid: u32) -> Option<WindowInfo> {
    find_dialogs_in(windows, pid).into_iter().min_by(|a, b| {
        (a.bounds.width * a.bounds.height).total_cmp(&(b.bounds.width * b.bounds.height))
    })
}

// ---------------------------------------------------------------------------
// Row and button extraction (pure)
// ---------------------------------------------------------------------------

/// Selectable roles that represent a certificate row. Standalone
/// `AXStaticText` is intentionally excluded so dialog prompts, column
/// headers, and detail panes are not collected as certificate rows; text
/// inside an `AXRow` or `AXRadioButton` is resolved via [`first_label`].
pub const ROW_ROLES: &[&str] = &["axrow", "axcell", "axradiobutton"];

/// Roles that carry a picker button.
pub const BUTTON_ROLES: &[&str] = &["axbutton"];

/// Roles that represent table headers, skipped so column header rows are
/// never reported as selectable certificates.
const HEADER_ROLES: &[&str] = &["axheader", "axcolumnheader"];

/// Localized table header labels that Chrome's certificate picker places in
/// the first `AXRow` of its `AXTable` (e.g. "Subject" on macOS). Filtered out
/// so `index: 0` is always the first actual certificate.
const ROW_HEADER_LABELS: &[&str] = &[
    "subject",
    "asunto",
    "antragsteller",
    "objet",
    "oggetto",
    "issuer",
    "emisor",
    "aussteller",
];

/// Labels that confirm a selection (localized across the supported picker
/// languages).
pub const CONFIRM_LABELS: &[&str] = &[
    "ok",
    "select",
    "auswählen",
    "aceptar",
    "seleccionar",
    "sélectionner",
    "seleziona",
];

/// Labels that cancel the picker (localized across the supported picker
/// languages).
pub const CANCEL_LABELS: &[&str] = &["cancel", "abbrechen", "cancelar", "annuler", "annulla"];

/// Maximum depth of the Accessibility subtree walk, so a pathological
/// tree cannot run the daemon's thread away.
const MAX_TREE_DEPTH: u32 = 32;

/// First non-empty trimmed label on `node` or its non-button descendants.
/// On macOS `NSTableView` / Chrome Views `AXTable`, `AXRow` often has an
/// empty title/value while the certificate name lives on a child `AXCell`
/// or `AXStaticText`.
fn first_label(node: &AxNode) -> Option<String> {
    let trimmed = node.label.trim();
    if !trimmed.is_empty() {
        return Some(trimmed.to_string());
    }
    for child in &node.children {
        if BUTTON_ROLES.contains(&child.role.to_lowercase().as_str()) {
            continue;
        }
        if let Some(label) = first_label(child) {
            return Some(label);
        }
    }
    None
}

/// Collect certificate rows and buttons from a materialized AX tree in
/// document order.
///
/// A node whose (lowercased) role is in [`ROW_ROLES`] with a non-empty
/// label (direct or on a descendant) contributes a row with that node's
/// handle and does not recurse into its cells; nodes inside [`BUTTON_ROLES`]
/// contribute buttons and never rows. Distinct rows that share a Subject
/// display name are preserved, with their secondary column text (Issuer) as
/// [`CertRow::detail`] when Chrome exposes it, so callers can still
/// distinguish them by index or identifier.
fn collect(tree: &AxNode) -> (Vec<CertRow>, Vec<ButtonInfo>) {
    let mut rows = Vec::new();
    let mut buttons = Vec::new();
    walk(tree, &mut rows, &mut buttons);
    (rows, buttons)
}

/// The visible labels of one row, in column order: the direct `AXCell`
/// children of an `AXRow`, falling back to [`first_label`] when the row has
/// no cells (for example a bare `AXRadioButton`). Keeping every column label
/// lets the caller expose a secondary identifier (Issuer) for rows that share
/// a Subject.
fn row_labels(node: &AxNode) -> Vec<String> {
    if node.role.eq_ignore_ascii_case("axrow") {
        let cells: Vec<String> = node
            .children
            .iter()
            .filter(|c| c.role.eq_ignore_ascii_case("axcell"))
            .filter_map(first_label)
            .collect();
        if !cells.is_empty() {
            return cells;
        }
    }
    first_label(node).into_iter().collect()
}

fn walk(node: &AxNode, rows: &mut Vec<CertRow>, buttons: &mut Vec<ButtonInfo>) {
    let role = node.role.to_lowercase();
    if HEADER_ROLES.contains(&role.as_str()) {
        return;
    }
    if BUTTON_ROLES.contains(&role.as_str()) {
        if let Some(label) = first_label(node) {
            buttons.push(ButtonInfo {
                label,
                handle: node.handle.clone(),
            });
        }
        // A button's own subtree (icon, label text) is not row material.
        return;
    }
    if ROW_ROLES.contains(&role.as_str()) {
        // Column headers ("Subject", "Issuer", ...) contribute no row; the
        // first remaining label is the row name and the rest, joined, is the
        // secondary identifier.
        let labels = row_labels(node);
        let names: Vec<&String> = labels
            .iter()
            .filter(|l| !ROW_HEADER_LABELS.contains(&l.to_lowercase().as_str()))
            .collect();
        if let Some(name) = names.first() {
            rows.push(CertRow {
                name: name.to_string(),
                detail: if names.len() > 1 {
                    Some(
                        names[1..]
                            .iter()
                            .map(|s| s.as_str())
                            .collect::<Vec<_>>()
                            .join(" / "),
                    )
                } else {
                    None
                },
                role: node.role.clone(),
                selected: node.selected,
                handle: node.handle.clone(),
            });
            // Keep the row/radio-button handle as the selectable target and
            // avoid emitting duplicate rows for its cells or static text.
            return;
        }
    }
    for child in &node.children {
        walk(child, rows, buttons);
    }
}

/// Whether a tree holds web content (`AXWebArea`). Chrome draws the
/// certificate picker with native views; a browser window whose page sets
/// its title to "Select a certificate" matches by title alone, and its tab
/// strip and page buttons would read as rows and OK.
pub fn has_web_content(node: &AxNode) -> bool {
    node.role.eq_ignore_ascii_case("AXWebArea") || node.children.iter().any(has_web_content)
}

/// Rows of a picker tree, in document order. See [`collect`].
pub fn extract_rows(tree: &AxNode) -> Vec<CertRow> {
    collect(tree).0
}

/// Buttons of a picker tree, in document order. See [`collect`].
pub fn extract_buttons(tree: &AxNode) -> Vec<ButtonInfo> {
    collect(tree).1
}

/// Resolve a `dialog cert select` target to a row index: a plain index
/// ("0") into the rows, or a unique certificate name matched
/// case-insensitively against the row names. Refuses with a clear error when
/// nothing matches or when a name matches multiple distinct rows.
///
/// `index_selectable` says whether a verified CG window ID exists for the
/// picker, so the duplicate-name refusal can point at the selection path
/// that works: index selection needs the window ID (Screen Recording), while
/// the name path works without it as long as the name is unique.
pub fn find_row(rows: &[CertRow], target: &str, index_selectable: bool) -> Result<usize, String> {
    let format_rows = || {
        rows.iter()
            .enumerate()
            .map(|(i, r)| format!("{i}: {}", r.name))
            .collect::<Vec<_>>()
            .join("; ")
    };
    if let Ok(index) = target.trim().parse::<usize>() {
        return rows.get(index).map(|_| index).ok_or_else(|| {
            format!(
                "Certificate row index {index} out of range. Rows: {}",
                format_rows()
            )
        });
    }
    let lower = target.trim().to_lowercase();
    let matches: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| r.name.to_lowercase() == lower)
        .map(|(i, _)| i)
        .collect();
    match matches.as_slice() {
        [only] => Ok(*only),
        [] => Err(format!(
            "No certificate row matches \"{target}\". Rows: {}",
            format_rows()
        )),
        many => {
            let indices = many
                .iter()
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            let guidance = if index_selectable {
                "Select by index instead.".to_string()
            } else {
                "Index selection needs a verified CG windowId: grant Screen Recording \
                 (System Settings > Privacy & Security > Screen Recording), re-run \
                 `dialog cert`, then select by index, or answer in Chrome's native UI."
                    .to_string()
            };
            Err(format!(
                "Multiple certificate rows match \"{target}\" (indices: {indices}). {guidance} Rows: {}",
                format_rows()
            ))
        }
    }
}

/// The first button whose label is a confirm label ("OK" / "Select").
pub fn find_confirm_button(buttons: &[ButtonInfo]) -> Option<usize> {
    buttons
        .iter()
        .position(|b| CONFIRM_LABELS.contains(&b.label.trim().to_lowercase().as_str()))
}

/// The first button whose label is a cancel label.
pub fn find_cancel_button(buttons: &[ButtonInfo]) -> Option<usize> {
    buttons
        .iter()
        .position(|b| CANCEL_LABELS.contains(&b.label.trim().to_lowercase().as_str()))
}

// ---------------------------------------------------------------------------
// JSON payloads (pure)
// ---------------------------------------------------------------------------

/// The `dialog cert` payload: the detected dialog, the rows with index,
/// name, secondary identifier (`detail`, null when Chrome exposes only one
/// column) and selected state (null when not readable), the buttons, and the
/// Accessibility trust state. `rows`/`buttons` are `None` when the picker
/// was not read (untrusted AX), which the payload then says with
/// `accessibilityTrusted: false` plus a warning instead of an empty list
/// that would read as "no certificates".
///
/// `open` reports whether a picker is open, which is not the same as one
/// picker being identified: when Accessibility finds several pickers but no
/// single one can be pinned, [`handle_cert_dialog`] passes `Some(true)` with
/// `dialog: None`, so the payload says `open: true` next to the ambiguity
/// warning instead of contradicting itself with `open: false`. A completed
/// scan that finds no picker passes `Some(false)`; a state that could not be
/// verified (failed window scan or unreadable Accessibility tree) passes
/// `None`, which the payload emits as JSON null. `open` is serialized
/// independently of the dialog metadata, so a detected dialog with an
/// unverified open state reports `dialog` next to `open: null`.
pub fn cert_payload(
    dialog: Option<&NativeDialog>,
    open: Option<bool>,
    rows: Option<&[CertRow]>,
    buttons: Option<&[ButtonInfo]>,
    trusted: Option<bool>,
    warning: Option<&str>,
) -> Value {
    let mut obj = json!({ "kind": "cert" });
    if let Some(dialog) = dialog {
        obj["dialog"] = dialog.to_json();
    }
    // `open` is serialized independently of the dialog metadata: a caller can
    // report a detected dialog with an unverified open state (null).
    obj["open"] = json!(open);
    if let Some(trusted) = trusted {
        obj["accessibilityTrusted"] = json!(trusted);
    }
    if let Some(rows) = rows {
        obj["rows"] = json!(rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                json!({
                    "index": index,
                    "name": row.name,
                    "detail": row.detail,
                    "selected": row.selected,
                })
            })
            .collect::<Vec<_>>());
    }
    if let Some(buttons) = buttons {
        obj["buttons"] = json!(buttons.iter().map(|b| b.label.clone()).collect::<Vec<_>>());
    }
    if let Some(warning) = warning {
        obj["warning"] = json!(warning);
    }
    obj
}

/// The result payload of `dialog cert select` / `dialog cert dismiss`.
/// `dialogClosed` is verified by re-reading the window list after the
/// press, never assumed from the press succeeding.
pub fn press_payload(
    action: &str,
    dialog: &NativeDialog,
    target: Option<&str>,
    button: Option<&str>,
    dialog_closed: bool,
    warning: Option<&str>,
) -> Value {
    let mut obj = json!({
        "kind": "certPress",
        "action": action,
        "open": true,
        "dialog": dialog.to_json(),
        "dialogClosed": dialog_closed,
    });
    if let Some(target) = target {
        obj["row"] = json!(target);
    }
    if let Some(button) = button {
        obj["button"] = json!(button);
    }
    if let Some(warning) = warning {
        obj["warning"] = json!(warning);
    }
    obj
}

/// The sentence the relay-timeout diagnostics append when a native dialog
/// explains the hang.
pub fn blocking_note(dialog: &NativeDialog) -> String {
    if !dialog.cg_metadata_available {
        return format!(
            "A native dialog is blocking the page: \"{}\" (detected via Accessibility; \
             CG window metadata unavailable). While it is open the tab stays loading and \
             every CDP command times out. List its rows with `dialog cert`, answer with \
             `dialog cert select <name>` or `dialog cert dismiss`.",
            dialog.title
        );
    }
    format!(
        "A native dialog is blocking the page: \"{}\" (window {}, {}). \
         While it is open the tab stays loading and every CDP command times \
         out. List its rows with `dialog cert`, answer with \
         `dialog cert select <index|name>` or `dialog cert dismiss`.",
        dialog.title,
        dialog.window_id,
        if dialog.on_screen {
            "on screen"
        } else {
            "on another Space"
        },
    )
}

/// The sentence the relay-timeout diagnostics append when multiple native
/// pickers are open simultaneously (refusing to guess which one belongs to
/// the hung tab). `window_ids` may be empty when the pickers are only known
/// through Accessibility, in which case the note omits the id list.
pub fn ambiguous_blocking_note(window_ids: &[u32]) -> String {
    let ids = window_ids
        .iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let ids_clause = if ids.is_empty() {
        String::new()
    } else {
        format!(" (windowIds: {ids})")
    };
    format!(
        "Multiple native certificate pickers are open{ids_clause}; \
         while a picker is open the tab stays loading and CDP commands time out. \
         Close extra pickers before running `dialog cert select` or `dialog cert dismiss`."
    )
}

/// Result of looking up a picker window in a PID's Accessibility tree.
pub enum AxLookup {
    Found(AxNode),
    /// The tree was read and no window matched: a confirmed no-match.
    NotFound,
    Ambiguous,
    /// The tree could not be read at all (bridge missing, `AXWindows`
    /// unreadable or empty, e.g. locked screen): never proof of absence.
    Unavailable,
}

// ---------------------------------------------------------------------------
// Platform bridge
// ---------------------------------------------------------------------------

/// Detection and the AX bridge. macOS implements them; every other
/// platform returns `None` / `false` so callers degrade to "not
/// supported" instead of a silent empty result.
#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::ffi::{c_char, c_void, CStr};
    use std::sync::OnceLock;

    type CfRef = *const c_void;

    /// `kCFStringEncodingUTF8`.
    const UTF8: u32 = 0x0800_0100;
    /// `kCFNumberFloat64Type`. CFNumberGetValue converts any stored
    /// numeric type to Double, so integer fields read through this type.
    const CF_FLOAT64: i32 = 13;
    /// `kCGWindowListOptionAll`: every window of the session, including
    /// windows on Spaces the display is not showing.
    const CG_ALL_WINDOWS: u32 = 0;
    /// `kCGNullWindowID`.
    const CG_NULL_WINDOW: u32 = 0;
    /// `AXErrorSuccess`.
    const AX_SUCCESS: i32 = 0;

    struct Api {
        cg_window_list_copy_window_info: unsafe extern "C" fn(u32, u32) -> CfRef,
        cf_array_get_count: unsafe extern "C" fn(CfRef) -> isize,
        cf_array_get_value_at_index: unsafe extern "C" fn(CfRef, isize) -> CfRef,
        cf_dictionary_get_value: unsafe extern "C" fn(CfRef, CfRef) -> CfRef,
        cf_string_create_with_c_string: unsafe extern "C" fn(CfRef, *const c_char, u32) -> CfRef,
        cf_string_get_c_string: unsafe extern "C" fn(CfRef, *mut c_char, isize, u32) -> u8,
        cf_number_get_value: unsafe extern "C" fn(CfRef, i32, *mut c_void) -> u8,
        cf_boolean_get_value: unsafe extern "C" fn(CfRef) -> u8,
        cf_get_type_id: unsafe extern "C" fn(CfRef) -> usize,
        cf_string_get_type_id: unsafe extern "C" fn() -> usize,
        cf_number_get_type_id: unsafe extern "C" fn() -> usize,
        cf_boolean_get_type_id: unsafe extern "C" fn() -> usize,
        cf_array_get_type_id: unsafe extern "C" fn() -> usize,
        cf_dictionary_get_type_id: unsafe extern "C" fn() -> usize,
        cf_retain: unsafe extern "C" fn(CfRef) -> CfRef,
        cf_release: unsafe extern "C" fn(CfRef),
        cf_boolean_true: usize,
        ax_is_process_trusted: unsafe extern "C" fn() -> u8,
        ax_ui_element_create_application: unsafe extern "C" fn(i32) -> CfRef,
        ax_ui_element_copy_attribute_value: unsafe extern "C" fn(CfRef, CfRef, *mut CfRef) -> i32,
        ax_ui_element_set_attribute_value: unsafe extern "C" fn(CfRef, CfRef, CfRef) -> i32,
        ax_ui_element_perform_action: unsafe extern "C" fn(CfRef, CfRef) -> i32,
        ax_ui_element_get_window: unsafe extern "C" fn(CfRef, *mut u32) -> i32,
    }

    fn api() -> Option<&'static Api> {
        static API: OnceLock<Option<Api>> = OnceLock::new();
        API.get_or_init(|| unsafe { load() }).as_ref()
    }

    /// SAFETY: fixed system framework paths and symbol names, same pattern
    /// as `focus_restore.rs` and `focus_recovery/macos_probe.rs`.
    unsafe fn load() -> Option<Api> {
        for lib in [
            c"/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation",
            c"/System/Library/Frameworks/ApplicationServices.framework/ApplicationServices",
        ] {
            if libc::dlopen(lib.as_ptr(), libc::RTLD_LAZY | libc::RTLD_GLOBAL).is_null() {
                return None;
            }
        }
        let sym = |name: &CStr| {
            let p = libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr());
            (!p.is_null()).then_some(p)
        };
        macro_rules! f {
            ($name:literal, $signature:ty) => {
                std::mem::transmute::<*mut c_void, $signature>(sym($name)?)
            };
        }
        Some(Api {
            cg_window_list_copy_window_info: f!(
                c"CGWindowListCopyWindowInfo",
                unsafe extern "C" fn(u32, u32) -> CfRef
            ),
            cf_array_get_count: f!(c"CFArrayGetCount", unsafe extern "C" fn(CfRef) -> isize),
            cf_array_get_value_at_index: f!(
                c"CFArrayGetValueAtIndex",
                unsafe extern "C" fn(CfRef, isize) -> CfRef
            ),
            cf_dictionary_get_value: f!(
                c"CFDictionaryGetValue",
                unsafe extern "C" fn(CfRef, CfRef) -> CfRef
            ),
            cf_string_create_with_c_string: f!(
                c"CFStringCreateWithCString",
                unsafe extern "C" fn(CfRef, *const c_char, u32) -> CfRef
            ),
            cf_string_get_c_string: f!(
                c"CFStringGetCString",
                unsafe extern "C" fn(CfRef, *mut c_char, isize, u32) -> u8
            ),
            cf_number_get_value: f!(
                c"CFNumberGetValue",
                unsafe extern "C" fn(CfRef, i32, *mut c_void) -> u8
            ),
            cf_boolean_get_value: f!(c"CFBooleanGetValue", unsafe extern "C" fn(CfRef) -> u8),
            cf_get_type_id: f!(c"CFGetTypeID", unsafe extern "C" fn(CfRef) -> usize),
            cf_string_get_type_id: f!(c"CFStringGetTypeID", unsafe extern "C" fn() -> usize),
            cf_number_get_type_id: f!(c"CFNumberGetTypeID", unsafe extern "C" fn() -> usize),
            cf_boolean_get_type_id: f!(c"CFBooleanGetTypeID", unsafe extern "C" fn() -> usize),
            cf_array_get_type_id: f!(c"CFArrayGetTypeID", unsafe extern "C" fn() -> usize),
            cf_dictionary_get_type_id: f!(
                c"CFDictionaryGetTypeID",
                unsafe extern "C" fn() -> usize
            ),
            cf_retain: f!(c"CFRetain", unsafe extern "C" fn(CfRef) -> CfRef),
            cf_release: f!(c"CFRelease", unsafe extern "C" fn(CfRef)),
            cf_boolean_true: {
                let p = sym(c"kCFBooleanTrue")?;
                let val = *(p as *const CfRef);
                if val.is_null() {
                    return None;
                }
                val as usize
            },
            ax_is_process_trusted: f!(c"AXIsProcessTrusted", unsafe extern "C" fn() -> u8),
            ax_ui_element_create_application: f!(
                c"AXUIElementCreateApplication",
                unsafe extern "C" fn(i32) -> CfRef
            ),
            ax_ui_element_copy_attribute_value: f!(
                c"AXUIElementCopyAttributeValue",
                unsafe extern "C" fn(CfRef, CfRef, *mut CfRef) -> i32
            ),
            ax_ui_element_set_attribute_value: f!(
                c"AXUIElementSetAttributeValue",
                unsafe extern "C" fn(CfRef, CfRef, CfRef) -> i32
            ),
            ax_ui_element_perform_action: f!(
                c"AXUIElementPerformAction",
                unsafe extern "C" fn(CfRef, CfRef) -> i32
            ),
            ax_ui_element_get_window: f!(
                c"_AXUIElementGetWindow",
                unsafe extern "C" fn(CfRef, *mut u32) -> i32
            ),
        })
    }

    pub fn retain(handle: usize) {
        if handle == 0 {
            return;
        }
        if let Some(a) = api() {
            unsafe {
                (a.cf_retain)(handle as CfRef);
            }
        }
    }

    pub fn release(handle: usize) {
        if handle == 0 {
            return;
        }
        if let Some(a) = api() {
            unsafe {
                (a.cf_release)(handle as CfRef);
            }
        }
    }

    /// Retain a borrowed `AXUIElementRef` into an owned [`AxHandle`].
    unsafe fn retain_borrowed(a: &Api, raw: CfRef) -> AxHandle {
        if raw.is_null() {
            return AxHandle::null();
        }
        (a.cf_retain)(raw);
        AxHandle(raw as usize)
    }

    /// A new CFString from a C literal, or null. Caller releases.
    /// SAFETY: literal CStr, fixed UTF-8 encoding.
    unsafe fn cf_str(a: &Api, name: &CStr) -> CfRef {
        (a.cf_string_create_with_c_string)(std::ptr::null(), name.as_ptr(), UTF8)
    }

    /// The value of a CFDictionary key, type-checked, or null. Not
    /// retained: the dictionary keeps it alive (CFDictionaryGetValue
    /// semantics).
    /// SAFETY: `dict` must be a CFDictionary of the checked type.
    unsafe fn dict_value(a: &Api, dict: CfRef, key: &CStr, type_id: usize) -> CfRef {
        let k = cf_str(a, key);
        if k.is_null() {
            return std::ptr::null();
        }
        let value = (a.cf_dictionary_get_value)(dict, k);
        (a.cf_release)(k);
        if !value.is_null() && (a.cf_get_type_id)(value) == type_id {
            value
        } else {
            std::ptr::null()
        }
    }

    /// A CFString as a Rust String, or `None`. Type-checked so polymorphic
    /// attributes like `AXValue` (which may be a CFNumber or CFBoolean)
    /// return `None` instead of crashing `CFStringGetCString`. The string
    /// is BORROWED: the caller owns the reference and releases it.
    unsafe fn cf_to_string(a: &Api, s: CfRef) -> Option<String> {
        if s.is_null() || (a.cf_get_type_id)(s) != (a.cf_string_get_type_id)() {
            return None;
        }
        let mut buf = [0 as c_char; 1024];
        let ok = (a.cf_string_get_c_string)(s, buf.as_mut_ptr(), buf.len() as isize, UTF8) != 0;
        ok.then(|| CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned())
    }

    /// A CFNumber as f64. SAFETY: `n` must be a CFNumber.
    unsafe fn cf_number(a: &Api, n: CfRef, ty: i32, out: &mut f64) -> bool {
        !n.is_null() && (a.cf_number_get_value)(n, ty, out as *mut f64 as *mut c_void) != 0
    }

    /// Every window of the session as [`WindowInfo`], for `pid` only.
    /// Returns `None` when the CG window list call failed or could not load.
    /// SAFETY: fixed C signatures and CF ownership rules (copy + release).
    fn list_windows(pid: u32) -> Option<Vec<WindowInfo>> {
        let a = api()?;
        unsafe {
            let list = (a.cg_window_list_copy_window_info)(CG_ALL_WINDOWS, CG_NULL_WINDOW);
            if list.is_null() {
                return None;
            }
            let count = (a.cf_array_get_count)(list);
            let string_id = (a.cf_string_get_type_id)();
            let number_id = (a.cf_number_get_type_id)();
            let boolean_id = (a.cf_boolean_get_type_id)();
            let dictionary_id = (a.cf_dictionary_get_type_id)();
            let mut windows = Vec::new();
            for i in 0..count {
                let dict = (a.cf_array_get_value_at_index)(list, i);
                if dict.is_null() || (a.cf_get_type_id)(dict) != dictionary_id {
                    continue;
                }
                let owner = dict_value(a, dict, c"kCGWindowOwnerPID", number_id);
                let mut owner_f = 0.0;
                // Request the Double type: CFNumberGetValue converts the
                // stored integer, and the destination buffer is an f64. A
                // SInt32 request would write 4 bytes into the f64 storage
                // and read the pair back as a denormal, so every window
                // would fail the owner check.
                if !cf_number(a, owner, CF_FLOAT64, &mut owner_f) || owner_f as u32 != pid {
                    continue;
                }
                let number = dict_value(a, dict, c"kCGWindowNumber", number_id);
                let mut number_f = 0.0;
                let window_id = if cf_number(a, number, CF_FLOAT64, &mut number_f) {
                    number_f as u32
                } else {
                    0
                };
                let name_value = dict_value(a, dict, c"kCGWindowName", string_id);
                let name = cf_to_string(a, name_value).unwrap_or_default();
                let bounds_dict = dict_value(a, dict, c"kCGWindowBounds", dictionary_id);
                let mut bounds = DialogBounds {
                    x: 0.0,
                    y: 0.0,
                    width: 0.0,
                    height: 0.0,
                };
                // An unreadable bounds record defaults to zero; ownership
                // scans must fail closed on it instead of trusting the zero.
                let mut bounds_readable = !bounds_dict.is_null();
                if !bounds_dict.is_null() {
                    // The bounds dictionary maps "X", "Y", "Width",
                    // "Height" to numbers.
                    for (key, field) in [
                        (c"X", &mut bounds.x),
                        (c"Y", &mut bounds.y),
                        (c"Width", &mut bounds.width),
                        (c"Height", &mut bounds.height),
                    ] {
                        let value = dict_value(a, bounds_dict, key, number_id);
                        if !cf_number(a, value, CF_FLOAT64, field) {
                            bounds_readable = false;
                        }
                    }
                }
                let onscreen = dict_value(a, dict, c"kCGWindowIsOnscreen", boolean_id);
                let on_screen = !onscreen.is_null() && (a.cf_boolean_get_value)(onscreen) != 0;
                windows.push(WindowInfo {
                    owner_pid: pid,
                    window_id,
                    name,
                    bounds,
                    on_screen,
                    bounds_readable,
                });
            }
            (a.cf_release)(list);
            Some(windows)
        }
    }

    /// Result of scanning one PID's CGWindowList.
    pub struct PidScan {
        pub dialogs: Vec<NativeDialog>,
        pub titles_redacted: bool,
        pub scan_failed: bool,
    }

    /// All picker windows of `pid`, plus whether Chrome's window titles
    /// appear redacted (macOS 10.15+ omits `kCGWindowName` for other apps
    /// without Screen Recording approval) or the CG scan itself failed.
    pub fn picker_windows(pid: u32) -> PidScan {
        let Some(windows) = list_windows(pid) else {
            return PidScan {
                dialogs: Vec::new(),
                titles_redacted: false,
                scan_failed: true,
            };
        };
        let has_windows = !windows.is_empty();
        let any_named = windows.iter().any(|w| !w.name.trim().is_empty());
        let titles_redacted = has_windows && !any_named;
        let dialogs = find_dialogs_in(&windows, pid)
            .into_iter()
            .map(|found| NativeDialog {
                owner_pid: pid,
                title: found.name,
                window_id: found.window_id,
                bounds: found.bounds,
                on_screen: found.on_screen,
                cg_metadata_available: true,
            })
            .collect();
        PidScan {
            dialogs,
            titles_redacted,
            scan_failed: false,
        }
    }

    /// Whether a specific `(pid, window_id)` is still present in the CG
    /// window list. Returns `None` if the snapshot itself could not be read
    /// so callers never treat an unavailable snapshot as proof of closure.
    pub fn window_exists(pid: u32, window_id: u32) -> Option<bool> {
        let windows = list_windows(pid)?;
        Some(windows.iter().any(|w| w.window_id == window_id))
    }

    /// The `(window_id, bounds)` pairs of the Core Graphics window list of
    /// `pid`, or `None` when the window list cannot be read or any window's
    /// bounds are unreadable: an unreadable record could hide a parent
    /// window, so ownership scans fail closed on it. Not profile-filtered,
    /// unlike `chrome.windows.getAll`.
    pub fn all_window_rects(pid: u32) -> Option<Vec<(u32, DialogBounds)>> {
        let windows = list_windows(pid)?;
        if windows.iter().any(|w| !w.bounds_readable) {
            return None;
        }
        Some(windows.iter().map(|w| (w.window_id, w.bounds)).collect())
    }

    /// Check via Accessibility whether any picker window is currently open for
    /// `pid`. Returns `Some(false)` ONLY when `AXWindows` succeeded, was
    /// non-empty (an empty `AXWindows` list occurs when the screen locks while
    /// a picker is still open), every window and sheet title was readable, and
    /// none matched a picker title. Returns `None` whenever verification is
    /// inconclusive so unreadable/empty AX trees never report closure.
    pub fn ax_picker_exists(pid: u32) -> Option<bool> {
        let a = api()?;
        unsafe {
            let app = (a.ax_ui_element_create_application)(pid as i32);
            if app.is_null() {
                return None;
            }
            let windows_value = ax_attr(a, app, c"AXWindows");
            let array_id = (a.cf_array_get_type_id)();
            if windows_value.is_null() || (a.cf_get_type_id)(windows_value) != array_id {
                if !windows_value.is_null() {
                    (a.cf_release)(windows_value);
                }
                (a.cf_release)(app);
                return None;
            }
            let count = (a.cf_array_get_count)(windows_value);
            if count <= 0 {
                (a.cf_release)(windows_value);
                (a.cf_release)(app);
                return None;
            }
            let mut found = false;
            let mut unreadable_title = false;
            for i in 0..count {
                let window = (a.cf_array_get_value_at_index)(windows_value, i);
                if window.is_null() {
                    continue;
                }
                match ax_string(a, window, c"AXTitle") {
                    Some(title) if matches_picker_title(&title) => {
                        found = true;
                        break;
                    }
                    Some(_) => {}
                    None => unreadable_title = true,
                }
                let sheets = ax_attr(a, window, c"AXSheets");
                if !sheets.is_null() && (a.cf_get_type_id)(sheets) == array_id {
                    let scount = (a.cf_array_get_count)(sheets);
                    for j in 0..scount {
                        let sheet = (a.cf_array_get_value_at_index)(sheets, j);
                        if sheet.is_null() {
                            continue;
                        }
                        match ax_string(a, sheet, c"AXTitle") {
                            Some(stitle) if matches_picker_title(&stitle) => {
                                found = true;
                                break;
                            }
                            Some(_) => {}
                            None => unreadable_title = true,
                        }
                    }
                }
                if !sheets.is_null() {
                    (a.cf_release)(sheets);
                }
                if found {
                    break;
                }
            }
            (a.cf_release)(windows_value);
            (a.cf_release)(app);
            if found {
                Some(true)
            } else if unreadable_title {
                None
            } else {
                Some(false)
            }
        }
    }

    /// Whether this process holds Accessibility trust (TCC). Same query
    /// `focus_recovery/macos_probe.rs` reports.
    pub fn ax_trusted() -> bool {
        api().is_some_and(|a| unsafe { (a.ax_is_process_trusted)() != 0 })
    }

    /// One AX attribute value, copied (+1) and type-checked, or null.
    /// Caller releases the result. SAFETY: `el` a live AXUIElementRef.
    unsafe fn ax_attr(a: &Api, el: CfRef, attr: &CStr) -> CfRef {
        let key = cf_str(a, attr);
        if key.is_null() {
            return std::ptr::null();
        }
        let mut out: CfRef = std::ptr::null();
        let err = (a.ax_ui_element_copy_attribute_value)(el, key, &mut out);
        (a.cf_release)(key);
        if err == AX_SUCCESS && !out.is_null() {
            out
        } else {
            std::ptr::null()
        }
    }

    /// An AX attribute as a String. See [`ax_attr`]. The attribute value is
    /// owned (+1), so it is released here after conversion.
    unsafe fn ax_string(a: &Api, el: CfRef, attr: &CStr) -> Option<String> {
        let value = ax_attr(a, el, attr);
        let out = cf_to_string(a, value);
        if !value.is_null() {
            (a.cf_release)(value);
        }
        out
    }

    /// An AX attribute as a boolean (CFBoolean or CFNumber). See
    /// [`ax_attr`]. `None` when unreadable.
    unsafe fn ax_bool(a: &Api, el: CfRef, attr: &CStr) -> Option<bool> {
        let value = ax_attr(a, el, attr);
        if value.is_null() {
            return None;
        }
        let type_id = (a.cf_get_type_id)(value);
        let boolean_id = (a.cf_boolean_get_type_id)();
        let number_id = (a.cf_number_get_type_id)();
        let result = if type_id == boolean_id {
            (a.cf_boolean_get_value)(value) != 0
        } else if type_id == number_id {
            let mut f = 0.0;
            if cf_number(a, value, CF_FLOAT64, &mut f) {
                f != 0.0
            } else {
                false
            }
        } else {
            false
        };
        (a.cf_release)(value);
        Some(result)
    }

    /// The children of an AX element as owned [`AxHandle`]s. Each element is
    /// `CFRetain`ed before releasing the containing `CFArray`.
    /// SAFETY: `el` a live AXUIElementRef.
    unsafe fn ax_children(a: &Api, el: CfRef) -> Vec<AxHandle> {
        let value = ax_attr(a, el, c"AXChildren");
        if value.is_null() {
            return Vec::new();
        }
        let array_id = (a.cf_array_get_type_id)();
        if (a.cf_get_type_id)(value) != array_id {
            (a.cf_release)(value);
            return Vec::new();
        }
        let count = (a.cf_array_get_count)(value);
        let children = (0..count)
            .filter_map(|i| {
                let child = (a.cf_array_get_value_at_index)(value, i);
                (!child.is_null()).then(|| retain_borrowed(a, child))
            })
            .collect();
        (a.cf_release)(value);
        children
    }

    /// Materialize an AX element subtree as an [`AxNode`]. Depth-capped
    /// (see [`MAX_TREE_DEPTH`]). Takes ownership of `handle` (retained).
    unsafe fn build_tree(a: &Api, handle: AxHandle, depth: u32) -> AxNode {
        let el = handle.as_raw() as CfRef;
        let role = ax_string(a, el, c"AXRole").unwrap_or_default();
        let title = ax_string(a, el, c"AXTitle");
        let value = ax_string(a, el, c"AXValue");
        let description = ax_string(a, el, c"AXDescription");
        let label = title
            .filter(|t| !t.is_empty())
            .or(value.filter(|v| !v.is_empty()))
            .or(description.filter(|d| !d.is_empty()))
            .unwrap_or_default();
        let selected = ax_bool(a, el, c"AXSelected");
        let children = if depth < MAX_TREE_DEPTH {
            ax_children(a, el)
                .into_iter()
                .map(|child| build_tree(a, child, depth + 1))
                .collect()
        } else {
            Vec::new()
        };
        AxNode {
            role,
            label,
            selected,
            children,
            handle,
        }
    }

    /// Keep only the candidate indices whose CG window id matches
    /// `window_id`; `window_id` zero keeps every candidate (the AX-only
    /// fallback has no CG window to correlate against). Extracted so the
    /// replacement-between-scans case is testable without Accessibility.
    pub(super) fn correlate_window_ids(candidates: &[(usize, u32)], window_id: u32) -> Vec<usize> {
        if window_id == 0 {
            return candidates.iter().map(|(i, _)| *i).collect();
        }
        candidates
            .iter()
            .filter(|(_, id)| *id == window_id)
            .map(|(i, _)| *i)
            .collect()
    }

    /// The picker window's Accessibility subtree, located across all of the
    /// app's `AXWindows` and their `AXSheets`. Returns [`AxLookup::Ambiguous`]
    /// whenever more than one matching window or sheet exists (including mixed
    /// window + sheet matches) so we never act on the wrong picker.
    ///
    /// `window_id` correlates the AX target with the detected Core Graphics
    /// window through `AXUIElementGetWindow`: when it is non-zero, a same-titled
    /// picker that replaced the detected window between the CG and AX scans is
    /// not accepted, and a match whose window id cannot be read is dropped
    /// instead of guessed. Zero (the AX-only fallback) keeps every candidate.
    /// [`AxLookup::Unavailable`] reports a tree that could not be read or was
    /// empty (locked screen, inactive Space), which never proves absence. It
    /// also covers a readable scan whose only matches are replacements of the
    /// detected window: those prove a picker exists but not which one.
    /// [`AxLookup::NotFound`] stays a verified nonmatch (readable scan, no
    /// title matches).
    pub fn picker_tree(pid: u32, expected_title: &str, window_id: u32) -> AxLookup {
        let Some(a) = api() else {
            return AxLookup::Unavailable;
        };
        unsafe {
            let app = (a.ax_ui_element_create_application)(pid as i32);
            if app.is_null() {
                return AxLookup::Unavailable;
            }
            let windows_value = ax_attr(a, app, c"AXWindows");
            let array_id = (a.cf_array_get_type_id)();
            let mut candidates: Vec<(AxHandle, u32)> = Vec::new();
            // A title (or window id) that cannot be read is uncertainty, not
            // absence: it must not turn a match into a confirmed no-match.
            let mut unreadable_title = false;
            if !windows_value.is_null() && (a.cf_get_type_id)(windows_value) == array_id {
                let count = (a.cf_array_get_count)(windows_value);
                if count <= 0 {
                    // Readable but empty (locked screen, inactive Space): no
                    // evidence either way, never a confirmed no-match.
                    (a.cf_release)(windows_value);
                    (a.cf_release)(app);
                    return AxLookup::Unavailable;
                }
                for i in 0..count {
                    let window = (a.cf_array_get_value_at_index)(windows_value, i);
                    if window.is_null() {
                        continue;
                    }
                    let title = ax_string(a, window, c"AXTitle").unwrap_or_else(|| {
                        unreadable_title = true;
                        String::new()
                    });
                    let window_matches = (!expected_title.is_empty()
                        && title.eq_ignore_ascii_case(expected_title))
                        || matches_picker_title(&title);
                    if window_matches {
                        candidates.push((retain_borrowed(a, window), cg_window_id(a, window)));
                    }
                    let sheets = ax_attr(a, window, c"AXSheets");
                    if !sheets.is_null() && (a.cf_get_type_id)(sheets) == array_id {
                        let scount = (a.cf_array_get_count)(sheets);
                        for j in 0..scount {
                            let sheet = (a.cf_array_get_value_at_index)(sheets, j);
                            if sheet.is_null() {
                                continue;
                            }
                            let stitle = ax_string(a, sheet, c"AXTitle").unwrap_or_else(|| {
                                unreadable_title = true;
                                String::new()
                            });
                            if (!expected_title.is_empty()
                                && stitle.eq_ignore_ascii_case(expected_title))
                                || matches_picker_title(&stitle)
                            {
                                candidates
                                    .push((retain_borrowed(a, sheet), cg_window_id(a, sheet)));
                            }
                        }
                    }
                    if !sheets.is_null() {
                        (a.cf_release)(sheets);
                    }
                }
            } else {
                // The tree could not be read: not a confirmed no-match.
                if !windows_value.is_null() {
                    (a.cf_release)(windows_value);
                }
                (a.cf_release)(app);
                return AxLookup::Unavailable;
            }
            if !windows_value.is_null() {
                (a.cf_release)(windows_value);
            }
            (a.cf_release)(app);
            // Correlate with the detected CG window when one is known.
            let ids: Vec<(usize, u32)> = candidates
                .iter()
                .enumerate()
                .map(|(i, (_, wid))| (i, *wid))
                .collect();
            let kept = correlate_window_ids(&ids, window_id);
            match kept.len() {
                0 if unreadable_title => AxLookup::Unavailable,
                // Title matches exist but none correlates with the detected
                // window: a same-titled replacement, not a confirmed absence.
                0 if !candidates.is_empty() => AxLookup::Unavailable,
                0 => AxLookup::NotFound,
                1 => {
                    let tree = build_tree(a, candidates.remove(kept[0]).0, 0);
                    // A web page can set its window title to the picker title.
                    // Its presence cannot establish that the picker closed.
                    if has_web_content(&tree) {
                        AxLookup::Unavailable
                    } else {
                        AxLookup::Found(tree)
                    }
                }
                _ => AxLookup::Ambiguous,
            }
        }
    }

    /// The CG window id of an AX element via `AXUIElementGetWindow`, or
    /// `u32::MAX` when the read fails (an unreadable id never correlates).
    /// SAFETY: `el` a live AXUIElementRef.
    unsafe fn cg_window_id(a: &Api, el: CfRef) -> u32 {
        let mut wid: u32 = u32::MAX;
        let err = (a.ax_ui_element_get_window)(el, &mut wid);
        if err == AX_SUCCESS {
            wid
        } else {
            u32::MAX
        }
    }

    /// Set `AXSelected = true` on an element.
    fn set_selected(handle: usize) -> bool {
        if handle == 0 {
            return false;
        }
        let Some(a) = api() else { return false };
        unsafe {
            let attr = cf_str(a, c"AXSelected");
            if attr.is_null() {
                return false;
            }
            let err = (a.ax_ui_element_set_attribute_value)(
                handle as CfRef,
                attr,
                a.cf_boolean_true as CfRef,
            );
            (a.cf_release)(attr);
            err == AX_SUCCESS
        }
    }

    /// Select a certificate row. Table rows (`AXRow`/`AXCell`) prefer
    /// `AXSelected = true` with `AXPress` as fallback; radio buttons prefer
    /// `AXPress` with `AXSelected = true` as fallback.
    pub fn select_row(handle: usize, role: &str) -> bool {
        if handle == 0 {
            return false;
        }
        if role.eq_ignore_ascii_case("axradiobutton") {
            if press(handle) {
                return true;
            }
            set_selected(handle)
        } else {
            if set_selected(handle) {
                return true;
            }
            press(handle)
        }
    }

    /// Whether a row reads as chosen after [`select_row`]: `AXValue` for a
    /// radio button, `AXSelected` otherwise. `None` when unreadable.
    pub fn row_selected(handle: usize, role: &str) -> Option<bool> {
        if handle == 0 {
            return None;
        }
        let a = api()?;
        let attr = if role.eq_ignore_ascii_case("axradiobutton") {
            c"AXValue"
        } else {
            c"AXSelected"
        };
        unsafe { ax_bool(a, handle as CfRef, attr) }
    }

    /// Perform `AXPress` on an element. `false` when the press was
    /// refused or the handle is null.
    pub fn press(handle: usize) -> bool {
        if handle == 0 {
            return false;
        }
        let Some(a) = api() else { return false };
        unsafe {
            let action = cf_str(a, c"AXPress");
            if action.is_null() {
                return false;
            }
            let err = (a.ax_ui_element_perform_action)(handle as CfRef, action);
            (a.cf_release)(action);
            err == AX_SUCCESS
        }
    }
}

/// Non-macOS: nothing to detect or act on yet. Every entry point
/// degrades to `None` / `false` so [`SUPPORTED`] and the payloads say so.
#[cfg(not(target_os = "macos"))]
mod platform {
    use super::*;

    pub fn retain(_handle: usize) {}

    pub fn release(_handle: usize) {}

    pub struct PidScan {
        pub dialogs: Vec<NativeDialog>,
        pub titles_redacted: bool,
        pub scan_failed: bool,
    }

    pub fn picker_windows(_pid: u32) -> PidScan {
        PidScan {
            dialogs: Vec::new(),
            titles_redacted: false,
            scan_failed: true,
        }
    }

    pub fn window_exists(_pid: u32, _window_id: u32) -> Option<bool> {
        None
    }

    pub fn all_window_rects(_pid: u32) -> Option<Vec<(u32, DialogBounds)>> {
        None
    }

    pub fn ax_picker_exists(_pid: u32) -> Option<bool> {
        None
    }

    pub fn ax_trusted() -> bool {
        false
    }

    pub fn picker_tree(_pid: u32, _expected_title: &str, _window_id: u32) -> AxLookup {
        AxLookup::Unavailable
    }

    pub fn select_row(_handle: usize, _role: &str) -> bool {
        false
    }

    pub fn row_selected(_handle: usize, _role: &str) -> Option<bool> {
        None
    }

    pub fn press(_handle: usize) -> bool {
        false
    }
}

/// The browser pids whose window lists may own a native dialog: pgrep
/// discovery for an attached Chrome (the daemon did not launch it, so
/// there is no [`super::cdp::chrome::ChromeProcess`] pid to read). Empty
/// where pgrep cannot run or finds nothing.
pub fn pgrep_browser_pids() -> Vec<u32> {
    #[cfg(target_os = "macos")]
    let names = [
        "Google Chrome",
        "Google Chrome Beta",
        "Google Chrome Canary",
        "Chromium",
    ];
    #[cfg(all(unix, not(target_os = "macos")))]
    let names = ["chrome", "google-chrome", "chromium", "chromium-browser"];
    #[cfg(not(unix))]
    let names: &[&str] = &[];
    let mut pids = Vec::new();
    for name in names {
        let Ok(out) = std::process::Command::new("pgrep")
            .args(["-x", name])
            .output()
        else {
            continue;
        };
        // pgrep exit codes: 0 found, 1 none found; anything else is a
        // failure to run, not an answer.
        if out.status.code() == Some(0) {
            pids.extend(
                String::from_utf8_lossy(&out.stdout)
                    .split_whitespace()
                    .filter_map(|pid| pid.parse::<u32>().ok()),
            );
        }
    }
    pids.sort_unstable();
    pids.dedup();
    pids
}

/// The `(window_id, bounds)` pairs of the Core Graphics window list of
/// `pid`, or `None` off macOS or when the window list cannot be read or any
/// window's bounds are unreadable. Used to bind a picker to the Chrome
/// instance that owns it.
pub fn all_window_rects(pid: u32) -> Option<Vec<(u32, DialogBounds)>> {
    platform::all_window_rects(pid)
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

type CachedListing = Option<(u32, u32, Vec<(String, Option<String>)>)>;

/// Last certificate rows returned by `dialog cert` for a given
/// `(owner_pid, window_id)`, as `(name, detail)` pairs, used to reject stale
/// index selection when the picker was re-sorted or replaced by a different
/// picker.
fn last_listed() -> &'static std::sync::Mutex<CachedListing> {
    static LAST: std::sync::OnceLock<std::sync::Mutex<CachedListing>> = std::sync::OnceLock::new();
    LAST.get_or_init(|| std::sync::Mutex::new(None))
}

/// Record the rows presented by `dialog cert` so a subsequent index-based
/// `dialog cert select <index>` can verify it acts on the same picker and
/// row order.
pub fn record_listing(owner_pid: u32, window_id: u32, rows: &[CertRow]) {
    if let Ok(mut guard) = last_listed().lock() {
        *guard = Some((
            owner_pid,
            window_id,
            rows.iter()
                .map(|r| (r.name.clone(), r.detail.clone()))
                .collect(),
        ));
    }
}

/// Verify that `index` matches a prior `dialog cert` listing for this exact
/// `(owner_pid, window_id)`, that the row order has not changed, and that
/// the row at `index` is the certificate identity that was listed: names
/// AND secondary identifiers (Issuer) must agree, and the `(name, detail)`
/// pair must be unique across the cached and current rows. Refuses when
/// `window_id == 0` (AX-only fallback without a CG window ID), when no
/// matching listing exists, or when the pair is duplicated, because a
/// re-sorted picker would then confirm a different certificate than the one
/// listed.
fn verify_index_fresh(
    owner_pid: u32,
    window_id: u32,
    index: usize,
    current_rows: &[CertRow],
) -> Result<(), String> {
    if window_id == 0 {
        return Err(
            "Index selection requires a verified CG windowId (Screen Recording permission); pass the certificate name instead."
                .to_string(),
        );
    }
    let Ok(guard) = last_listed().lock() else {
        return Err(
            "Could not verify cached certificate listing; select by certificate name instead."
                .to_string(),
        );
    };
    let Some((cached_pid, cached_wid, cached_rows)) = guard.as_ref() else {
        return Err(
            "Run `dialog cert` on the current picker before selecting by index, or pass the certificate name directly."
                .to_string(),
        );
    };
    if *cached_pid != owner_pid || *cached_wid != window_id {
        return Err(
            "The open certificate picker differs from the one last listed by `dialog cert`. Re-run `dialog cert` before selecting by index, or pass the certificate name directly."
                .to_string(),
        );
    }
    match (cached_rows.get(index), current_rows.get(index)) {
        (
            Some((expected_name, expected_detail)),
            Some(actual_row),
        ) => {
            if expected_name != &actual_row.name {
                return Err(format!(
                    "Certificate row order changed since `dialog cert` (index {index} was \"{expected_name}\", now \"{}\"). Re-run `dialog cert` or select by certificate name.",
                    actual_row.name
                ));
            }
            if expected_detail != &actual_row.detail {
                return Err(format!(
                    "Certificate row order changed since `dialog cert` (index {index} now shows a different certificate than \"{}\" was listed with). Re-run `dialog cert` or select by certificate name.",
                    expected_name
                ));
            }
            // The (name, detail) pair must be unique across the cached and
            // current rows: two rows sharing both columns are indistinguishable,
            // so a re-sorted picker would confirm a different certificate.
            let duplicates = cached_rows
                .iter()
                .filter(|(name, detail)| {
                    name.eq_ignore_ascii_case(&actual_row.name)
                        && detail.as_deref() == actual_row.detail.as_deref()
                })
                .count()
                .max(
                    current_rows
                        .iter()
                        .filter(|row| {
                            row.name.eq_ignore_ascii_case(&actual_row.name)
                                && row.detail.as_deref() == actual_row.detail.as_deref()
                        })
                        .count(),
                );
            if duplicates > 1 {
                let detail_note = if actual_row.detail.is_some() {
                    " and the same secondary identifier, so nothing tells them apart"
                } else {
                    " and the picker exposes no secondary identifier (Issuer column)"
                };
                return Err(format!(
                    "Certificate identity at index {index} is ambiguous: {duplicates} rows share the Subject \"{name}\"{detail_note}. Select by a unique certificate name, or answer in Chrome's native UI.",
                    name = actual_row.name
                ));
            }
            Ok(())
        }
        _ => Err(
            "Certificate list changed since `dialog cert`. Re-run `dialog cert` or select by certificate name."
                .to_string(),
        ),
    }
}

/// Result of scanning candidate browser PIDs for open native pickers.
pub struct DetectOutcome {
    pub dialogs: Vec<NativeDialog>,
    pub titles_redacted: bool,
    pub scan_failed: bool,
}

/// Detect all open native certificate pickers across `pids`.
pub fn detect_all(pids: &[u32]) -> DetectOutcome {
    let mut dialogs = Vec::new();
    let mut titles_redacted = false;
    let mut scan_failed = false;
    for pid in pids {
        let scan = platform::picker_windows(*pid);
        dialogs.extend(scan.dialogs);
        titles_redacted |= scan.titles_redacted;
        scan_failed |= scan.scan_failed;
    }
    DetectOutcome {
        dialogs,
        titles_redacted,
        scan_failed,
    }
}

enum AxFallback {
    Found(NativeDialog, Vec<CertRow>, Vec<ButtonInfo>),
    NotFound,
    Ambiguous,
    /// At least one candidate's Accessibility tree could not be read, so
    /// absence (and uniqueness) could not be confirmed.
    Unavailable,
}

/// AX-only fallback when CGWindowList titles are redacted (no Screen
/// Recording permission) and Accessibility is trusted. Fails closed
/// (`Ambiguous`) if any PID has multiple pickers or more than one PID has a
/// picker, and (`Unavailable`) if any candidate's tree could not be read: a
/// scan we could not read never proves absence, so another PID's picker is
/// not acted on while one pid remains unverified.
fn ax_fallback_picker(pids: &[u32]) -> AxFallback {
    ax_fallback_picker_with(pids, |pid| platform::picker_tree(pid, "", 0))
}

/// [`ax_fallback_picker`] with the lookup injected, so the unavailable-scan
/// versus confirmed-no-match distinction is testable without Accessibility.
fn ax_fallback_picker_with(pids: &[u32], lookup: impl Fn(u32) -> AxLookup) -> AxFallback {
    let mut ax_matches = Vec::new();
    let mut unavailable = false;
    for &pid in pids {
        match lookup(pid) {
            AxLookup::Found(tree) => ax_matches.push((pid, tree)),
            AxLookup::Ambiguous => return AxFallback::Ambiguous,
            AxLookup::Unavailable => unavailable = true,
            AxLookup::NotFound => {}
        }
    }
    if unavailable {
        return AxFallback::Unavailable;
    }
    if ax_matches.is_empty() {
        return AxFallback::NotFound;
    }
    if ax_matches.len() > 1 {
        return AxFallback::Ambiguous;
    }
    let (pid, tree) = ax_matches.pop().unwrap();
    let rows = extract_rows(&tree);
    let buttons = extract_buttons(&tree);
    let dialog = NativeDialog {
        owner_pid: pid,
        title: tree.label,
        window_id: 0,
        bounds: DialogBounds {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
        },
        on_screen: true,
        cg_metadata_available: false,
    };
    AxFallback::Found(dialog, rows, buttons)
}

/// Result of read-only detection for `dialog status` and relay-timeout
/// diagnostics.
pub enum DetectStatus {
    Single(NativeDialog),
    Multiple(Vec<u32>),
    /// Pickers are open but cannot be pinned to one: trusted Accessibility
    /// sees more than one picker (window or sheet) among the candidate
    /// processes. The action commands refuse this state, so status and the
    /// relay note must report it instead of naming a single picker.
    Ambiguous,
    /// A candidate's Accessibility tree could not be read in the AX-only
    /// fallback, so picker presence could not be verified either way.
    Unverified,
    None,
}

/// Detect open native dialogs for `dialog status` and relay-timeout
/// diagnostics, reporting multiple pickers instead of silently choosing the
/// first one. Falls back to `AXWindows` when CG titles are redacted and
/// Accessibility is trusted.
///
/// Shares [`inspect`]'s picker-ambiguity check: when trusted Accessibility
/// finds a second picker (sheet or window) alongside a single Core Graphics
/// window, the result is [`DetectStatus::Ambiguous`], matching what
/// `dialog cert select` / `dismiss` refuse. `Single` is preserved when
/// Accessibility confirms exactly one match, and Core Graphics-only reporting
/// when Accessibility is not trusted.
pub fn detect_status(pids: &[u32]) -> DetectStatus {
    let outcome = detect_all(pids);
    if outcome.dialogs.len() > 1 {
        return DetectStatus::Multiple(outcome.dialogs.iter().map(|d| d.window_id).collect());
    }
    if let Some(dialog) = outcome.dialogs.into_iter().next() {
        if platform::ax_trusted() {
            match platform::picker_tree(dialog.owner_pid, &dialog.title, dialog.window_id) {
                AxLookup::Ambiguous => return DetectStatus::Ambiguous,
                // A readable, non-empty AX tree with no picker match is a
                // confirmed no-match: a normal window whose title happens to
                // be the picker title is not reported as a picker.
                AxLookup::NotFound => return DetectStatus::None,
                // Found, Unavailable (locked screen or unreadable tree): the
                // Core Graphics window list is the only witness.
                _ => {}
            }
        }
        return DetectStatus::Single(dialog);
    }
    if outcome.titles_redacted && platform::ax_trusted() {
        return match ax_fallback_picker(pids) {
            AxFallback::Found(d, _, _) => DetectStatus::Single(d),
            AxFallback::Ambiguous => DetectStatus::Ambiguous,
            AxFallback::Unavailable => DetectStatus::Unverified,
            AxFallback::NotFound => DetectStatus::None,
        };
    }
    DetectStatus::None
}

/// What [`inspect`] found: the dialog, ambiguity/redaction/failure flags,
/// the trust state, and the rows and buttons read through Accessibility.
/// `ax_unavailable` says an Accessibility tree could not be read, so rows,
/// buttons and identity could not be verified even when a dialog exists.
pub struct Inspect {
    pub dialog: Option<NativeDialog>,
    pub multiple_dialogs: Vec<u32>,
    pub ambiguous_ax: bool,
    pub ax_unavailable: bool,
    pub titles_redacted: bool,
    pub scan_failed: bool,
    pub ax_trusted: bool,
    pub rows: Vec<CertRow>,
    pub buttons: Vec<ButtonInfo>,
}

/// Detect the dialog and, when Accessibility trust is granted, read its
/// rows and buttons. When `CGWindowListCopyWindowInfo` titles are redacted
/// (no Screen Recording approval) but Accessibility IS trusted, falls back
/// to scanning `AXWindows` directly.
pub fn inspect(pids: &[u32]) -> Inspect {
    let outcome = detect_all(pids);
    let ax_trusted = platform::ax_trusted();
    if outcome.dialogs.len() > 1 {
        let multiple_dialogs = outcome.dialogs.iter().map(|d| d.window_id).collect();
        return Inspect {
            dialog: outcome.dialogs.into_iter().next(),
            multiple_dialogs,
            ambiguous_ax: false,
            ax_unavailable: false,
            titles_redacted: outcome.titles_redacted,
            scan_failed: outcome.scan_failed,
            ax_trusted,
            rows: Vec::new(),
            buttons: Vec::new(),
        };
    }
    if let Some(dialog) = outcome.dialogs.into_iter().next() {
        let mut ambiguous_ax = false;
        let mut ax_unavailable = false;
        let (rows, buttons) = if ax_trusted {
            match platform::picker_tree(dialog.owner_pid, &dialog.title, dialog.window_id) {
                AxLookup::Found(tree) => (extract_rows(&tree), extract_buttons(&tree)),
                AxLookup::Ambiguous => {
                    ambiguous_ax = true;
                    (Vec::new(), Vec::new())
                }
                AxLookup::Unavailable => {
                    ax_unavailable = true;
                    (Vec::new(), Vec::new())
                }
                AxLookup::NotFound => (Vec::new(), Vec::new()),
            }
        } else {
            (Vec::new(), Vec::new())
        };
        return Inspect {
            dialog: Some(dialog),
            multiple_dialogs: Vec::new(),
            ambiguous_ax,
            ax_unavailable,
            titles_redacted: outcome.titles_redacted,
            scan_failed: outcome.scan_failed,
            ax_trusted,
            rows,
            buttons,
        };
    }
    // CGWindowList found no picker. If window titles were redacted (missing
    // Screen Recording permission) and Accessibility is trusted, fall back
    // to scanning AXWindows directly.
    if outcome.titles_redacted && ax_trusted {
        match ax_fallback_picker(pids) {
            AxFallback::Found(dialog, rows, buttons) => {
                return Inspect {
                    dialog: Some(dialog),
                    multiple_dialogs: Vec::new(),
                    ambiguous_ax: false,
                    ax_unavailable: false,
                    titles_redacted: true,
                    scan_failed: outcome.scan_failed,
                    ax_trusted,
                    rows,
                    buttons,
                };
            }
            AxFallback::Ambiguous => {
                return Inspect {
                    dialog: None,
                    multiple_dialogs: Vec::new(),
                    ambiguous_ax: true,
                    ax_unavailable: false,
                    titles_redacted: true,
                    scan_failed: outcome.scan_failed,
                    ax_trusted,
                    rows: Vec::new(),
                    buttons: Vec::new(),
                };
            }
            AxFallback::Unavailable => {
                return Inspect {
                    dialog: None,
                    multiple_dialogs: Vec::new(),
                    ambiguous_ax: false,
                    ax_unavailable: true,
                    titles_redacted: true,
                    scan_failed: outcome.scan_failed,
                    ax_trusted,
                    rows: Vec::new(),
                    buttons: Vec::new(),
                };
            }
            AxFallback::NotFound => {}
        }
    }
    Inspect {
        dialog: None,
        multiple_dialogs: Vec::new(),
        ambiguous_ax: false,
        ax_unavailable: false,
        titles_redacted: outcome.titles_redacted,
        scan_failed: outcome.scan_failed,
        ax_trusted,
        rows: Vec::new(),
        buttons: Vec::new(),
    }
}

/// Warning text when Core Graphics could not return a window list snapshot.
pub fn scan_failed_warning() -> &'static str {
    "Could not read the macOS window list (CGWindowListCopyWindowInfo unavailable); \
     native dialog state could not be verified."
}

/// Warning text when macOS omitted Chrome's window titles because Screen
/// Recording permission is not granted.
pub fn screen_recording_warning() -> &'static str {
    "macOS omitted Chrome window titles (Screen Recording permission is \
     required for CGWindowList title-based detection). Grant Screen Recording \
     (System Settings > Privacy & Security > Screen Recording) or grant \
     Accessibility access so chrome-use can inspect the picker via AXWindows."
}

/// Warning text when no local browser PID could be resolved for the session.
pub fn no_browser_pid_warning() -> &'static str {
    "Could not resolve a local browser PID for this session, so native \
     dialogs could not be inspected."
}

/// Warning text when an Accessibility tree could not be read for a candidate
/// process, so picker rows, buttons and identity could not be verified.
pub fn ax_unavailable_warning() -> &'static str {
    "Accessibility could not be read for the candidate browser processes, so \
     the picker rows, buttons and identity could not be verified. Grant \
     Accessibility access (System Settings > Privacy & Security > \
     Accessibility) or retry; drive the window from an external OS \
     accessibility client meanwhile."
}

/// Warning text when the shared relay Chrome's open picker could not be tied
/// to a tab this session drives, so listing and answering refuse.
pub fn unowned_picker_warning() -> &'static str {
    "The open certificate picker belongs to a window whose tabs this session \
     does not drive over the shared relay Chrome, so listing and answering it \
     refuse until ownership can be verified."
}

/// The sentence the relay-timeout diagnostics and `dialog status` use when an
/// Accessibility tree could not be read, so a native dialog may or may not be
/// blocking the page.
pub fn unverified_blocking_note() -> &'static str {
    "Native dialog state could not be verified: Accessibility could not be \
     read for the candidate browser processes. If the tab stays loading and \
     CDP commands time out, look for the TLS certificate picker and answer it \
     with `dialog cert select` or `dialog cert dismiss`."
}

/// On the shared relay Chrome the picker window belongs to whichever tab
/// opened it, and [`inspect`] only sees process ids and the picker's geometry.
/// When the picker's window holds none of this session's relay tabs (or the
/// windows cannot be read), ownership cannot be verified and the command
/// refuses. `None` when the daemon launched the browser, when not on the
/// relay, or when ownership is verified.
///
/// A picker known only through Accessibility (no verified CG windowId, hence
/// no bounds to place it) cannot be correlated with a window either, so it
/// reports the Screen Recording warning: the prerequisite for ownership is
/// the same permission.
pub async fn relay_picker_ownership_error(
    mgr: &super::browser::BrowserManager,
    dialog: &NativeDialog,
) -> Option<String> {
    if !mgr.shares_relay_browser() {
        return None;
    }
    if dialog.window_id == 0 || !dialog.cg_metadata_available {
        return Some(screen_recording_warning().to_string());
    }
    if mgr
        .relay_owns_picker(&dialog.bounds, dialog.owner_pid, dialog.window_id)
        .await
    {
        None
    } else {
        Some(unowned_picker_warning().to_string())
    }
}

/// The warning text used when the picker was detected and Accessibility
/// trust is granted, but the AX tree exposed no rows/buttons (for example
/// while the screen is locked, the window is on an inactive Space, or
/// Chrome exposes no AXWindow).
pub fn empty_ax_warning() -> &'static str {
    "The picker is open but Accessibility exposed no certificate rows or \
     buttons (this happens when the screen is locked, the picker is on an \
     inactive Space, or Chrome exposes no AXWindow). Unlock the screen or \
     bring the window into view and retry, or use an external accessibility \
     client."
}

/// The warning text used when the picker was detected but the rows could
/// not be read (no Accessibility trust).
pub fn untrusted_warning() -> &'static str {
    "Accessibility trust is not granted, so the picker rows and buttons \
     could not be read. Grant this process Accessibility access (System \
     Settings > Privacy & Security > Accessibility), or drive the window \
     from an external OS accessibility client such as the peekaboo CLI: \
     the picker is a regular window owned by the browser pid, titled \
     per `dialog.title`."
}

/// `dialog cert select <index|name>`: select the row, then press the
/// confirm button ("OK" or "Select"), then verify the specific window
/// closed by re-reading the window list. Returns `Err` whenever the action
/// cannot be performed so callers (and `batch --bail`) observe failure.
///
/// On the shared relay Chrome the picker found by this command's own
/// inspection is ownership-checked here, so a picker that opened after (or
/// replaced) any earlier check is verified too.
pub async fn select(
    pids: &[u32],
    target: &str,
    mgr: &super::browser::BrowserManager,
) -> Result<Value, String> {
    if pids.is_empty() {
        return Err(no_browser_pid_warning().to_string());
    }
    let inspect = inspect(pids);
    if inspect.multiple_dialogs.len() > 1 || inspect.ambiguous_ax {
        let ids = inspect
            .multiple_dialogs
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(if ids.is_empty() {
            "Multiple native certificate pickers are open; refusing to guess which one belongs to this session.".to_string()
        } else {
            format!(
                "Multiple native certificate pickers are open (windowIds: {ids}); refusing to guess which one belongs to this session."
            )
        });
    }
    if inspect.ax_unavailable {
        return Err(ax_unavailable_warning().to_string());
    }
    let dialog = match inspect.dialog {
        Some(d) => d,
        None if inspect.scan_failed => return Err(scan_failed_warning().to_string()),
        None if inspect.titles_redacted => return Err(screen_recording_warning().to_string()),
        None => return Err("No native dialog is open".to_string()),
    };
    if let Some(warn) = relay_picker_ownership_error(mgr, &dialog).await {
        return Err(warn);
    }
    if !inspect.ax_trusted {
        return Err(untrusted_warning().to_string());
    }
    if inspect.rows.is_empty() {
        return Err(empty_ax_warning().to_string());
    }
    let is_index = target.trim().parse::<usize>().is_ok();
    let index = find_row(&inspect.rows, target, dialog.window_id != 0)?;
    if is_index {
        verify_index_fresh(dialog.owner_pid, dialog.window_id, index, &inspect.rows)?;
    }
    // Resolve the confirm button BEFORE mutating the selected row so we do
    // not leave the picker modified when no confirm button is available.
    let confirm_idx = find_confirm_button(&inspect.buttons).ok_or_else(|| {
        "No confirm button (OK/Select) was found in the picker; row selection was not changed."
            .to_string()
    })?;
    let row = &inspect.rows[index];
    let row_selected = platform::select_row(row.handle.as_raw(), &row.role);
    if !row_selected {
        return Err(format!(
            "The row \"{}\" refused selection (AXSelected/AXPress); confirm button was NOT pressed to avoid submitting the wrong certificate.",
            row.name
        ));
    }
    // Chrome can accept the write and leave the selection where it was; the
    // confirm button would then submit that other certificate while the
    // reply named this one. Require positive confirmation even when the attribute is unreadable.
    if platform::row_selected(row.handle.as_raw(), &row.role) != Some(true) {
        return Err(format!(
            "The row \"{}\" accepted selection but does not read as selected; confirm button was NOT pressed to avoid submitting the wrong certificate. Check `dialog cert` and retry.",
            row.name
        ));
    }
    let button = &inspect.buttons[confirm_idx];
    let pressed = platform::press(button.handle.as_raw());
    if !pressed {
        return Err(format!(
            "Selected row \"{}\", but the \"{}\" button refused AXPress.",
            row.name, button.label
        ));
    }
    let closure = wait_closed(dialog.owner_pid, dialog.window_id).await;
    let (dialog_closed, warning) = match closure {
        Closure::Closed => (true, None),
        Closure::Open => (
            false,
            Some(
                "The picker window is still open after the press; the choice may not have taken \
                 effect. Check `dialog cert` before retrying.",
            ),
        ),
        Closure::Unverified => (
            false,
            Some(
                "The press went through but picker closure could not be verified (the window \
                 list stayed unreadable); the picker may or may not have closed. Check \
                 `dialog cert` before retrying.",
            ),
        ),
    };
    Ok(press_payload(
        "select",
        &dialog,
        Some(&row.name),
        Some(&button.label),
        dialog_closed,
        warning,
    ))
}

/// `dialog cert dismiss`: press the Cancel button and verify the specific
/// window closed. Returns `Err` whenever the action cannot be performed.
pub async fn dismiss(pids: &[u32], mgr: &super::browser::BrowserManager) -> Result<Value, String> {
    if pids.is_empty() {
        return Err(no_browser_pid_warning().to_string());
    }
    let inspect = inspect(pids);
    if inspect.multiple_dialogs.len() > 1 || inspect.ambiguous_ax {
        let ids = inspect
            .multiple_dialogs
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(if ids.is_empty() {
            "Multiple native certificate pickers are open; refusing to guess which one belongs to this session.".to_string()
        } else {
            format!(
                "Multiple native certificate pickers are open (windowIds: {ids}); refusing to guess which one belongs to this session."
            )
        });
    }
    if inspect.ax_unavailable {
        return Err(ax_unavailable_warning().to_string());
    }
    let dialog = match inspect.dialog {
        Some(d) => d,
        None if inspect.scan_failed => return Err(scan_failed_warning().to_string()),
        None if inspect.titles_redacted => return Err(screen_recording_warning().to_string()),
        None => return Err("No native dialog is open".to_string()),
    };
    if let Some(warn) = relay_picker_ownership_error(mgr, &dialog).await {
        return Err(warn);
    }
    if !inspect.ax_trusted {
        return Err(untrusted_warning().to_string());
    }
    let cancel = find_cancel_button(&inspect.buttons).ok_or_else(|| {
        if inspect.buttons.is_empty() {
            return empty_ax_warning().to_string();
        }
        let buttons = inspect
            .buttons
            .iter()
            .map(|b| b.label.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        format!("No Cancel button was found in the picker. Buttons: {buttons}")
    })?;
    let button = &inspect.buttons[cancel];
    let pressed = platform::press(button.handle.as_raw());
    if !pressed {
        return Err(format!("The \"{}\" button refused AXPress.", button.label));
    }
    let closure = wait_closed(dialog.owner_pid, dialog.window_id).await;
    let (dialog_closed, warning) = match closure {
        Closure::Closed => (true, None),
        Closure::Open => (
            false,
            Some(
                "The picker window is still open after the press; the dismissal may not have \
                 taken effect. Check `dialog cert` before retrying.",
            ),
        ),
        Closure::Unverified => (
            false,
            Some(
                "The press went through but picker closure could not be verified (the window \
                 list stayed unreadable); the picker may or may not have closed. Check \
                 `dialog cert` before retrying.",
            ),
        ),
    };
    Ok(press_payload(
        "dismiss",
        &dialog,
        None,
        Some(&button.label),
        dialog_closed,
        warning,
    ))
}

/// What closure verification observed after a press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Closure {
    /// A poll observed the picker gone.
    Closed,
    /// A poll observed the picker still open.
    Open,
    /// No poll could observe the picker either way (the window list stayed
    /// unreadable). Conservative: reported like `Open` for `dialogClosed`,
    /// but the warning names the uncertainty instead of claiming the picker
    /// is still open.
    Unverified,
}

/// Poll the window list until the specific `(owner_pid, window_id)` is gone
/// (or ~1s passes). An unavailable snapshot (`None`) is never treated as
/// proof of closure: it only counts toward [`Closure::Unverified`], and a
/// picker observed open by some poll yields [`Closure::Open`].
async fn wait_closed(owner_pid: u32, window_id: u32) -> Closure {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1000);
    let mut saw_open = false;
    loop {
        let state = if window_id != 0 {
            platform::window_exists(owner_pid, window_id)
        } else {
            platform::ax_picker_exists(owner_pid)
        };
        match state {
            Some(false) => return Closure::Closed,
            Some(true) => saw_open = true,
            None => {}
        }
        if std::time::Instant::now() >= deadline {
            return if saw_open {
                Closure::Open
            } else {
                Closure::Unverified
            };
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds(w: f64, h: f64) -> DialogBounds {
        DialogBounds {
            x: 0.0,
            y: 0.0,
            width: w,
            height: h,
        }
    }

    fn window(pid: u32, name: &str, w: f64, h: f64, on_screen: bool) -> WindowInfo {
        WindowInfo {
            owner_pid: pid,
            window_id: 1,
            name: name.to_string(),
            bounds: bounds(w, h),
            on_screen,
            bounds_readable: true,
        }
    }

    #[test]
    fn title_matches_localized_picker_titles() {
        assert!(matches_picker_title("Select a certificate"));
        assert!(matches_picker_title("SELECT A CERTIFICATE"));
        assert!(matches_picker_title("  Select a certificate  "));
        assert!(matches_picker_title("Zertifikat auswählen"));
        assert!(matches_picker_title("Seleccionar certificado"));
        assert!(matches_picker_title("Seleccionar un certificado"));
        assert!(matches_picker_title("Sélectionner un certificat"));
        assert!(matches_picker_title("Seleziona un certificato"));
        // Normal browser tab windows are not the picker, even at small sizes
        // or when the page title embeds the picker phrase.
        assert!(!matches_picker_title("Select a certificate - Docs"));
        assert!(!matches_picker_title(
            "Select a certificate - Google Chrome"
        ));
        assert!(!matches_picker_title("Google Chrome"));
        assert!(!matches_picker_title("Agencia Tributaria"));
        assert!(!matches_picker_title("Certificado digital - Site"));
        assert!(!matches_picker_title("Client Certificate Test"));
        assert!(!matches_picker_title("Zertifikat verwalten"));
        assert!(!matches_picker_title(""));
    }

    #[test]
    fn find_dialog_pins_owner_and_rejects_oversized_browser_windows() {
        let windows = vec![
            // An oversized window with an exact picker title must not match.
            window(42, "Select a certificate", 1920.0, 1080.0, true),
            // A small normal browser window whose page title embeds the phrase
            // must not match either.
            window(42, "Select a certificate - Docs", 800.0, 600.0, true),
            // The real picker, observed off-screen on another Space.
            window(42, "Select a certificate", 544.0, 310.0, false),
            // Another browser profile's picker: right title, wrong pid.
            window(99, "Select a certificate", 544.0, 310.0, true),
        ];
        let found = find_dialog_in(&windows, 42).expect("picker found");
        assert_eq!(found.name, "Select a certificate");
        assert_eq!(found.window_id, 1);
        // Reported, never filtered on.
        assert!(!found.on_screen);
        assert_eq!(found.bounds.width, 544.0);
        // Oversized or non-exact windows alone must not trigger a false positive.
        assert!(find_dialog_in(&windows[..2], 42).is_none());
        // A pid without a picker finds nothing.
        assert!(find_dialog_in(&windows, 7).is_none());
    }

    fn node(role: &str, label: &str, children: Vec<AxNode>) -> AxNode {
        AxNode {
            role: role.to_string(),
            label: label.to_string(),
            selected: None,
            children,
            handle: AxHandle::null(),
        }
    }

    #[test]
    fn a_browser_window_titled_like_the_picker_is_not_a_picker() {
        let page = node(
            "AXWindow",
            "Select a certificate",
            vec![
                node("AXRadioButton", "Other tab", vec![]),
                node(
                    "AXGroup",
                    "",
                    vec![node("AXWebArea", "", vec![node("AXButton", "OK", vec![])])],
                ),
            ],
        );
        assert!(has_web_content(&page));
        let picker = node(
            "AXSheet",
            "Select a certificate",
            vec![
                node("AXTable", "", vec![node("AXRow", "ADA LOVELACE", vec![])]),
                node("AXButton", "OK", vec![]),
            ],
        );
        assert!(!has_web_content(&picker));
    }

    #[test]
    fn rows_come_from_row_roles_and_ignore_standalone_static_text() {
        // Standalone prompt text outside the table and the table header row
        // ("Subject") are ignored; rows with empty AXRow labels resolve
        // their text from nested cell/static-text children while keeping
        // the AXRow role.
        let tree = node(
            "AXWindow",
            "Select a certificate",
            vec![
                node(
                    "AXStaticText",
                    "The site https://example.com requires a certificate.",
                    vec![],
                ),
                node(
                    "AXTable",
                    "",
                    vec![
                        node(
                            "AXRow",
                            "",
                            vec![node(
                                "AXCell",
                                "",
                                vec![node("AXStaticText", "Subject", vec![])],
                            )],
                        ),
                        node(
                            "AXRow",
                            "ADA LOVELACE - 12345678A",
                            vec![node(
                                "AXCell",
                                "ADA LOVELACE - 12345678A",
                                vec![node("AXStaticText", "ADA LOVELACE - 12345678A", vec![])],
                            )],
                        ),
                        node(
                            "AXRow",
                            "",
                            vec![node(
                                "AXCell",
                                "",
                                vec![node("AXStaticText", "OTHER CERT", vec![])],
                            )],
                        ),
                    ],
                ),
            ],
        );
        let rows = extract_rows(&tree);
        assert_eq!(
            rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            vec!["ADA LOVELACE - 12345678A", "OTHER CERT"]
        );
        assert!(rows.iter().all(|r| r.role == "AXRow"));
    }

    #[test]
    fn radio_button_rows_carry_selection_and_buttons_are_not_rows() {
        let tree = node(
            "AXWindow",
            "Select a certificate",
            vec![
                node(
                    "AXRadioButton",
                    "FIRST",
                    vec![node("AXStaticText", "FIRST", vec![])],
                ),
                {
                    let mut n = node("AXRadioButton", "SECOND", vec![]);
                    n.selected = Some(true);
                    n
                },
                node("AXButton", "Cancel", vec![]),
                node("AXButton", "OK", vec![]),
            ],
        );
        let rows = extract_rows(&tree);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "FIRST");
        assert_eq!(rows[0].selected, None);
        assert_eq!(rows[1].name, "SECOND");
        assert_eq!(rows[1].selected, Some(true));
        let buttons = extract_buttons(&tree);
        assert_eq!(
            buttons.iter().map(|b| b.label.as_str()).collect::<Vec<_>>(),
            vec!["Cancel", "OK"]
        );
        // The button label text is not a certificate row.
        assert!(!rows.iter().any(|r| r.name == "Cancel" || r.name == "OK"));
    }

    /// Serializes tests that replace the process-wide `last_listed` cache:
    /// the mutex protects individual calls, not a record-then-verify
    /// sequence, so two tests interleaving would each read the other's rows.
    fn listing_lock() -> &'static std::sync::Mutex<()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    #[test]
    fn row_targets_resolve_by_index_or_unique_name() {
        let _guard = listing_lock().lock().unwrap();
        let rows = vec![
            CertRow {
                name: "ADA LOVELACE - 12345678A".into(),
                detail: None,
                role: "AXRow".into(),
                selected: None,
                handle: AxHandle::null(),
            },
            CertRow {
                name: "OTHER CERT".into(),
                detail: None,
                role: "AXRow".into(),
                selected: None,
                handle: AxHandle::null(),
            },
        ];
        assert_eq!(find_row(&rows, "0", true).unwrap(), 0);
        assert_eq!(find_row(&rows, "1", true).unwrap(), 1);
        assert!(find_row(&rows, "9", true).is_err());
        assert_eq!(find_row(&rows, "other cert", true).unwrap(), 1);
        assert_eq!(find_row(&rows, " OTHER CERT ", true).unwrap(), 1);
        assert!(find_row(&rows, "nope", true).is_err());

        // Duplicate subject names are preserved and rejected by name,
        // while remaining selectable by index.
        let dup_tree = node(
            "AXWindow",
            "Select a certificate",
            vec![node(
                "AXTable",
                "",
                vec![
                    node("AXRow", "SAME SUBJECT", vec![]),
                    node("AXRow", "SAME SUBJECT", vec![]),
                ],
            )],
        );
        let dup_rows = extract_rows(&dup_tree);
        assert_eq!(dup_rows.len(), 2);
        assert_eq!(find_row(&dup_rows, "0", true).unwrap(), 0);
        assert_eq!(find_row(&dup_rows, "1", true).unwrap(), 1);
        // The duplicate-name refusal points at the index path when a
        // verified window ID exists, and at Screen Recording plus the
        // native UI when the picker is AX-only.
        let with_window = find_row(&dup_rows, "same subject", true).unwrap_err();
        assert!(with_window.contains("Select by index instead"));
        let ax_only = find_row(&dup_rows, "same subject", false).unwrap_err();
        assert!(ax_only.contains("Screen Recording"));
        assert!(ax_only.contains("native UI"));

        // Stale index check catches a re-sorted picker, a different window_id,
        // or AX-only window_id == 0.
        record_listing(42, 777, &rows);
        assert!(verify_index_fresh(42, 777, 0, &rows).is_ok());
        assert!(verify_index_fresh(42, 888, 0, &rows).is_err());
        assert!(verify_index_fresh(42, 0, 0, &rows).is_err());
        let swapped = vec![rows[1].clone(), rows[0].clone()];
        assert!(verify_index_fresh(42, 777, 0, &swapped).is_err());
    }

    #[test]
    fn duplicate_subjects_refuse_index_selection_without_a_secondary_identifier() {
        let _guard = listing_lock().lock().unwrap();
        // Two rows sharing a Subject and no Issuer column: a re-sorted
        // picker would confirm a different certificate, so index selection
        // refuses instead of guessing.
        let dup_rows = vec![
            CertRow {
                name: "SAME SUBJECT".into(),
                detail: None,
                role: "AXRow".into(),
                selected: None,
                handle: AxHandle::null(),
            },
            CertRow {
                name: "SAME SUBJECT".into(),
                detail: None,
                role: "AXRow".into(),
                selected: None,
                handle: AxHandle::null(),
            },
        ];
        record_listing(42, 777, &dup_rows);
        let err = verify_index_fresh(42, 777, 0, &dup_rows).unwrap_err();
        assert!(err.contains("ambiguous"));
        assert!(err.contains("native UI"));

        // With a secondary identifier (Issuer column) a re-sorted picker is
        // caught: the cached identity at index 0 no longer matches the row.
        let detailed = vec![
            CertRow {
                name: "SAME SUBJECT".into(),
                detail: Some("Issuer A".into()),
                role: "AXRow".into(),
                selected: None,
                handle: AxHandle::null(),
            },
            CertRow {
                name: "SAME SUBJECT".into(),
                detail: Some("Issuer B".into()),
                role: "AXRow".into(),
                selected: None,
                handle: AxHandle::null(),
            },
        ];
        record_listing(42, 777, &detailed);
        assert!(verify_index_fresh(42, 777, 0, &detailed).is_ok());
        let swapped = vec![detailed[1].clone(), detailed[0].clone()];
        assert!(verify_index_fresh(42, 777, 0, &swapped).is_err());

        // Two rows sharing Subject AND secondary identifier: a re-sorted
        // picker still swaps them undetected, so index selection refuses.
        let identical = vec![
            CertRow {
                name: "SAME SUBJECT".into(),
                detail: Some("SAME ISSUER".into()),
                role: "AXRow".into(),
                selected: None,
                handle: AxHandle::null(),
            },
            CertRow {
                name: "SAME SUBJECT".into(),
                detail: Some("SAME ISSUER".into()),
                role: "AXRow".into(),
                selected: None,
                handle: AxHandle::null(),
            },
        ];
        record_listing(42, 777, &identical);
        let err = verify_index_fresh(42, 777, 0, &identical).unwrap_err();
        assert!(err.contains("ambiguous"));
        assert!(err.contains("native UI"));
    }

    #[test]
    fn rows_carry_the_secondary_column_as_detail() {
        // The header row ("Subject" / "Issuer") contributes no row; the
        // certificate row keeps its Subject as name and its Issuer as detail.
        let tree = node(
            "AXWindow",
            "Select a certificate",
            vec![node(
                "AXTable",
                "",
                vec![
                    node(
                        "AXRow",
                        "",
                        vec![
                            node("AXCell", "", vec![node("AXStaticText", "Subject", vec![])]),
                            node("AXCell", "", vec![node("AXStaticText", "Issuer", vec![])]),
                        ],
                    ),
                    node(
                        "AXRow",
                        "",
                        vec![
                            node(
                                "AXCell",
                                "",
                                vec![node("AXStaticText", "ADA LOVELACE", vec![])],
                            ),
                            node(
                                "AXCell",
                                "",
                                vec![node("AXStaticText", "CN = Example CA", vec![])],
                            ),
                        ],
                    ),
                ],
            )],
        );
        let rows = extract_rows(&tree);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "ADA LOVELACE");
        assert_eq!(rows[0].detail.as_deref(), Some("CN = Example CA"));
    }

    #[test]
    fn confirm_and_cancel_labels_resolve() {
        let buttons = vec![
            ButtonInfo {
                label: "Cancel".into(),
                handle: AxHandle::null(),
            },
            ButtonInfo {
                label: "OK".into(),
                handle: AxHandle::null(),
            },
        ];
        assert_eq!(find_confirm_button(&buttons), Some(1));
        assert_eq!(find_cancel_button(&buttons), Some(0));
        let select_variant = vec![ButtonInfo {
            label: "Select".into(),
            handle: AxHandle::null(),
        }];
        assert_eq!(find_confirm_button(&select_variant), Some(0));
        assert_eq!(find_confirm_button(&buttons[..1]), None);
        let localized = vec![
            ButtonInfo {
                label: "Cancelar".into(),
                handle: AxHandle::null(),
            },
            ButtonInfo {
                label: "Aceptar".into(),
                handle: AxHandle::null(),
            },
        ];
        assert_eq!(find_cancel_button(&localized), Some(0));
        assert_eq!(find_confirm_button(&localized), Some(1));
    }

    #[test]
    fn cert_payload_shape() {
        let dialog = NativeDialog {
            owner_pid: 42,
            title: "Select a certificate".into(),
            window_id: 7,
            bounds: bounds(544.0, 310.0),
            on_screen: false,
            cg_metadata_available: true,
        };
        let rows = vec![CertRow {
            name: "CERT".into(),
            detail: None,
            role: "AXRow".into(),
            selected: Some(true),
            handle: AxHandle::null(),
        }];
        let buttons = vec![ButtonInfo {
            label: "OK".into(),
            handle: AxHandle::null(),
        }];
        let open = cert_payload(
            Some(&dialog),
            Some(true),
            Some(&rows),
            Some(&buttons),
            Some(true),
            None,
        );
        assert_eq!(open["kind"], "cert");
        assert_eq!(open["open"], true);
        assert_eq!(open["dialog"]["title"], "Select a certificate");
        assert_eq!(open["dialog"]["windowId"], 7);
        assert_eq!(open["dialog"]["bounds"]["width"], 544.0);
        assert_eq!(open["dialog"]["onScreen"], false);
        // owner_pid stays internal.
        assert!(open["dialog"].get("ownerPid").is_none());
        assert_eq!(open["rows"][0]["index"], 0);
        assert_eq!(open["rows"][0]["name"], "CERT");
        // No secondary column: detail stays null, not a fabricated value.
        assert_eq!(open["rows"][0]["detail"], Value::Null);
        assert_eq!(open["rows"][0]["selected"], true);
        assert_eq!(open["buttons"], json!(["OK"]));
        assert_eq!(open["accessibilityTrusted"], true);

        // Untrusted: no rows key, the warning says why.
        let untrusted = cert_payload(
            Some(&dialog),
            Some(true),
            None,
            None,
            Some(false),
            Some("why"),
        );
        assert_eq!(untrusted["open"], true);
        assert_eq!(untrusted["accessibilityTrusted"], false);
        assert!(untrusted.get("rows").is_none());
        assert_eq!(untrusted["warning"], "why");

        // Closed dialog.
        let closed = cert_payload(None, Some(false), None, None, None, None);
        assert_eq!(closed["open"], false);
        assert!(closed.get("dialog").is_none());
        assert!(closed.get("rows").is_none());
        assert!(closed.get("accessibilityTrusted").is_none());

        // Several pickers open but none pinned: open stays true next to the
        // ambiguity warning instead of contradicting it with false.
        let ambiguous = cert_payload(None, Some(true), None, None, Some(true), Some("why"));
        assert_eq!(ambiguous["open"], true);
        assert!(ambiguous.get("dialog").is_none());
        assert_eq!(ambiguous["warning"], "why");

        // Unverified state (failed scan or unreadable AX tree): null, not false.
        let unverified = cert_payload(None, None, None, None, None, Some("why"));
        assert!(unverified["open"].is_null());
        assert!(unverified.get("dialog").is_none());
        assert_eq!(unverified["warning"], "why");

        // A detected dialog with an unverified open state keeps both:
        // open serializes independently of the dialog metadata.
        let unknown_open_with_dialog =
            cert_payload(Some(&dialog), None, None, None, Some(true), Some("why"));
        assert!(unknown_open_with_dialog["open"].is_null());
        assert_eq!(
            unknown_open_with_dialog["dialog"]["title"],
            "Select a certificate"
        );

        // Unreadable selection state stays null, not false.
        let unknown = vec![CertRow {
            name: "X".into(),
            detail: None,
            role: "AXRow".into(),
            selected: None,
            handle: AxHandle::null(),
        }];
        let payload = cert_payload(
            Some(&dialog),
            Some(true),
            Some(&unknown),
            None,
            Some(true),
            None,
        );
        assert_eq!(payload["rows"][0]["selected"], Value::Null);

        // A readable secondary column is exposed as detail.
        let detailed = vec![CertRow {
            name: "X".into(),
            detail: Some("CN = Example CA".into()),
            role: "AXRow".into(),
            selected: Some(true),
            handle: AxHandle::null(),
        }];
        let with_detail = cert_payload(
            Some(&dialog),
            Some(true),
            Some(&detailed),
            None,
            Some(true),
            None,
        );
        assert_eq!(with_detail["rows"][0]["detail"], "CN = Example CA");
    }

    #[test]
    fn press_payload_shape() {
        let dialog = NativeDialog {
            owner_pid: 42,
            title: "Select a certificate".into(),
            window_id: 7,
            bounds: bounds(544.0, 310.0),
            on_screen: true,
            cg_metadata_available: true,
        };
        let ok = press_payload("select", &dialog, Some("CERT"), Some("OK"), true, None);
        assert_eq!(ok["kind"], "certPress");
        assert_eq!(ok["action"], "select");
        assert_eq!(ok["row"], "CERT");
        assert_eq!(ok["button"], "OK");
        assert_eq!(ok["dialogClosed"], true);
        assert!(ok.get("warning").is_none());

        let warned = press_payload(
            "dismiss",
            &dialog,
            None,
            Some("Cancel"),
            false,
            Some("still open"),
        );
        assert_eq!(warned["action"], "dismiss");
        assert_eq!(warned["dialogClosed"], false);
        assert_eq!(warned["warning"], "still open");
        assert!(warned.get("row").is_none());
    }

    #[test]
    fn blocking_note_names_the_dialog_and_the_commands() {
        let dialog = NativeDialog {
            owner_pid: 42,
            title: "Select a certificate".into(),
            window_id: 7,
            bounds: bounds(544.0, 310.0),
            on_screen: false,
            cg_metadata_available: true,
        };
        let note = blocking_note(&dialog);
        assert!(note.contains("Select a certificate"));
        assert!(note.contains("window 7"));
        assert!(note.contains("another Space"));
        assert!(note.contains("dialog cert select"));
        assert!(note.contains("dialog cert dismiss"));
    }

    #[test]
    fn ambiguous_note_names_the_commands_and_omits_empty_id_lists() {
        let note = ambiguous_blocking_note(&[7, 9]);
        assert!(note.contains("windowIds: 7, 9"));
        assert!(note.contains("dialog cert select"));
        // AX-only ambiguity has no window ids: the note must not print an
        // empty "(windowIds: )" clause.
        let bare = ambiguous_blocking_note(&[]);
        assert!(!bare.contains("windowIds"));
        assert!(bare.contains("Multiple native certificate pickers are open"));
        assert!(bare.contains("dialog cert dismiss"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn window_correlation_keeps_only_the_detected_window() {
        let candidates = [(0, 7u32), (1, 9u32)];
        // A detected CG window keeps only its own AX target, so a same-titled
        // picker that replaced it between the scans is not accepted.
        assert_eq!(platform::correlate_window_ids(&candidates, 7), vec![0]);
        // A replacement window with another id correlates to nothing.
        assert_eq!(
            platform::correlate_window_ids(&candidates, 11),
            Vec::<usize>::new()
        );
        // The AX-only fallback (no CG window) keeps every candidate.
        assert_eq!(platform::correlate_window_ids(&candidates, 0), vec![0, 1]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_bridge_symbols_resolve() {
        // The private `_AXUIElementGetWindow` symbol must resolve through
        // dlsym: a missing symbol makes `load()` fail and every native call
        // degrade to "unavailable", including a failed CG window scan.
        assert!(!platform::picker_windows(0).scan_failed);
    }

    #[test]
    fn fallback_refuses_when_one_scan_is_unavailable() {
        let tree = node("AXWindow", "Select a certificate", vec![]);
        // A confirmed no-match on pid 1 plus a picker on pid 2: the fallback
        // acts on pid 2's picker.
        let found = |pid: u32| {
            if pid == 2 {
                AxLookup::Found(tree.clone())
            } else {
                AxLookup::NotFound
            }
        };
        assert!(matches!(
            ax_fallback_picker_with(&[1, 2], found),
            AxFallback::Found(_, _, _)
        ));
        // An unreadable scan on pid 1 never proves absence: refuse even
        // though pid 2 has a picker.
        let unavailable = |pid: u32| {
            if pid == 2 {
                AxLookup::Found(tree.clone())
            } else {
                AxLookup::Unavailable
            }
        };
        assert!(matches!(
            ax_fallback_picker_with(&[1, 2], unavailable),
            AxFallback::Unavailable
        ));
        // An unreadable scan with no confirmed picker anywhere also refuses.
        let all_unavailable = |_: u32| AxLookup::Unavailable;
        assert!(matches!(
            ax_fallback_picker_with(&[1, 2], all_unavailable),
            AxFallback::Unavailable
        ));
        // Two pickers stay ambiguous.
        let both = |_: u32| AxLookup::Found(tree.clone());
        assert!(matches!(
            ax_fallback_picker_with(&[1, 2], both),
            AxFallback::Ambiguous
        ));
    }
}
