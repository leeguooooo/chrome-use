# Native browser dialogs (TLS certificate selection)

chrome-use drives Chrome over the DevTools Protocol. CDP exposes JavaScript
dialogs (`alert`, `confirm`, `prompt`, `beforeunload`) as
`Page.javascriptDialogOpening`, surfaced through `pending_dialog` state and
`chrome-use dialog accept|dismiss|status`, and auto-dismissed per
`auto_dialog` (`cli/src/native/actions.rs`).

Chrome's native dialogs are invisible to CDP. The TLS client-certificate
picker has no CDP event at all: the bundled protocol surface only knows
`FedCm.dialogShown`, `Page.javascriptDialogOpening`,
`Page.fileChooserOpened` and `Security.certificateError`. When a site requests
a client certificate and more than one installed certificate matches the
server's CA list, Chrome opens a native window titled "Select a certificate"
(a separate on-screen window owned by the browser process, not a sheet inside
the tab window). The tab stays `status: loading` and CDP commands time out
while the picker blocks the handshake.

## Observed behaviour (macOS)

- Trigger: a site sends `CertificateRequest`; two or more matching client
  certificates exist in the keychain; Chrome opens "Select a certificate"
  (verified: a standalone window, e.g. 544x310 points, owned by the browser
  pid, listed alongside normal tab windows).
- The rows are the client certificate names (e.g. "ADA LOVELACE - 12345678A");
  the buttons are "Cancel" and "OK" (an older observation also saw "Select";
  both and localized equivalents are accepted as confirm labels).
- While it is open, the tab reports `status: loading` and `Runtime.evaluate`
  over the relay times out; `dialog status` reports no pending JS dialog.
- The picker is a regular window in the window list, so it can be found by
  exact title and owner pid without Accessibility permission (on macOS 10.15+,
  reading another app's `kCGWindowName` requires Screen Recording permission on
  the calling process or its host terminal; when Screen Recording is absent but
  Accessibility is trusted, `dialog cert` falls back to scanning `AXWindows`).
- The picker was once observed sitting on a Space the display was not
  showing: the window list still reports it, with its `onScreen` flag false.
  Detection therefore matches every window of the browser pid and reports
  `onScreen`, never filters on it.

## Implemented commands (macOS; other platforms report "not supported")

`cli/src/native/native_dialog.rs` implements the bridge. Detection runs
`CGWindowListCopyWindowInfo` over all windows of the browser pid and matches
dialog-sized windows case-insensitively against localized picker titles
("select a certificate", "zertifikat auswählen", "seleccionar certificado",
"seleccionar un certificado", "sélectionner un certificat",
"seleziona un certificato"); this works on a locked screen (note: on macOS
10.15+, `kCGWindowName` for other apps requires Screen Recording permission on
the calling process or its host terminal). Reading rows and selecting/pressing
buttons runs through the Accessibility API (`AXUIElementCreateApplication`,
`AXUIElementCopyAttributeValue`, `AXUIElementSetAttributeValue`,
`AXUIElementPerformAction`), gated on `AXIsProcessTrusted`.

- `chrome-use dialog cert`: list the picker, its rows (`index`, `name`,
  `detail` (secondary column such as Issuer, null when the picker exposes one
  column only), `selected`, null when the state is not readable), and its
  buttons.
- `chrome-use dialog cert select <index|name>`: select the row
  (`AXSelected = true`, falling back to `AXPress`), then press the confirm
  button ("OK" / "Select" / localized equivalent), then re-read the window
  list: `dialogClosed` is the observed effect, not the press's return value.
  If selection fails or cannot be verified, the picker stays open. Index selection needs a
  verified CG windowId (Screen Recording permission) and re-verifies the
  cached `dialog cert` listing for the exact picker, comparing each row's
  secondary identifier (`detail`) when Chrome exposes one; duplicate Subjects
  without a secondary identifier refuse index selection instead of confirming
  a possibly re-sorted row.
- `chrome-use dialog cert dismiss`: press "Cancel" (or localized equivalent),
  same verification.
- `chrome-use dialog status`: additionally reports the native dialog as
  `nativeDialog: {title, windowId, bounds, onScreen}` next to the JS dialog
  state when one is open.
- A relay timeout on a loading tab runs the same detection and appends a
  note naming the dialog (`blocking_note`), so the timeout explains itself
  instead of reading as a hung page.

JSON shape of `dialog cert` while the picker is open and Accessibility trust
is granted:

```json
{
  "kind": "cert",
  "open": true,
  "dialog": {
    "title": "Select a certificate",
    "windowId": 123,
    "bounds": { "x": 0, "y": 0, "width": 544, "height": 310 },
    "onScreen": true
  },
  "accessibilityTrusted": true,
  "rows": [
    { "index": 0, "name": "ADA LOVELACE - 12345678A", "selected": true }
  ],
  "buttons": ["Close", "Certificate Information", "Cancel", "OK"]
}
```

Without Accessibility trust the payload keeps the dialog and sets
`accessibilityTrusted: false` plus a warning; rows and buttons are omitted
rather than empty, so an empty list never reads as "no certificates". With no
picker open: `{ "kind": "cert", "open": false }`. On other platforms:
`open: false` plus a "macOS-only" warning. When several pickers are open but
none can be pinned to a single `dialog` object (AX-only ambiguity), the
payload reports `open: true` next to the multiple-pickers warning and omits
`dialog`, so the JSON never contradicts its own warning. When the state could
not be verified at all (failed window-list scan or unreadable Accessibility
tree), `open` is JSON null: unknown, not absent.

On the shared relay Chrome the daemon did not launch, a picker window belongs
to whichever tab opened it and `inspect` only sees process ids and the
picker's geometry, so listing and answering refuse until ownership is
verified: exactly one normal Chrome window may contain the picker's centre
(the picker sits centred over the window that opened it; CG bounds cannot
separate profiles inside one browser process, so a second containing window
fails closed), and that window must hold a tab this session created or
adopted (`relay_owns_picker`; Chrome's `windowId` space is not the Core
Graphics one). The owned window must bind to the same Chrome process as the
picker (Core Graphics window rectangles), so a Beta/Canary picker lying
inside this window is refused; several matching processes or an unreadable
candidate window list fail closed too. Because `chrome.windows.getAll` is
profile-filtered, the Core Graphics window list (not profile-filtered) must
show exactly one window other than the picker containing the picker's
centre, and it must be the owned window: another profile's overlapping
window fails closed. Unreadable window rows (optional Chrome API fields),
unreadable tab lists, an unbound window and no candidate window all fail
closed. A picker known only through Accessibility (no verified CG windowId,
hence no bounds) cannot be placed in a window either and reports the Screen
Recording warning.

`dialog accept|dismiss|status` keep handling JS dialogs; CDP stays the
primary route and the native path adds nothing to CDP flows.

## When Accessibility exposes no rows (locked screen or inactive Space)

While the macOS screen is locked or the picker sits on an inactive Space,
`CGWindowListCopyWindowInfo` still detects the picker (often with
`onScreen: false`), but Chrome's `AXWindows` returns empty. In that state
`dialog cert` reports the detected dialog with empty rows/buttons and a
warning, and `dialog cert select` refuses instead of guessing.

Unlock the screen or ask the user to bring the picker window into view, then
retry `dialog cert`. If the AX tree still exposes no rows on a given setup,
fallbacks in order:

1. Ask the user to unlock the screen or bring Chrome into view and operate the
   picker manually. Only when the user explicitly authorized activating the tab,
   activate the owning window with `chrome-use tab select <tab> --activate`
   (note: `dialog.bounds` is the outer native window rectangle and `chrome-use
   click` sends CDP input to the page viewport, not to native windows, so native
   clicks require an OS input/accessibility client that locates controls in the
   exact picker window).
2. Press Return or Escape only after verifying that the picker window itself
   has keyboard focus and, for Return, that the intended certificate is
   selected (prefer asking the user to verify both rather than guessing).
3. Use an external OS accessibility client such as the `peekaboo` CLI, pinned
   to the same browser pid/window.

## Windows

The picker is also a native window there. Detection can use
`EnumWindows`/`GetWindowText` (Win32, already linked through
`focus_recovery/windows_desktop.rs`). Acting on it needs UI Automation or
coordinates; defer to a later change. Today the commands degrade to the
"not supported" payload instead of guessing.

## Fallback without Accessibility trust

When the daemon lacks Accessibility trust, the picker can still be driven
from outside through any OS accessibility client (for example the `peekaboo`
CLI): list windows for the browser pid, find the titled picker window, click
its buttons by label. Pin the target to the exact pid/window so a second
profile or another app's same-titled window is never mistaken for the
target's. The untrusted `dialog cert` warning names this fallback.

## Rules

- `dialog cert select` signs the user in with that certificate (often an eID
  or work identity): ask the user first, naming the site and the certificate,
  and `dialog cert dismiss` when they decline.
- JS dialogs keep using `chrome-use dialog`; the native path adds nothing to
  CDP flows.
- Never assume the frontmost window owns the picker; pin the owner pid.
- The picker blocks the handshake, so a loading tab with timed-out CDP
  commands is the signal to look for a native dialog, not to retry the
  action blindly.
- A press is only done when the window list says the picker is gone; a press
  that goes through but leaves the window open, or whose closure stays
  unverifiable because the window list stayed unreadable, reports a warning
  naming the uncertainty instead of claiming the picker is still open.