# Command Reference

Complete reference for all chrome-use commands. For quick start and common patterns, see SKILL.md.

## Navigation

```bash
chrome-use open            # Launch browser (no navigation); stays on about:blank.
                              # Pair with `network route`, `cookies set --curl`, or
                              # `addinitscript` to stage state before the first navigation.
chrome-use open <url>      # Launch + navigate (aliases: goto, navigate)
                              # Supports: https://, http://, file://, about:, data://
                              # Auto-prepends https:// if no protocol given
                              # Chrome's error page (DNS, refused, TLS) fails with
                              # navigation_incomplete and the error code, exit 1
chrome-use back            # Go back
chrome-use forward         # Go forward
chrome-use reload          # Reload page
chrome-use pushstate <url> # SPA client-side navigation. Auto-detects
                              # window.next.router.push (triggers RSC fetch on Next.js);
                              # falls back to history.pushState + popstate/navigate events.
chrome-use close           # Close browser (aliases: quit, exit)
                              # Reports tabsClosed + verifiedAbsent; fails with
                              # `close incomplete` if a tab is still open
chrome-use connect 9222    # Connect to browser via CDP port
```

With ab-connect 0.5.18 or newer, a `Page.navigate` relay timeout on a blocked
renderer retries the same explicit URL through `chrome.tabs.update`. The
command reports a warning and preserves the session instead of requiring a
restart. On macOS, `--launch` also disables `MacAppCodeSignClone` so a killed
automation browser does not leave an APFS code-sign clone behind.

In your Chrome (the extension relay), `open <url>` reaches the page the way a
person would, because a tab the extension navigates sends
`Sec-Fetch-Site: cross-site` even to the same site:
- the session's first `open`, when it is the first command of the session,
  and `open --new-tab` open a tab **at** the URL, as `tab new <url>` does
  (`Sec-Fetch-Site: none`, one history entry); a tab from `tab new` or
  `window new`, or one an earlier command (`set viewport`, ...) has used,
  is navigated in place;
- an `open` to another page of the **same origin** is started from the page
  itself, like a link click (`same-origin`, `Sec-Fetch-User: ?1`, the page as
  referrer), keeping the tab's history and `sessionStorage`; a client-side
  router that handles it returns at once;
- an `open` to another site navigates the tab in place, as before
  (`cross-site`).
The reply's `navigation` says which (`new-tab`, `in-page`; absent when the
tab was navigated in place). With UA, init scripts, routes or `--headers` set,
a new tab still starts blank so that setup reaches its first request.

Semantic `find role/text/label/placeholder/alt/title/testid` requires exactly one visible match, including locate-only queries. Ambiguity returns up to eight candidates with visible state and selector/context hints; no action is dispatched and input values are omitted. Narrow `--name`/`--exact`, or use `--within <CSS|@ref>` to restrict the query to exactly one container. A scope must belong to the active tab's main document; cross-frame refs and an explicitly selected iframe are refused; use direct frame refs or `frame main`. `find first/last/nth` explicitly selects an order and keeps its existing behavior. A plain CSS selector or XPath given to an action (`click`, `fill`, `type`, `hover`, `check`, `select`, `drag` …) must match exactly one element too: one that matches several is refused with code `selector_ambiguous`, listing the first five matches with their text and position, and nothing is done. Narrow it, use a `@ref`, or choose by index with `find nth <index> <selector> <action>`; `AGENT_BROWSER_STRICT_SELECTORS=0` (read when the session's daemon starts) restores first-match for old scripts. Roles and label names use Chrome accessibility data, including `aria-labelledby`; a semantic query re-resolves on each call. A detached target before dispatch fails safely; uncertain actions are never replayed.

The existing `chrome_use_find` tool in `mcp --tools all` accepts `within` with the same unique-scope rules; tool count is unchanged. `text` for fill/type is passed literally, including `--name --observe`, rather than parsed as CLI options.

Semantic find retains the existing `--observe` unsupported warning; use one `batch` containing the scoped find action and a task-specific `get text` receipt when both are known. The MCP find tool does not advertise an observe field.

Discover a scope from the page first: `find query "Beta account"` returns candidate selector anchors; choose the article/container corresponding to that heading, then use `find role button click --name Save --exact --within "<returned-selector>"`. Inspect an ambiguous scope with `snapshot -s "<selector>"` and narrow it rather than accepting the first container. Unknown semantic-find options and duplicate `--within` are refused; use `find label Email fill -- --name` to enter literal flag-looking text. `--exact false` requests substring matching.

### Pre-navigation setup (one-turn batch)

```bash
chrome-use batch \
  '["open"]' \
  '["network","route","*","--abort","--resource-type","script"]' \
  '["cookies","set","--curl","cookies.curl","--domain","localhost"]' \
  '["navigate","http://localhost:3000/target"]'
```

`open` with no URL gives you a clean launch so any interception, cookies,
or init scripts you register take effect on the *first* real navigation.
Use for SSR-only debug (`--resource-type script`), protected-origin auth,
or capturing fresh `react suspense`/`vitals` state without noise from a
prior page.

## Snapshot (page analysis)

```bash
chrome-use snapshot            # Full accessibility tree
chrome-use snapshot -i         # Interactive elements only (recommended)
chrome-use snapshot -c         # Compact output
chrome-use snapshot -d 3       # Limit depth to 3
chrome-use snapshot -s "#main" # Scope to CSS selector
chrome-use snapshot -i --dom   # Actionable elements from a DOM walk (open + closed shadow roots); automatic when the AX tree has no refs
chrome-use snapshot -i -f "SSH|Save"   # Keep matching lines + ancestor context (refs intact)
chrome-use snapshot -i --diff  # Only what changed since this session's last snapshot of the same page
chrome-use snapshot -i --max-bytes 4000   # Cap the tree; cuts between nodes, reports what it omitted
chrome-use snapshot -i --max-bytes 4000 --from 70   # Read on from where the last one stopped
chrome-use snapshot -i --settle-ms 3000   # Raise the pre-capture wait ceiling (default 1000ms)
chrome-use snapshot -i --no-settle         # Capture now, without waiting for the page to stop changing
chrome-use snapshot -i --with-screenshot ./page.png   # Tree on stdout + pixels on disk, from the same settled moment
chrome-use read <url>          # Fetch a URL as agent-readable markdown/text (prefers .md/llms.txt, HTML→markdown fallback)
chrome-use read                # No URL: read the rendered DOM of the active tab
chrome-use read <url> --outline        # Heading outline only
chrome-use read <url> --filter auth    # Keep sections/headings matching text
chrome-use read <url> --links          # Append a `## Links` list of absolute URLs (first 100, unique; --max-links <n> up to 1000; says how many it left out)
chrome-use read <url> --llms index     # Nearest llms.txt (or --llms full); --raw for the untouched body; --json for metadata+content
```

## Sessions

```bash
chrome-use --session work session name --json                   # read the name and label
chrome-use --session work session name "Order tracking" --json  # set the name
chrome-use --session work session name --clear                  # clear this session's name only
```

The first browser command over the default extension connection normally joins
the project group. A fresh session started with `--browser` skips that step.
Once joined, setting a name updates the shared title. In JSON, `name` is this
session's own name (or null) and `label` is the stored title requested for new
tabs, including the ✦ mark. Renaming open groups is best effort. On a label
change, `renamedExistingGroup` reports whether the extension renamed at least
one group. It is also true if the label stayed the same, without a live check.
For a literal title starting with a dash, use `session name -- --draft` only
when `chrome-use session --help` documents this separator.

## Accessibility actions (beyond a click)

```bash
chrome-use actions @e7         # what this element supports besides a click
chrome-use do @e7 expand       # perform one of exactly those
chrome-use do @e6 increment    # step a spinbutton/slider
```

`actions` reads the element's live accessibility state: `expand`/`collapse` for a
disclosure, `showMenu` for a control that opens one, `increment`/`decrement` over a
value range, `toggle` for a pressable control. `do` refuses anything outside that
set rather than doing something adjacent, and reports the set again afterwards so a
control that refused to move does not read as success.

**Only `expand`/`collapse` can be confirmed afterwards**, because the element must
then offer the opposite action. For `showMenu`, `toggle`, `increment` and
`decrement` the tree looks the same whether the control responded or ignored the
click, so `do` marks those `·` instead of `✓` and sets `confirmed: null` in JSON
— dispatched, outcome unknown. Read the page before treating one as done. Do not
read `confirmed: null` as success.

## Interactions (use @refs from snapshot)

After a successful trusted insertion, contenteditable `fill` keeps focus on the editor without synthetic `change` or `focusout` events. If read-back fails, it reports the failure instead of overwriting the editor DOM. Use the page's own save or commit action when needed.

`dblclick` uses two trusted pointer clicks and verifies delivery to the target. Covered, disabled, transformed-frame and unmappable cross-origin targets are refused; no synthetic fallback is used. If the target changes after the first click, the second is stopped. JSON includes `dispatch: "pointer"` and `verified`; an unverified delivery carries a warning. Inspect the page before retrying an interrupted or unverified action. `AGENT_BROWSER_CLICK_MODE=dom` is not supported for double-clicks.

When a hidden Monaco module API can be matched to the requested editor, `fill` uses native input and verifies that exact live model (`engine: monaco-native`); `get value` reads the same model without copy or paste. This path does not use the system clipboard. The same path covers completed exports retained by the Monaco 0.52 minified AMD loader after its public globals are removed. Discovery reads a bounded module table without invoking the loader, module factories or accessors; it does not load modules or make requests. The native select-all must cover the complete live model before insertion. A changed model, lost focus, incomplete selection or mismatched readback is an error, with no clipboard retry after input. If no exact model API is found, `fill` and `get value` refuse before clipboard access. Only after the user accepts temporary system clipboard changes, add `--allow-clipboard-fallback` to that command. The flag is supported only by these two commands, is not persistent, and never permits fallback after native input or model verification fails. The opted-in fallback emits a warning: comparison/restoration is not atomic and can overwrite a concurrent clipboard write. Monaco clipboard fallback keeps transaction state in a private closure and removes temporary listeners on completion, setup errors, or a 60-second lease expiry while the document survives. The backup uses independent Blob-backed items because browser-backed ClipboardItems may expire after a write. An empty or unreadable backup is refused before staging. Contents are compared before further input and before restoration; changes or uncertain ownership stop the operation. Restoration is read back and verified. Only formats exposed by the Web Clipboard API can be backed up; native application metadata is not preserved. A restore failure is an error, even if the editor changed. Context loss can prevent restoration, and clipboard comparison/write is not atomic; avoid concurrent clipboard use.

Place the opt-in after the required text/selector, as the last option; `--` ends editor option parsing, and a mandatory fill value equal to the flag remains literal text. Clipboard action-policy and confirmation rules still apply. Approval never overrides a hard deny, and extension-held site requests require the user’s actual extension decision. Approval for document, input and clipboard operations binds the original owned target and fresh HTTP(S) renderer security origin; missing or opaque origins refuse. Explicit HTTP(S) navigation binds its original target (if any) and immutable destination, so approval works from about:blank or a cold start. The existing `tab new` API accepts HTTP(S) or its default about:blank, and `window new` creates only its declared about:blank target. These creation commands bind their action and destination and create a new owned target after approval. A nonblank window URL is refused; use `tab new <https-url>` for a URL. With no original owned target or with `--new-tab`, it creates a new owned target and preserves pages that appeared while approval was pending. For a named navigation target, first select it with `chrome-use tab <target>`; approval refuses an active-target mismatch. JavaScript URLs and in-page SPA actions require document-origin verification. `read <http(s) URL>` binds the original URL and arguments independently of browser presence. An explicit HTTP read URL uses no tab routing or forced adoption; reads without a URL still depend on the current document for approval. HTTP resources use the `read` category; file domain rules are checked even without a browser. Field policy checks use the intended target’s saved refs and iframe sessions; missing or unreadable context refuses before input.

```bash
chrome-use click @e1           # Click
chrome-use click @e1 --background-link --follow # per-click background handling when the setting is off or cross-site
chrome-use click @e1 --new-tab # Click and open in new tab
chrome-use dblclick @e1        # Double-click
chrome-use focus @e1           # Focus element
chrome-use fill @e2 "text"     # Clear and type
chrome-use fill @e2 "text" --allow-clipboard-fallback # Explicit legacy Monaco opt-in
chrome-use get value @e2 --allow-clipboard-fallback  # Same per-command permission
chrome-use fill @e3 --from-env PW  # Value from an env var a password manager set (`bwu run --env PW=…`); never echoed
chrome-use type @e2 "text"     # Type without clearing (add --clear to clear first, --delay <ms> for per-key delay)
chrome-use select-text @e2 "confirm" --prefix "please "   # Select one run of text inside the field (prefix/suffix disambiguate; they are not selected)
chrome-use select-text @e2 "Hi Sam," --cursor-after       # Place the caret instead of selecting, so the next `type` continues there
chrome-use paste $'line one\nline two' --selector @e2     # Paste ($'...' so the shell sends a real newline; the clipboard is untouched)
chrome-use paste "<b>bold</b>" --format html --selector @e2  # Paste as text/html; --format md inserts Markdown source as plain text
chrome-use press Enter         # Press key at current focus (alias: key); output names the target; ⚠ warns when the page has no listener for a JS-only key
chrome-use press Enter --selector @e2  # Focus the target first (alias: --on)
chrome-use press Control+a     # Key combination
chrome-use keydown Shift       # Hold key down
chrome-use keyup Shift         # Release key
chrome-use hover @e1           # Hover with the real pointer; ✓ only when a trusted pointer event reached the element
chrome-use bringToFront        # Surface the active tab (tabs are driven in the background, where document.visibilityState stays 'hidden')
chrome-use check @e1           # Check checkbox
chrome-use uncheck @e1         # Uncheck checkbox
chrome-use select @e1 "value"  # Select by value/label; trusted type-ahead keys on web pages, else (and as a reported fallback) the native setter; --json "engine"
chrome-use select @e1 "a" "b"  # Select multiple options
chrome-use scroll down 500     # Scroll page (default: down 300px)
chrome-use scroll down --until "#footer"  # Step until target (selector/@ref/text=) is in view;
                                          # --until-text "…", --max-steps 30, --timeout <ms>
chrome-use scrollintoview @e1  # Scroll element into view (alias: scrollinto)
chrome-use drag @e1 @e2        # Drag and drop
chrome-use upload @e1 file.pdf # Upload files; consumed/cleared dropzones warn but succeed
chrome-use upload @e1 file.pdf --expect-origin https://example.com # Only to an input on that site's own page Out-of-process frames use their own origin. Same-process child frames are refused.
```

Drag mode follows the current session connection and target frame; an extension running in another Chrome profile does not change a launched browser’s drag mode.

`type` checks whether text readback contains what was typed. For ordinary text,
a mismatch with empty or unchanged readback is an error (exit 1). Text containing
Enter, carriage return or Tab is exempt from that error. Other mismatches produce
a ⚠ warning (exit 0, JSON `readBack`).
Empty/unchanged readback errors report character counts instead of quoting the text. The comparison collapses whitespace and removes some zero-width characters; a warning-free result does not confirm literal text retention. Whitespace-only input, an unreadable/non-editable target, or a failed readback probe can return success without `readBack` or a warning. The `--enter` commit path also skips this readback check. Inspect the field when verification is unavailable.

`fill` mismatches are errors; values may be
hidden or shown as character counts depending on the field and engine.
Neither result proves an input restriction. Rich editors can retain characters
in inline elements that plain-text readback omits. Inspect the field before
retrying or changing the text. `press` warns (exit 0, JSON `keyListeners`)
when a JavaScript-only key (Arrow/Home/End/PageUp/PageDown on a text field,
Escape, Enter on a bare input outside a form) finds no keydown/keyup/keypress
listener from the focused element up to window: the page cannot react, click
the option instead. Chords, Tab, Backspace and printable keys are not probed.

Selectors starting with `//`, `/`, `(`, `./` or `..` are XPath automatically
(no `xpath=` prefix). `text()` only tests the FIRST direct text node, so text
split across nodes (React `{a} - {b}`) or nested in a child never matches; use
`contains(normalize-space(.), '…')`, `find "<label>"`, `text=<label>` or a
snapshot `@ref`. "Element not found" keeps the selector and the resolver's
diagnosis instead of always blaming a closed shadow root or cross-origin iframe.

## Get Information

```bash
chrome-use extract --schema '{"rows":".product","fields":{"name":".name","price":".price","href":{"sel":"a","get":"@href"}}}'
                               # Scrape structured JSON in one call: rows = repeating
                               # container (omit for one object), get = text|@attr|html|value,
                               # "all": true for arrays. --schema-file / --stdin for long schemas.
                               # "url":"@href" = attribute of the row element itself. Unknown
                               # keys, get without @, invalid CSS: an error, never a silent null;
                               # a field empty in every row is named in a ⚠ warning.
chrome-use get text @e1        # Get element text
chrome-use get html @e1        # Get innerHTML
chrome-use get value @e1       # Get input value
chrome-use get attr @e1 href   # Get attribute
chrome-use get title           # Get page title
chrome-use get url             # Get current URL
chrome-use get cdp-url         # Get CDP WebSocket URL
chrome-use get count ".item"   # Count matching elements
chrome-use get box @e1         # Get bounding box
chrome-use get styles @e1      # Get computed styles (font, color, bg, etc.)
chrome-use read --tab t1       # Any of these on another tab: --tab <id|label> runs the
                               # command there (no `tab select` first) and leaves the session on it
```

## Check State

```bash
chrome-use is visible @e1      # Check if visible
chrome-use is enabled @e1      # Check if enabled
chrome-use is checked @e1      # Check if checked
```

## Screenshots and PDF

`screenshot --annotate` draws numbered labels into the captured image in the CLI, without inserting page nodes or styles. JSON annotation boxes remain capture-relative CSS pixels; labels scale to the image resolution. Explicit clips take precedence over full-page and selector captures. Frame references use their owning renderer and top-viewport geometry. Nested out-of-process frames support rotation, skew, reflection and perspective through protocol quads and isolated-world viewport measurements, including scrollbar space. Annotation boxes enclose the projected corners. Collapsed or ill-conditioned transforms, perspective-horizon crossings and missing frame geometry report errors instead of guessed positions. Cropping also happens in the CLI; an off-viewport region is cropped from a full-page capture. Regions outside the page are refused.

The extension relay allows up to 25 seconds for each screenshot capture, below the CLI's 30-second CDP deadline. Native captures after viewport or DPR changes can take longer than ordinary commands. This waits for the same capture; it does not replay it or activate the tab. A timeout still fails and does not cancel Chrome's pending capture, so avoid overlapping capture retries. Background-color cleanup uses the existing attachment once, without resetting it or retrying on another target. Ordinary commands retain their normal recovery behavior.

Windows relay `screenshot` requires extension 0.5.101 or later for minimized-window detection. A minimized target window is refused before capture. `--allow-window-restore` explicitly permits restoring only the bound tab’s existing window to normal; it requests `focused: false`, leaves the window restored, and may change focus. It never activates a tab or creates a window. A changed target or unverified restoration fails instead of retrying. JSON includes `windowPreparation`. This option is unavailable outside Windows relay; older extensions retain legacy default capture behavior with a warning. Use restoration only within the user’s authorization. A preflight refusal sends no capture; a timed-out capture may still be running and must not be blindly repeated.

```bash
chrome-use screenshot          # Save to temporary directory
chrome-use screenshot path.png # Save to specific path
chrome-use screenshot main el.png             # One element: selector then path
chrome-use screenshot el.png --selector main  # Or --selector/-s, in any order
chrome-use screenshot --full   # Full page
chrome-use screenshot --tab t2 shot.png  # Capture a specific tab (ref from `tab list`) instead of the active one
chrome-use pdf output.pdf      # Save as PDF
```

Headless Chromium screenshots hide native scrollbars for consistent image output.
Pass `--hide-scrollbars false` when launching to keep native scrollbars visible.

A capture that comes back a single flat colour while the page reports real
layout and text is saved with `⚠` and a warning instead of a plain `✓` — the
capture did not come from the page you think it did (issue #184). `--selector`,
`--clip` and `--annotate` captures are exempt.

## Video Recording

```bash
chrome-use record start ./demo.webm    # Start recording
chrome-use click @e1                   # Perform actions
chrome-use record stop                 # Stop and save video
chrome-use record restart ./take2.webm # Stop current + start new
chrome-use record start ./demo.gif     # Shareable looping GIF (5 fps, ≤800 px wide, no ffmpeg)
chrome-use record start --gif          # Same, to ./recording.gif
```

## Wait

```bash
chrome-use wait @e1                     # Wait for element
chrome-use wait 2000                    # Wait milliseconds
chrome-use wait --text "Success"        # Wait for text (or -t)
chrome-use wait --url "**/dashboard"    # Wait for URL pattern (or -u)
chrome-use wait --load networkidle      # Wait for network idle (or -l)
chrome-use wait --fn "window.ready"     # Wait for JS condition (or -f)
```

## CAPTCHA continuation

```bash
chrome-use solve-slider 1       # ordinary Yidun puzzle: initial attempt + one retry
chrome-use skills get core/captcha  # type detection, visual clicks, result verification
```

A verified slider success returns `solved:true`; exhausted attempts return an
error and a nonzero exit code. `solve-slider` does not recognize ordered icons.
For an authorized task, inspect and attempt the visible challenge before
handoff. See `core/captcha` for coordinate conversion and bounded retries.

## Mouse Control

```bash
chrome-use mouse move 100 200      # Move mouse
chrome-use mouse down left         # Press button
chrome-use mouse up left           # Release button
chrome-use mouse wheel 100         # Scroll wheel
```

## Semantic Locators (alternative to refs)

Without an action, `find` only locates: it prints what matched (tag, role,
name, position, visibility, match count) and clicks nothing. Text and role
matches prefer a visible element; `click` on a text match clicks its nearest
clickable ancestor, refuses an invisible match, and warns when the page did
not react.

```bash
chrome-use find text "Sign In"                    # locate only — acts on nothing
chrome-use find role button click --name "Submit"
chrome-use find text "Sign In" click
chrome-use find text "Sign In" click --exact      # Exact match only
chrome-use find label "Email" fill "user@test.com"   # matches <label>, aria-label, and aria-labelledby
chrome-use find placeholder "Search" type "query"
chrome-use find alt "Logo" click
chrome-use find title "Close" click
chrome-use find testid "submit-btn" click
chrome-use find first ".item" click
chrome-use find last ".item" click
chrome-use find nth 2 "a" hover
```

## Browser Settings

```bash
chrome-use set viewport 1920 1080          # Set viewport size
chrome-use set viewport 1920 1080 2        # 2x retina (same CSS size, higher res screenshots)
chrome-use set device "iPhone 13"          # Emulate device
chrome-use set device off                  # Clear metrics, user-agent and touch overrides
chrome-use set geo 37.7749 -122.4194       # Set geolocation (alias: geolocation)
chrome-use set offline on                  # Toggle offline mode
chrome-use set headers '{"X-Key":"v"}'     # Extra HTTP headers
chrome-use set credentials user pass       # HTTP basic auth (alias: auth)
chrome-use set media dark                  # Emulate color scheme
chrome-use set media light reduced-motion  # Light mode + reduced motion
```

`set device "iPhone 13"` uses a 390 × 844 CSS viewport at 3× scale and an iOS 15 user agent.
Use `set device off` (aliases: `reset`, `none`, or `device off`) to clear device metrics,
user-agent and touch overrides on the current tab. Future tabs stop inheriting the emulated UA.
The reset returns to the browser default UA, not a previous `--user-agent` or `set useragent` value.
Explicit headless launches retain their existing UA compatibility normalization.
The reset reads the resulting native viewport and does not resize the Chrome window.
On the relay, extension 0.5.98+ also forgets cleared metrics after successful reset,
so an idle reattachment cannot replay the old mobile viewport.
A partial failure reports which overrides were cleared. `viewport reset` only clears metrics;
it deliberately keeps any user-agent override.

## Cookies and Storage

```bash
chrome-use cookies                     # Get all cookies
chrome-use cookies set name value      # Set cookie
chrome-use cookies clear --domain <d>   # Clear one site's cookies (--url <u>, --name <n>)
chrome-use cookies clear --all --yes    # Clear EVERY cookie in the browser (signs a real profile out everywhere)
chrome-use storage local               # Get all localStorage
chrome-use storage local key           # Get specific key
chrome-use storage local set k v       # Set value
chrome-use storage local clear         # Clear all
```

## Downloads

```bash
chrome-use download <selector|@ref> <path> [--timeout <ms>] # Download from an element (default timeout: 30000ms)
chrome-use download-url <url> [path] [--timeout <ms>]       # Start a URL download (ab-connect 0.5.13+)
chrome-use wait --download [path] [--timeout <ms>]          # Without path, also follows in-flight downloads on this page. Set path before download begins.
chrome-use downloads [--limit N] [--json]                   # List recent downloads; --json is machine-readable
chrome-use downloads --clear                                # Clear download history, not files
```

For CDP downloads, `download` and `wait --download` ignore Browser starts without a frame belonging to the page. If events are lost before the download is identified or the stream closes before confirmation, they return `action_outcome_unknown`. Check Chrome's download history instead of automatically repeating the trigger. `wait --download` itself does not click. Once identified, only the same download GUID can complete the wait, even after an event gap.

## Local HTTP API

```bash
STATUS=$(chrome-use stream status --json)
ORIGIN="http://127.0.0.1:$(jq -r '.data.port' <<<"$STATUS")"
AUTH="Authorization: Bearer $(cat "$(jq -r '.data.tokenFile' <<<"$STATUS")")"
curl -fsS -H "$AUTH" "$ORIGIN/api/v1/status"
curl -fsS -X POST "$ORIGIN/api/v1/command" -H "$AUTH" \
  -H "Origin: $ORIGIN" -H 'Content-Type: application/json' \
  -d '{"id":"curl-1","action":"snapshot","interactive":true}'
```

Every request needs the token; HTTP 401 means it is missing or the daemon
restarted with a new one (read the file again).

Failure envelopes expose `success`, `error`, `code`, and `retryable` through
CLI JSON, MCP structured content, and HTTP.

A click refused by the hit-test guard reports `element_occluded` with `retryable: false`, even when the covering element says "timeout" or "connection". No click was dispatched. Read a fresh snapshot and resolve the blocker before trying again; repeating the same command does not resolve an overlay.

## Account identity (whoami / --as) — never act as the wrong account

Needs the [cookie-use](https://github.com/leeguooooo/cookie-use) vault (the
multi-account session store). chrome-use never sees stored cookie values —
identity is checked by comparing sha256 hashes of the LIVE cookies against
`cookie-use fingerprint` exports.

```bash
chrome-use whoami                      # Which vault account each site's live session is
chrome-use whoami cloudflare           # Filter by site or account-id substring
chrome-use --as cloudflare/davian open dash.cloudflare.com
                                       # Verify the session IS that account BEFORE acting;
                                       # on mismatch auto-apply its stored session, re-verify, then act
chrome-use --as cloudflare/davian --as-strict click @e5
                                       # Strict: fail (exit 1) on mismatch instead of switching
```

With 10 logins on one site, `--as` on every action is the guard: sessions
drift (logouts, other agents, account choosers), so each invocation re-verifies.
`whoami` answering "(no vault account matches)" means logged out, an account
not in the vault, or a stored session that has rotated — re-capture with
`cookie-use add`.

## Teach by demonstration

```bash
chrome-use teach start [--name <flow>]          # record what the user does by hand in the session's tab
chrome-use teach status | cancel
chrome-use teach stop [--out <file>] [--format script|adapter | --adapter] [--force] [--print]
chrome-use teach replay <file> [--arg k=v] [--arg-env k=ENV_VAR]   # = chrome-use script <file>
chrome-use teach compile <name>.recording.json [--adapter] [--out <file>]
```

Writes `~/.chrome-use/teach/<flow>.json` (or `~/.chrome-use/my-sites/<site>/<flow>.js`). Secrets typed
by the user become parameters and are never recorded. Full guide: `core/teach`.

## Agent loop (experimental)

```bash
jev run --goal "<text>" [--url <url>] [--terminal-shadow]
```

Drives a goal end to end: TypeSafe's Jev picks each step's operation and target
from an indexed element table, and a small model writes text only when a field
needs typing. Needs `TYPESAFE_API_KEY` or `~/.config/typesafe/key`.

A run reports where its time went. One measured run split 64% model round trips,
29% real page load, 6% our own commands — so when a run feels slow, the model is
usually the reason, not the browser.

`--terminal-shadow` adds one question to the same request (whether the chosen
action ends the goal) and records that claim against what the closing decision
then decided, plus which parts of the page moved when a decision was discarded.
It does not change the completion control flow: the closing decision is still
made and still decides. Measurement only — a cheap local check is not a
completion test, since a checkout bounced to `/login` changes the page exactly
as a success would.

`JEV_TRACE=<file>` appends one JSON line per decision: the request that was sent,
the candidates the model was shown (id, kind, label, current value, checked
state), its choice, and Jev's raw answers with probabilities. It is off unless
set. It records the goal, the page text and field values, which includes
anything already typed into the form, so treat the file as sensitive. The run report also splits `act_ms` into
`act_read_ms`, `cmd_click_ms`, `cmd_press_ms` and `cmd_insert_ms`.

## Response body provenance

`network request <id>` reads the body from the renderer that captured it,
including cross-origin frames. `responseBodyError` explains an unavailable or
evicted body; it is not an empty response and not proof of server acceptance.
The internal CDP session identifier is not included in JSON output.

## Network

```bash
chrome-use network route <url>              # Intercept requests
chrome-use network route <url> --abort      # Block requests
chrome-use network route <url> --body '{}' --status 200 --header K=V --content-type application/json  # Mock response (fulfill)
chrome-use network route <url> --method POST --set-body '{}' --set-header K=V --rewrite-url <u>       # Rewrite request (continue)
chrome-use network route <url> --edit-status 503 --edit-header K=V --replace 'from=>to'              # Edit the real response
chrome-use network route <url> --set-json data.user.vip=true --set-json items.0.price=9.99           # Edit real response JSON fields (falls back to string replace if not JSON)
chrome-use network unroute [url]            # Remove routes
chrome-use network requests                 # View tracked requests
chrome-use network requests --filter api    # Filter requests
chrome-use network requests --type websocket # View WebSocket connection metadata (not frame payloads)
# Only WebSockets opened after start are captured. SSE over the relay requires ab-connect 0.7.5 or later. Restarting the daemon clears the buffer.
chrome-use network ws start [--url <pattern>]              # Capture WebSocket frames via CDP Network events
chrome-use network ws read [--cursor <n>] [--limit <n>]    # Incrementally read captured WS frames
chrome-use network ws stop [--cursor <n>]                  # Stop WS capture and drain remaining frames
chrome-use network sse start [--url <pattern>]             # Capture HTTP SSE (text/event-stream) chunks via CDP
chrome-use network sse read [--cursor <n>] [--limit <n>]   # Incrementally read captured SSE chunks
chrome-use network sse stop [--cursor <n>]                 # Stop SSE capture and drain remaining chunks
```

## Tabs and Windows

```bash
chrome-use tab                              # List tabs with tabId and label
chrome-use tab new [url]                    # New tab
chrome-use tab new --label docs [url]       # New tab with a memorable label
chrome-use tab new [url] --activate         # Activate before renderer initialization
chrome-use tab duplicate [ref]              # Native Duplicate tab (current by default)
chrome-use tab duplicate docs --label copy  # Duplicate by ref and label the copy
chrome-use tab t2                           # Switch to tab by id
chrome-use tab select t2                    # Explicit switch syntax
chrome-use tab select t2 --activate         # Activate before the liveness probe
chrome-use tab select 0                     # Position in `tab list` order (0-based); names the id it picked
chrome-use tab adopt "example.com/stuck"   # Adopt without navigating
chrome-use tab adopt "example.com" --activate # Adopt and leave in the foreground
chrome-use tab inspect t2                   # Browser metadata without page JS
chrome-use tab docs                         # Switch to tab by label
chrome-use tab close                        # Close current tab
chrome-use tab close t2                     # Close by id
chrome-use tab close docs                   # Close by label
chrome-use tab list --all                   # Every tab in the profile, the user's too (read-only)
chrome-use tab list --all --limit 50        # At most 50 rows (default 200, max 1000)
chrome-use tab list --all --match report --host docs.example --owner user
                                           # Literal title/url substring, host+subdomains, owner
chrome-use --tab chrome-tab:812 --force snapshot -i  # Act on the user's tab, in place (user asked)
chrome-use tab close chrome-tab:812 --force # Close the user's tab (user asked)
chrome-use window new                       # New window
```

### Every tab in the profile (`tab list --all`)

`tab list --all` answers "which tabs do I have open?" and "find my tab with
X": every tab of the connected Chrome profile, across all windows, including
the user's own and other chrome-use sessions'. Even the first call starts no
daemon and creates no window or tab. It only observes. Over the
relay it reads `chrome.tabs.query` and `ABExt.state` (ab-connect 0.5.25+); on
direct CDP, `Target.getTargets` and `Browser.getWindowForTarget`. Nothing is
attached, activated, focused, moved or reloaded, and no page content is read.

Check for `--host <hostname>` in `chrome-use tab --help` first. Older CLIs can
silently ignore filters and return unrelated tabs.
Search the original title or URL with `--match <text>` (literal, ignoring case).
Use nonblank text without a leading hyphen.
Pass a bare hostname to `--host`. For example, `docs.example` includes
`www.docs.example` and excludes `baddocs.example`. Use `--owner self` for
this session's created or adopted tabs, `--owner session` for other sessions
and `--owner user` for tabs classified as the user's. When the extension does
not say which tabs belong to sessions, `--owner` is refused and an unfiltered
listing carries `ownershipNote`. `--host` also takes an IP address. A passive listing can
identify an adoption from this session's record when the browser and target
match. It reports `ownership: adopted` without assigning a session tab ref.

Rows must meet every filter. Repeat a flag for alternatives. Filtering runs
before clipping and `--limit`, so `total`, `shown` and `omitted` count matches.
Direct CDP sorts the first 1,000 matches. When `windowsPartial` is true,
`windows` is a lower bound. The CLI verifies the `tab-list-filters`
capability and the daemon's filter echo before showing filtered results.
The MCP server checks the CLI's reply too, in case the binary changed after
the server started. If the child fails with empty stdout, MCP preserves its
exit code and stderr. It withholds partial, unconfirmed listings.
If the daemon requests approval, the CLI and MCP return the
`confirmation_id` and approval details before any tab rows.

For a running hosted Chrome, pass the full browser-level WebSocket URL:
`chrome-use --cdp "$CDP_URL" --json tab list --all`. Keep the URL's path
and query intact. Use a known title or URL to confirm the profile. Direct CDP
returns tab metadata without an active-tab marker. The one-off check leaves the
session's configured browser in place. Older connection logs can contain the full
URL. Keep logs and tab output private, and revoke any access URLs that were shared.

ab-connect 0.5.48 also exposes a guarded native grouping capability to Thermo.
It is not a general chrome-use command and does not loosen foreign-tab rules:
Thermo must submit an explicit reviewed plan, and the extension rechecks
identity and protection flags, journals before mutation, verifies the group,
and makes an uncertain result non-retryable.

A running session keeps its existing browser. A missing non-relay daemon needs
`--cdp`; inventory refuses to launch a browser, provision a provider or upgrade
a daemon. Action-policy restrictions still apply.

After a refused first `open`, a running daemon with no driving connection can
still read inventory through its bound profile or configured CDP endpoint.
This does not create a driving connection or bypass mixed-window guards.

Each row of `browserTabs` has:

- `handle`: what to pass to `--tab` or `tab adopt`. Relay: `chrome-tab:<id>`
  (the Chrome tab id); direct CDP: the targetId.
- `windowId`, `index`, `active` (the active tab of its window; relay only),
  `pinned`, `incognito`, `discarded` (relay only), `title`, `url`.
- `owner`: `{kind: "self"}`, `{kind: "session", session: "<name>", live}` or
  `{kind: "user"}`, and `ownerLabel` in words (`this session`,
  `session alpha (live)`, `the user`). A session is named from the other
  sessions' ownership records (or its tab group); `live` says whether its
  daemon answers now. This session's rows also carry `tabId` (`t<N>`) and
  `ownership` (`created` / `adopted`), and `forced` when taken with `--force`.
- `needsForce: true` and `actOn: "--tab <handle> --force"` on every row the
  session does not own.

Rows are ordered: this session's tabs, then other sessions' grouped by name,
then the user's; within each, by window and tab position. The reply is
bounded: at most 200 rows (`--limit <n>`, up to 1000), titles cut at 300 and
urls at 2048 characters (`titleCut` / `urlCut`), and `omitted` / `leftOut` say
what was left out. Urls are left exactly as Chrome reports them, so they can
carry session tokens: show the user only what they need.

### Acting on a tab the session does not own (`--force`)

Without `--force`, nothing changes: a tab the session neither created nor
adopted is refused for `--tab`, `tab select` and `tab close`, and the refusal
names the owner (`the user`, `session <name>`) and the flag. With it:

- `--tab <handle> --force <command>` runs any page command (`snapshot`,
  `click`, `fill`, `eval`, `open`/`navigate`, ...) on that tab. The tab is
  attached in place: not activated, not focused, not moved out of its window.
  To bring it forward as well (only on request): `tab adopt <handle> --activate`.
- `tab close <handle> --force` closes it and reads it back
  (`verifiedAbsent: true`). The session stays on the tab it was driving; a
  session without a tab does not open one for this. A leftover `about:blank`
  tab closes the same way (ab-connect 0.7.5+; an older extension closes only a
  blank tab it already holds).
- Every forced result has `forced: true` and `forcedTab` (`handle`, `tabId`,
  `title`, `url`, `owner`). A tab of another session that is running carries
  a warning: your actions can interfere with its work.
- `close` never closes a forced tab. It stays open, the session lets go of it,
  and the reply lists it under `forcedTabsLeftOpen` with how it was released:
  over the relay `ABExt.releaseTab` (ab-connect 0.5.34); an older extension
  keeps it attached until it restarts, and the reply says so. On direct CDP
  the session detaches.

Use `--force` only when the user asked you to act on that tab, and tell them
which tab you touched. `chrome-tab:<id>` handles need ab-connect 0.5.30+.
`--force` takes exact handles only (a `chrome-tab:<id>`, a targetId or a
`t<N>`), never a URL fragment, so it cannot land on the wrong tab.

### Page diagnostics for tools (`diag pages`)

```bash
chrome-use diag pages --json                     # every page, owner, stale relay records, extension version (attaches nothing)
chrome-use diag pages --measure --json           # + heap / nodes / listeners of pages already attached
chrome-use diag pages --watch 60 --force --json  # two samples 60 s apart, every page, leak class per page
```

`diag pages` is the stable, read-only report for programs that look for leaky
pages (it replaces driving the relay with raw CDP). It runs on its own
diagnostic connection: no daemon, no session tab, no relay restart. Per page:
`handle`, `targetId`, url, title, `windowId`, `active` / `visible` /
`discarded` (relay), `attached` and `owner` (`self`, `session`, `user`). On
top: the count of stale relay records, the extension version and whether it is
behind the published one (with the update / reload hint `doctor` gives), the
profile and the relay connection state.

- Without `--measure` it never attaches anything.
- `--measure` adds `JSHeapUsedSize`, `JSHeapTotalSize`, `Nodes`,
  `JSEventListeners`, `Documents` (`Performance.getMetrics`) for this
  session's pages and pages chrome-use already holds attached that no other
  running session holds; workers per site via `Runtime.getHeapUsage`.
  Every other page is skipped with a reason.
- `--force` (with `--measure` / `--watch`) measures the rest: a tab that is
  not attached is attached, measured and released at once (ab-connect 0.5.34+),
  never activated or focused. Chrome shows its debugging bar on it meanwhile,
  so use it only when the user asked.
- `--watch <s>` takes two samples `s` seconds apart and adds per-page deltas
  and a leak class: `listeners_growing_nodes_flat`, `heap_growing`
  (>= 1.5 MiB/min), `nodes_climbing` or `none`.
- Bounded: `--limit` pages (default 200, max 1000), titles cut at 300 and urls
  at 2048 characters; `omitted` says what was left out. `rendererPid` is null.
- Exit codes: 0 ok, 1 usage, 2 the extension relay (or `--cdp` endpoint) is
  not connected, 3 `--measure` without `--force` when every page is held by
  another running chrome-use session.

The JSON shape (`"schema": 1`) is written down in
[diag-pages.md](diag-pages.md); readers can depend on it.

`tab close` of one of several tabs reports `verifiedAbsent: true`; a tab still
open or unconfirmed fails, stays in `tab list` and keeps its close right.
`tab close` with no tab closes the active tab only when it resolves: if the
tab the session was driving is gone it refuses rather than pick another.
`tab close` on the session's only tab, when the session created it, ends the
session the way `close` does (`sessionClosed: true`): no separate `close`
needed. A tab the session did not create (adopted, or the user's) is never
closed; the refusal says to leave it open and run `close`.

`close` (and `tab close` of one tab) reads every tab it closed back before
reporting it: over the relay from the extension's `ABExt.tabPresence`
(ab-connect 0.5.33+: Chrome's target registry for that exact target, then the
exact tab id), or from Chrome's target list on a direct CDP connection. An
older extension cannot confirm a tab is gone, so its tabs stay `unverified`.
The whole close has one 15 s budget; a tab not confirmed by then stays
`unverified` and keeps its ownership. It returns `tabsClosed` (the tabs
confirmed gone) and `verifiedAbsent: true`. A session can own tabs `tab list`
no longer shows, so each row gives the tab's ref, title, URL and `ownership`;
tabs gone before the command are in `tabsAlreadyGone`: this command did not
close them. If any tab the session created is
still open, or cannot be confirmed gone (`unverified`), it fails with
`close incomplete` and names those tabs; the session, its daemon and its tab
ownership are kept, so retry `close`. A tab Chrome replaced (a discarded tab
gets a new id and target) is followed first, within the same budget: the
extension reloads it in the background and it is closed under its ref; one
that cannot be followed stays `unverified`, unless the extension reports its
tab gone. Do not chain `; close` after a failed step and read its exit code
alone; read the error.

Tab ids are stable strings of the form `t1`, `t2`, `t3`. They're never reused
within a session, so the same id keeps referring to the same tab across
commands. That holds across a reconnect (a relay restart, for example): ids are
re-bound by Chrome tab, not by list order, and an id whose tab cannot be found
again is refused with an error rather than given to another tab, and its label
stays reserved for that tab. If the tab you
were driving is the one that is gone, commands that act on "the current tab" are
refused until you pick one (`tab <id>`, `tab new <url>` or `--tab <id>`).
`tab select <n>` / `tab <n>` also take a bare number: a 0-based position in
`tab list` order, so `tab select 0` is the first row. The reply names the stable
id it picked (`note: \`0\` is a position ... selected t1`); use that id from then
on, since positions shift when tabs open or close. Everywhere else (`--tab`,
`tab close`, `tab inspect`) a bare number is refused: use `t2`.

User-assigned labels (`docs`, `app`, `admin`) are interchangeable with ids
everywhere a tab ref is accepted. Labels are the agent-friendly way to write
multi-tab workflows:

```bash
chrome-use tab new --label docs https://docs.example.com
chrome-use tab new --label app  https://app.example.com
chrome-use tab docs                   # switch to docs
chrome-use snapshot                   # populate refs for docs
chrome-use click @e1                  # ref click on docs
chrome-use tab app                    # switch to app
chrome-use tab close docs             # close by label
```

On external or extension-connected Chrome, tab rows include ownership:
`created`, `adopted`, or `foreign`. Select only created or adopted tabs. Close
only created tabs; adopted and foreign tabs remain user-owned.
Created ownership persists across daemon restarts for the same named session
and connected browser endpoint.

Labels are never auto-generated, never rewritten on navigation, and must be
unique within a session. To interact with another tab, switch to it first:
the daemon maintains a single active tab, so refs (`@eN`) belong to the tab
that was active when the snapshot ran.

Native duplication requires real Chrome connected through the chrome-use
extension. The command accepts a `t<N>` id, label, or stable CDP target ID. It
restores the previously visible foreground tab when complete while making the
copy chrome-use's internal active tab. Providers without native duplication
return an error; chrome-use never substitutes a same-URL new tab. Background
loading remains controlled by Chrome.

`tab adopt` supports extension-connected Chrome and direct CDP connections (for example,
`chrome-use --session example --cdp 9222 tab adopt <targetId>`). Keep the same session
and endpoint on subsequent commands. The top-level `adopt` command still selects
the extension relay; use `tab adopt` for direct CDP. Adoption
attaches an existing tab in the current daemon and never navigates it.

If the extension finds no match, `adopt` and `tab adopt` give only the eligible
tab count when available. Check the selected profile and retry with a distinctive
part of the current URL or an attached tab's targetId. If the task calls for
listing tabs across the profile, use the `chrome-tab:<id>` handle from
`tab list --all` to name an unattached tab exactly.

`tab new` (and `click --new-tab`, `open --new-tab`) replays the session's setup
onto the new tab before its first document loads: user agent, `set headers`,
`set credentials`, init scripts, routes, origin-scoped `--headers`, media,
timezone, locale, geolocation, and offline mode.

A tab that a plain `click` opens (`target=_blank`, `window.open`) is reported as
`openedTab` and becomes one of the session's tabs: listed by `tab list`, closed
by `tab close` and by `close`. `--follow` switches to it, and with `--observe`
the settle and snapshot then describe the new tab. If the switch fails, the
click reports `followed: false` and the session stays on the clicked tab.

In your own Chrome only a tab opened by one of the session's tabs is taken: one
in the session's tab group, or in no group with a session tab as its opener. A
tab in another group (another session's), or one you open, is left alone. It is
attached by its Chrome tab id, which needs ab-connect 0.5.30 or newer; an older
extension gets the tab reported, not attached. When a tab is seen but not taken
the click sets `openedTabWarning` and `openedTabStatus`: `unadopted` (left alone
on purpose, e.g. still blank after 2 s) or `unknown` (Chrome or the extension
did not answer within the check's budget, so it may be attached but is not
tracked). The check is bounded: about 2 s to find the tab plus 3 s to attach
it. `tab adopt <url>` picks such a tab up later.

A click in a tab the session does not own (taken with `tab adopt`, or driven
with `--tab <handle> --force`, as the side panel does with your tab) never
adopts what it opens: that tab is yours. The click still reports it —
`openedTabStatus: unadopted`, `openedTabWarning` with its url, and with
`--follow` `followed: false` — so the agent knows it is still on the old page;
`tab adopt <url-substring>` takes the new tab. `click <x> <y> --follow` runs
the same check as a selector click.

A tab a page opens itself (`target=_blank`, `window.open`) brings Chrome to the
front over whatever app the user is in: Chrome activates the window it opens a
tab in, background tabs included (#468). By default chrome-use leaves every such
tab to Chrome, exactly like a user's click, and in your own Chrome the click says
so in `openedTabWarning`. This is not avoidable without a cost: Chrome's own
background-tab click (Cmd/Ctrl or middle click) still activates the window and
changes what the page sees, and opening the link from chrome-use is not
identical to Chrome's click.

So on macOS chrome-use undoes it instead (on by default): right before the
click it notes which app is in front, and if Chrome then comes to the front
with a tab that was not there before the click, within 1.5 s, it puts that app
back in front (measured: Chrome in front for about 45–60 ms). The click reports
`focusRestored: true` with `focusRestoredApp` and `focusRestoredAfterMs`, or
`focusRestored: false` with `focusNote` describing what the watch observed.
The note distinguishes a failed tab query, a query that found no attributable
new tab, and a result collected before the watch finished. If the relay has yet
to list the popup, a single check after 150 ms requires the clicked tab as opener
and the same browser process to remain in front, within the original 1.5 s.
For read-only navigation using a plain `href`, explicit `click @ref --new-tab`
opens the URL without dispatching the page’s click handler. A private headless
Chrome 155 test with a loopback origin and a `SameSite=Strict` session cookie
observed an authenticated first request while the source tab stayed selected.
Use the native click when the link depends on its handler.
It never switches apps
when Chrome was already the frontmost app before the click (you are in Chrome;
the agent's window may then become Chrome's focused window), when another app
came to the front (you moved), or when Chrome came to the front without a new
tab. It does not launch anything or open windows. Windows and Linux: not done
(`focusNote` says so). `AGENT_BROWSER_RESTORE_FOCUS=0` turns it off; read when
the session's daemon starts.

`AGENT_BROWSER_BACKGROUND_LINKS=all` (the default while agent tabs share the
user's window, off with `--window dedicated`) makes chrome-use open
`target=_blank` links itself, in a tab the session created: a left click
without modifiers on an `<a>`/`<area>` with an http(s) href, no `rel=opener`,
`download` or `ping`, and a registrable domain (eTLD+1 by the Public Suffix
List) on both ends. The click is delivered as usual and the page's click
handlers all run; chrome-use decides at the very end of the click's dispatch,
after every page listener (including ones a handler adds while the click is in
flight), with the link as the page left it, so a page that cancels the click at
any point gets no tab. If nothing cancelled it, chrome-use cancels Chrome's own
navigation and opens the link in a background tab of the session
(`openedTabMode: "background"`).

The link is followed from a local stand-in for the clicked page: an empty
document at the page's URL with its referrer policy, answered inside Chrome
without a request to the site. The site then gets the request Chrome's own
click sends, including `SameSite=Strict` cookies, `Referer` and
`Sec-Fetch-Site`, also when a link redirects back to the page's site. The new
tab has one extra history entry. If the stand-in cannot load, the link is
opened without it and `openedTabWarning` says the cookies may be missing.

`AGENT_BROWSER_BACKGROUND_LINKS=cross-site` (also `1` / `on`) takes only links
to another registrable domain. `0` or `off`: never.

Even when turned on, these always go through Chrome, which comes to the front,
and the click says so in `openedTabWarning`: IP
addresses, `localhost` and hosts outside the Public Suffix List (on either end),
links a page handler changes to another host during the click, links a
ChooseBrowser rule applies to, pages whose header referrer policy chrome-use
did not see, `window.open`, `rel=opener`, named targets, forms, handlers that
stop the click, and pop-ups opened later.

The daemon reads the variable when it starts, so set it before the session's
first command, or `close` the session and start again.

`tab new`, `tab select`, and `tab adopt` stay in the background by default.
`--activate` (alias `--front`) raises the target **before** renderer initialization
or the liveness probe, and leaves it in the foreground. It changes the visible
tab, focuses that Chrome window (bringing Chrome over the user's other apps),
and may help a background tab respond; activation alone is not evidence that
page reads work. Read the page again to verify recovery. Use it, and
`bringToFront`, only when the user asked to see the tab.

A background tab does not need activating to be driven: clicks and typing reach
it, and a hidden page only runs its timers late (about once a second), so a
result can land after `--observe` returns "no change". Wait for it
(`wait --text <expected>`) and re-read before repeating anything. On the relay,
`tab select|adopt --activate` is refused while another session's tab is in
front of the same window, because activating yours would hide it and break that
session's clicks; `--force` overrides that.

If new-tab initialization fails, the error includes the retained target ID. Use
`tab select <targetId> --activate` with the same session and connection endpoint,
then `snapshot -i`. Do not repeat `tab new` to recover that target or automatically
replay a click whose outcome is unknown.

`tab inspect` reads browser-level metadata, so it remains available when a
page's renderer is unresponsive. Page-JavaScript operations such as `eval`
still require the renderer main thread to respond.

On the extension relay, `tab inspect` requires ab-connect 0.5.16 or newer. A
failed `tab select` liveness probe does not by itself prove that the renderer is
unresponsive. If the warning reports an older or unknown live extension
version, update or reload ab-connect at `chrome://extensions`, then retry.

## Frames

```bash
chrome-use frame 2             # Switch by the index `frames` prints ([2] …)
chrome-use frame "#iframe"     # Switch to iframe by CSS selector
chrome-use frame @e3           # Switch to iframe by element ref
chrome-use frame main          # Back to main frame
```

### Iframe support

The extension relay attaches to nested out-of-process iframe targets recursively, so snapshots can resolve their contents up to the existing three-level expansion limit. Chrome must allow debugger access to each target. If a frame or ref is missing, inspect `frames` and take a fresh snapshot; do not guess another target.

For plain receipt text, `get text` without a selector reads across frames by default. A full snapshot (without `-i`) includes noninteractive static text and inline frame contents; the interactive view may omit ordinary paragraphs.

Iframes are detected automatically during snapshots. When the main-frame snapshot runs, `Iframe` nodes are resolved and their content is inlined beneath the iframe element in the output (up to three nested iframe levels).

```bash
chrome-use snapshot -i
# @e3 [Iframe] "payment-frame"
#   @e4 [input] "Card number"
#   @e5 [button] "Pay"

# Interact directly — refs inside iframes already work
chrome-use fill @e4 "4111111111111111"
chrome-use click @e5

# Or switch frame context for scoped snapshots
chrome-use frame @e3               # Switch using element ref
chrome-use snapshot -i             # Snapshot scoped to that iframe
chrome-use frame main              # Return to main frame
```

The `frame` command accepts:
- **Element refs** — `frame @e3` resolves the ref to an iframe element
- **CSS selectors** — `frame "#payment-iframe"` finds the iframe by selector
- **Frame name/URL** — matches against the browser's frame tree

## Dialogs

By default, `alert` and `beforeunload` dialogs are automatically accepted so they never block the agent. `confirm` and `prompt` dialogs still require explicit handling. Each dialog accepted this way is reported once, as `dialogsHandled` (`type`, `message`, `url`), on the reply of the command that raised it or else on the reply to the session's next command, whether that command succeeds or fails. `close --all` lists those of every session it closes in its summary, each with its `session`, and a site command run through OpenCLI reports those that its own chrome-use calls received. Values the session's commands typed from `--from-env`, `auth login --bwu` or a saved `auth login` credential, and what `fill`, `type` and `keyboard` typed into a field chrome-use recognizes as sensitive, are masked in the messages and URLs of `dialogsHandled`, also in an alert that appears after a later command. It recognizes a field by `type=password`, by a card, password or one-time-code `autocomplete` token, or by a `name`, `id`, label or placeholder that names one, such as `cardnumber`, `cvc`, `password` or `otp`; what is typed into a field known only as `cardnum` is not masked. A session keeps up to 64 KiB of such values for this; once they outgrow that, it can no longer mask them all, and each dialog it reports from then on carries its `type` and `withheld: true` instead of its message and URL. They are matched whole and as typed: an echo of only part of a value, such as its first digits, is not masked, and neither is a copy that URL encoding changed (a form sent by GET puts `a&b` in the page's address as `a%26b`). At most 20 wait for a reply; beyond that the oldest are dropped. Text output prints each one's type and message, cut to `--max-output` and between the page-content markers when `--content-boundaries` is on; for the URL, run with `--json` and read `data.dialogsHandled`. Read it after a click or a submit: a form that refuses its input often says why only in an alert. Use `--no-auto-dialog` to disable this behavior.

```bash
chrome-use dialog accept [text]  # Accept dialog
chrome-use dialog dismiss        # Dismiss dialog
chrome-use dialog status         # Check if a dialog is currently open
```

## JavaScript

```bash
chrome-use eval "document.title"          # Simple expressions only
chrome-use eval -b "<base64>"             # Any JavaScript (base64 encoded)
chrome-use eval --stdin                   # Read script from stdin
chrome-use eval --background "<expr>"     # Start a slow expression in the page and poll for it
                                          # (up to 120s, main frame only)
```

Use `-b`/`--base64` or `--stdin` for reliable execution. Shell escaping with nested quotes and special characters is error-prone.

The updated extension allows 25 seconds for an awaited `fetch()` in `eval`. Older extensions may stop waiting after 8 seconds. For longer tasks use `eval --background` from the start. A timeout does not cancel a request. It polls for up to 120 seconds. There is no timeout flag.
`--background` comes first (`eval --background --stdin`), runs in the main frame only (no
`--frame`), and takes an expression, so wrap statements in an async IIFE. Past 120s, split the
work into batches over several calls. Do not park results on `window` and poll them: the page
can see its globals, and `--background` leaves nothing on the page.

```bash
cat <<'EOF' | chrome-use eval --background --stdin
(async () => {
  const urls = ['/a', '/b'], out = [];
  for (const u of urls) out.push((await fetch(u)).status);
  return out;
})()
EOF
```

```bash
# Base64 encode your script, then:
chrome-use eval -b "ZG9jdW1lbnQucXVlcnlTZWxlY3RvcignW3NyYyo9Il9uZXh0Il0nKQ=="

# Or use stdin with heredoc for multiline scripts:
cat <<'EOF' | chrome-use eval --stdin
const links = document.querySelectorAll('a');
Array.from(links).map(a => a.href);
EOF
```

### Script results

When switching builds, use a daemon that advertises `tab-list-filters` for JavaScript, nested scripts and filtered `tab_list` steps. These programs can use a listing before the CLI sees it, so the CLI refuses them on older daemons.

To filter a `tab_list` step, set `all: true` and pass `match`, `host` or `owner` as nonempty arrays of strings. Unknown arguments such as `hosts` cause the step to fail before it queries the profile.

Ordinary CLI `--json` replies use a `success`/`data`/`timing` envelope; `--no-timing` (or `AGENT_BROWSER_TIMING=0`) leaves `timing` out for a compact reply, and `timing.jsonl` is still written. `batch --json` prints an array of `{command,success,result,error}` entries; `script --json` prints the bare program result (`ok`, `return`, `logs`, `error`, `advisories`, and other program fields). Batch and script CLI output have no top-level `timing`. A pending confirmation stops the batch immediately, with or without `--bail`, and exits 3. The last result keeps the approval instructions and confirmation ID; later steps are not sent. After approval, inspect the result and start a new batch for any remaining work. A batch step takes its own per-command flags (`--observe`, `--no-settle`, `--settle-ms`, `--with-screenshot`, `--if-present`, `--new-tab`, `--tab`): `batch "fill @e1 Ada" "click @e2 --observe"` puts `observed` in that step's `result`. Session-wide flags (`--headed`, `--profile`, ...) go before `batch`; a step carrying one is refused. An explicit `--observe false` / `--if-present false` in a step overrides the batch's flag, and a step's `--tab` never replaces a tab the command names itself (`tab close t1 --tab t2` is refused).

For `script` JSON op-lists or JS programs, inspect program outcome separately
from transport `success`. Nested daemon-envelope `data.ok:false` fails the parent script even
when transport succeeded. JS failures retain `ok:false`, `return:null`,
`error`, `logs` and `advisories`. Both forms retain observed hints in
CLI top-level `advisories` (daemon-envelope `data.advisories`, at most 20), including nested and failed runs; JSON `steps`
also retain the action's `noProgress`. Text output prints the aggregate hints
once. Hints do not change action success or retry it. See
[interacting.md](interacting.md) for the script forms and
[behaviour.md](behaviour.md) for interpreting outcomes.

## State Management

```bash
chrome-use state save auth.json    # Save cookies, storage, auth state
chrome-use state load auth.json    # Restore saved state
```

## Global Options

```bash
chrome-use --session <name> ...    # Isolated browser session
chrome-use --json ...              # JSON output for parsing
chrome-use --headed ...            # Default & always-on (stealth). Headless is FORBIDDEN
                                      #   (bot tell); display-less servers: AGENT_BROWSER_ALLOW_HEADLESS=1
chrome-use --full ...              # Full page screenshot (-f)
chrome-use --cdp <port|url> ...    # Connect via Chrome DevTools Protocol
chrome-use -p <provider> ...       # Cloud browser provider (--provider)
chrome-use --proxy <url> ...       # Use proxy server
chrome-use --proxy-bypass <hosts>  # Hosts to bypass proxy
chrome-use --headers <json> ...    # HTTP headers scoped to URL's origin
chrome-use --executable-path <p>   # Custom browser executable
chrome-use --extension <path> ...  # Load browser extension (repeatable)
chrome-use --ignore-https-errors   # Ignore SSL certificate errors
chrome-use --hide-scrollbars false # Keep native scrollbars visible in headless Chromium screenshots
chrome-use --help                  # Show help (-h)
chrome-use --version               # Show version (-V)
chrome-use <command> --help        # Show detailed help for a command
```

## Drive your real, logged-in Chrome (extension — zero confirmation)

Chrome 136 blocked `--remote-debugging-port` on the default profile, so to drive
the user's *existing* logged-in window, chrome-use uses a Chrome **extension**
over native messaging — no port, no token, no per-use confirmation (the
codex/claude approach).

One-time setup:
```bash
chrome-use extension install        # writes the native-messaging host manifest
```

On macOS/Linux, `chrome-use extension install` also registers the native host in existing custom data directories of running Chromium-family browsers started with `--user-data-dir=<path>`. For a browser that is not running or cannot be discovered, use `chrome-use extension install --user-data-dir "/path/Chrome Data"`; `--user-data-dir=<path>` is also accepted and the option may be repeated. Every explicit directory must already exist. The command lists written manifests and reads back their name and launcher path. This confirms registration only: reopen the side panel in that Chrome or wait for automatic reconnection. Windows uses HKCU registration and rejects this option. Discovery scans only the current user’s processes. Failures in discovered directories warn and skip that registration; default and explicit directory failures remain errors (retry with `--user-data-dir`). Successful custom registrations are recorded in `~/.chrome-use/custom-host-dirs.json` for status and uninstall even when the browser is stopped. Recording failures warn that uninstall may leave manifests behind.

On macOS the guided setup also offers a policy profile that installs the
extension into every Chrome profile silently. It works, but it puts Chrome in
**"managed by your organization"** mode: Chrome then disables and locks the
"Use secure DNS" (DoH) setting (#187) and marks the extension "installed by
your administrator" — no manual update/remove button (#186). Skip it with
`chrome-use extension install --no-profile` (Web Store route instead); undo an
approved one with `profiles remove -identifier com.leeguoo.chrome-use.connect`,
which also uninstalls the extension the policy installed (re-add it from the
Store). `chrome-use extension status` reports which state the machine is in.

The native-messaging host accepts **both** extension origins, so either install
works — but prefer the Store build:

1. **Chrome Web Store (recommended)** — one-click *Add to Chrome*:
   <https://chromewebstore.google.com/detail/chrome-use/knfcmbamhjmaonkfnjhldjedeobeafmk>
   Restart-stable and auto-updating (store id `knfcmbamhjmaonkfnjhldjedeobeafmk`).
   NOTE: the Store serves the newest **published** build, which is regularly
   older than the version bundled with the CLI (review latency). `extension
   status` asks the Store before calling anything OUTDATED — being on the
   newest published build is fine, not a problem to fix.
2. **Load unpacked (dev)** — load `<repo>/extensions/ab-connect` from source;
   its pinned `key` gives the stable id `ciiljdlhd…`. NOTE: Load-unpacked
   extensions can be disabled/dropped on Chrome restart (Developer-mode handling),
   which silently drops the relay — so for unattended setups use the Store build.

For Load unpacked — a GUI step (Chrome's `chrome://extensions` is privileged; the
CLI can't load an unpacked extension):

> chrome://extensions → enable **Developer mode** (top-right) → **Load unpacked** →
> select `<repo>/extensions/ab-connect` (it appears in the list as
> **chrome-use**)

Once loaded, the relay goes live and plain `chrome-use open <url>` connects
through it automatically — `auto_connect_cdp` prefers the live extension relay
over a raw `--remote-debugging-port`, so Chrome 136+'s "Allow remote debugging?"
consent popup never appears. `chrome-use extension connect` is the explicit
form of the same path.

**You can do this load step yourself with a computer-use / GUI-automation tool**
(e.g. the `cua-driver` skill) — drive `chrome://extensions`, toggle Developer
mode, click *Load unpacked*, pick the folder in the Open dialog. If the extension
is already loaded, clicking its **Reload** (↻) button after a code change is
enough. Notes from doing this live: tools that send *synthetic keystrokes* (e.g.
peekaboo) often don't reach Chrome — **`cua-driver` works** because it reads
Chrome's accessibility tree and clicks real elements. The native "Open" file
dialog is the fiddly part; if keystroke entry there fails, ask the user to pick
the folder (one click). After it loads, Chrome assigns the extension a fixed id
(pinned in its manifest) and auto-connects the host.

Then, any time (pure CLI, zero confirmation):
```bash
chrome-use status                   # CLI + relay/profile + current session health
chrome-use extension connect        # auto-attaches to the live, logged-in tabs
chrome-use tab                      # list the real tabs it now controls
chrome-use tab t3                   # switch the session to one of them
chrome-use snapshot -i / eval / click ...   # drive it like any session
chrome-use extension status         # is the host installed?
chrome-use extension uninstall      # remove the host manifest
```

In `chrome-use status --json`, `data.extension.browserProcess` is
`running`, `notRunning` or `unknown`. `data.extension.pairing` is
`connected` after an extension replies to diagnostics and `unverified`
otherwise. `hostInstalled` and `hostLauncherHealthy` (also exposed as
`hostHealthy`) describe the host configuration on disk. `chrome-use browsers --json` reports the process state
as `data.browserProcess`; a profile is connected when its relay endpoint
accepts a connection.

Security: the extension↔host link is authenticated by Chrome (extension id); the
host↔chrome-use CDP link uses an unguessable URL in a 0600 file. Use this when
you need the user's real cookies/login on their actual machine. (`--extension
<path>` is unrelated — that loads an extension into a *launched* browser.)

### Remember which profile a site belongs to (`--remember`, macOS + ChooseBrowser)

```bash
chrome-use open https://github.com --browser work@example.com --remember
```

With an explicit `--browser`, `--remember` asks ChooseBrowser to route that
site to that profile from now on. It only asks: ChooseBrowser shows its own
dialog and nothing is saved until the user confirms there, and the command
reports which of the four outcomes happened (saved, declined, no app, app
too old). Without ChooseBrowser installed the flag does nothing. Once a rule
exists, a plain `open <url>` follows it, so you stop passing `--browser` for
that site. `--no-choosebrowser` ignores the rules for one command. A rule is
binding: when its profile is not connected, or the session is already bound
to another profile, the command fails and names the fix (`connect --browser`,
a new `--session`, or `--no-choosebrowser`) instead of opening the site in a
different profile.

## Debugging

```bash
chrome-use --headed open example.com   # Show browser window
chrome-use --cdp 9222 snapshot         # Connect via CDP port
chrome-use connect 9222                # Alternative: connect command
chrome-use console                     # View console messages (needs AGENT_BROWSER_CAPTURE_CONSOLE=1)
chrome-use console --clear             # Clear console
chrome-use errors                      # View page errors (needs AGENT_BROWSER_CAPTURE_CONSOLE=1)
chrome-use errors --clear              # Clear errors
chrome-use highlight @e1               # Highlight element
chrome-use inspect                     # Open Chrome DevTools for this session
chrome-use trace start                 # Start recording trace
chrome-use trace stop trace.zip        # Stop and save trace
chrome-use profiler start              # Start Chrome DevTools profiling
chrome-use profiler stop trace.json    # Stop and save profile
```

### Finding a page the user saved (`find-url`)

Search the user's local Chrome/Edge **bookmarks** by keyword — for internal
systems or previously-saved pages that public search can't reach. Local read, no
browser/daemon needed.

```bash
chrome-use find-url jira board          # all keywords must match (name or url)
chrome-use find-url --limit 10 invoices
chrome-use find-url --browser edge --profile "Profile 1" wiki
chrome-use find-url grafana --json      # {results:[{name,url,folder}], count}
```

Results are most-recently-added first. `javascript:`/`data:` bookmarklets are
skipped. (Visited-history search isn't included yet — bookmarks only.)

### Debugging forms / hidden state with `eval`

The a11y `snapshot` shows visible, interactive elements — it does **not** show
hidden inputs or a control's actual submitted value. When a form "looks filled"
but submit-validation rejects it, go straight to the DOM with `eval` instead of
guessing from the snapshot. This is usually the fastest way to find the real
problem (e.g. a hidden `point_choice=none` that the visible UI never exposes):

```bash
# Dump every field's name → value, including hidden inputs and unchecked radios
chrome-use eval "JSON.stringify([...document.forms[0].elements].map(e=>({name:e.name,type:e.type,value:e.value,checked:e.checked})).filter(e=>e.name))"

# Inspect one hidden field directly
chrome-use eval "document.querySelector('[name=point_choice]')?.value"

# Why won't it submit? Ask the browser's own validity API
chrome-use eval "[...document.forms[0].elements].filter(e=>!e.validity?.valid).map(e=>e.name+': '+e.validationMessage)"
```

## React / Web Vitals

Requires `--enable react-devtools` at launch for the `react ...` commands.
`vitals` and `pushstate` are framework-agnostic.

```bash
chrome-use open --enable react-devtools <url>    # Launch with React hook installed
chrome-use react tree                            # Full component tree
chrome-use react inspect <fiberId>               # Props, hooks, state, source
chrome-use react renders start                   # Begin re-render recording
chrome-use react renders stop [--json]           # Stop and print render profile
chrome-use react suspense [--only-dynamic] [--json]  # Suspense boundaries + classifier
                                                         # --only-dynamic hides the "static" list
chrome-use vitals [url] [--json]                 # LCP/CLS/TTFB/FCP/INP + hydration
chrome-use pushstate <url>                       # SPA client-side nav (auto-detects Next router)
```

## Accessibility audit

Runs an embedded axe-core audit with no CDN fetch. The engine executes private
partial audits through CDP across the active page's frame tree, so page CSP does
not block it and page-provided `window.axe` values remain intact. Accessibility
audits require a CDP browser and are unavailable on Safari or iOS WebDriver.

```bash
chrome-use a11y                                  # Audit the current page
chrome-use a11y <url>                            # Navigate, then audit
chrome-use a11y --tags wcag2a,wcag2aa            # Filter by axe rule tags
chrome-use a11y --selector "#main"               # Scope to a subtree
chrome-use a11y <url> --json                     # Structured results
```

JSON returns `counts` plus `violations` and `incomplete` arrays. Each rule has
`id`, `impact`, `help`, `helpUrl`, `tags`, `nodeCount`, and up to ten `nodes`.
Each node includes its axe `target` selector path, an HTML snippet, and
`failureSummary`. Nested target arrays preserve shadow DOM boundaries; multiple
path entries preserve iframe boundaries. Review `incomplete` rules manually.

## Init scripts

```bash
chrome-use open --init-script <path>             # Register before first navigation (repeatable)
chrome-use addinitscript <js>                    # Register at runtime; also runs in tabs opened later (returns identifier)
chrome-use removeinitscript <identifier>         # Remove it from every tab in the session
```

## cURL cookie import

```bash
chrome-use cookies set --curl <file>                             # Auto-detects JSON/cURL/Cookie-header
chrome-use cookies set --curl <file> --domain example.com        # Scope to a domain
```

Supported formats: JSON array of `{name, value}`, a cURL dump from
DevTools -> Network -> Copy as cURL, or a bare Cookie header. Errors never
echo cookie values.

## Network route by resource type

```bash
chrome-use network route '*' --abort --resource-type script       # Block scripts only (SSR-lock pattern)
chrome-use network route '*' --resource-type image,font --body '' # Stub images and fonts
```

## Environment Variables

Session-scoped internal DOM reads require an isolated execution context. If creation, recreation or node resolution cannot keep that context, the command returns `isolation_unavailable` rather than retrying in the page world. Failed isolated-context setup is cached for one second; a later read retries setup without reloading the page or falling back to the main world. Wait for navigation to settle and observe again; some same-process frame operations may remain unsupported. User-requested evaluation, site adapters, deliberate editor-model access and explicitly supplied contexts keep their existing semantics. The existing `AGENT_BROWSER_MAIN_WORLD=1` compatibility override disables this default isolation requirement; it is not a stealth-preserving workaround. This policy is independent of the extension cursor setting.

```bash
AGENT_BROWSER_SESSION="mysession"            # Explicit session name
AGENT_BROWSER_SESSION_ID="agent-id"          # Stable runner id for auto-isolation
CODEX_THREAD_ID="thread-id"                  # Recognized automatically for Codex tasks
AGENT_BROWSER_EXECUTABLE_PATH="/path/chrome" # Custom browser path
AGENT_BROWSER_EXTENSIONS="/ext1,/ext2"       # Comma-separated extension paths
AGENT_BROWSER_INIT_SCRIPTS="/a.js,/b.js"     # Comma-separated init script paths
AGENT_BROWSER_ENABLE="react-devtools"        # Comma-separated built-in init script features
AGENT_BROWSER_HIDE_SCROLLBARS="false"        # Keep native scrollbars visible in headless Chromium screenshots
AGENT_BROWSER_SPARSE_SCREENSHOT="0"          # Don't auto-attach a screenshot to a near-empty canvas snapshot
AGENT_BROWSER_PROVIDER="browserbase"         # Cloud browser provider
AGENT_BROWSER_STREAM_PORT="9223"             # Override WebSocket streaming port (default: OS-assigned)
AGENT_BROWSER_DASHBOARD_ALLOWED_HOSTS="ws.example.com"  # Extra hostnames the dashboard accepts (reverse proxy); only loopback names otherwise
AGENT_BROWSER_CLICK_MODE="dom"               # Click strategy: "" (default: scroll-in + coordinate
                                             #   click, DOM-dispatch fallback), "coord" (strict
                                             #   coordinate only), "dom" (always element.click())
AGENT_BROWSER_BACKGROUND_LINKS="all"         # (#468) open target=_blank links in a background
                                             #   tab. Unset = this in the user's window, never
                                             #   with --window dedicated; "off"/"0" = never;
                                             #   "cross-site"/"1"/"on" = other sites only.
                                             #   Read at daemon start
AGENT_BROWSER_NO_TAB_GROUP="1"               # Leave the session's tabs out of any tab group (same
                                             #   as --no-tab-group). Read at daemon start
AGENT_BROWSER_RESTORE_FOCUS="0"              # Turn off (#468, macOS, on by default): putting the app the
                                             #   user was in back in front when a tab a click opened
                                             #   raised Chrome. Read at daemon start
```

### Click reliability

`click` auto-scrolls the target into view first, then dispatches a coordinate
click. If that fails (a floating layer fails the occlusion guard, or the point
won't resolve) it falls back to a DOM-dispatched `.click()` on the intended
element. If a click *reports success but the page didn't react* — common for
autocomplete/menu `<li>` items that close on the input's blur — retry that one
with `AGENT_BROWSER_CLICK_MODE=dom` (a plain `<li>` has no focusable target, so
the input keeps focus and the item still selects). `=coord` disables the
fallback when you specifically want a hard failure on occlusion.

A DOM-dispatched click (the relay's default for left clicks) moves keyboard
focus like a real click: the clicked element, its nearest focusable ancestor,
or a label's control receives focus unless the click handler already moved it.
So `click <input>` followed by `press Meta+a` lands on that input, not on the
previously focused field.

### Stealth / anti-detection knobs (fork)

```bash
AGENT_BROWSER_CAPTURE_CONSOLE="1"     # Enable `console`/`errors` capture. OFF by default:
                                      #   a live CDP Runtime domain is a detectable bot signal,
                                      #   so console/errors return empty (with a hint) until set.
AGENT_BROWSER_TIMEZONE="Asia/Tokyo"   # --launch only. Native timezone override (IANA id, or
                                      #   "auto" to derive from locale). Aligns Intl+Date to a proxy.
AGENT_BROWSER_BLOCK_WEBRTC="1"        # --launch only. Hide local IP via WebRTC. Auto-forces WebRTC
                                      #   through the proxy when one is set; "0" opts out.
AGENT_BROWSER_HIDE_CANVAS="1"         # --launch only. Session-stable canvas/audio fingerprint noise.
AGENT_BROWSER_ADAPTIVE_REF="0"        # Disable adaptive @ref relocation (on by default; relocates a
                                      #   moved element by fingerprint when role/name re-query fails,
                                      #   only onto the same role + name — a renamed match is refused
                                      #   and offered as `try @eN`; every relocation is reported in
                                      #   data.relocated + on stderr).
```

> **Heads-up for `console` / `errors`:** capture is **off by default** in this stealth
> fork. Both commands return `{"messages":[]}` / `{"errors":[]}` plus a `hint` until you
> launch the session with `AGENT_BROWSER_CAPTURE_CONSOLE=1`. This keeps the CDP `Runtime`
> domain disabled (a known bot signal) for the common automation path.

Valid incremental snapshots return JSON `refs` only for nodes in the delta. A no-change delta has empty `refs`; the complete live session map and previously captured refs remain available. A full-tree fallback keeps the normal full-snapshot behavior.

`read --filter` uses literal, ASCII-case-insensitive text matching, not a regex. It prefers matching page headings with their descendants, then matching sections. Use `read --outline` to find a heading. `snapshot --filter` separately accepts a regex. `read --help` lists the reading options.

`stealth status` runs basic page probes. Its JSON adds `headless` (true/false for a locally launched browser, null for an external connection), `scope` and `warnings`. A known headless launch needs attention even if page UA/WebDriver probes pass. Headed launches preserve native page/worker fingerprints by default. Canvas/audio noise and disable-devtool wrapping remain explicit opt-ins. Headless uses a native virtual screen covering its initial window; an explicit `--args` screen configuration takes precedence. See [remote browser acceptance](connection.md#remote-linux-browser-acceptance).

A refused dynamic-form ref now reports `code: "stale_ref"` with `retryable: false`. Refresh `snapshot -i`, then use the current dialog's ref or a unique stable CSS/semantic locator; no input is sent by the refusal. Keep verification enabled and do not replace trusted input with a DOM click. For `debugger_access_denied`, close a visible autofill menu or save-login bar first; hiding a tab may not dismiss a save-login bar. Candidate-extension lookup is best effort and never replaces the original access denial.

Ordinary selector and `--clip` screenshots use the same CLI pixel-cropping path, including after page scroll. Viewport regions capture the existing surface; off-screen regions capture the full page before cropping. Neither path scrolls or activates the tab.

`scrollintoview` bounds the entire humanized wheel phase to 10 seconds, including target lookup and CDP replies. A stalled or errored phase stops without a direct-scroll fallback. If input was attempted, the error is `action_outcome_unknown`: Chrome may still be processing it, so inspect before retrying. A completed wheel phase that cannot reach the target may still use the existing direct-scroll fallback, which has its own 15-second limit.

### Bitwarden authenticator challenges

```bash
chrome-use auth login --bwu --item <id>
chrome-use auth login --bwu --totp --item <id>
chrome-use auth login --1password --totp --item <id>   # the same from 1Password
```

The default flow fetches TOTP after observing a code field. `--totp` reads only
TOTP and submits the current challenge; it skips passwords and `_autotype`.
It cannot be combined with `--no-submit` or `--passkey`. The selected login
must contain the authenticator setup key. Codes stay inside `bwu run` and the
secret command; do not retrieve them into the conversation. Pending verification
returns `needs` and `next`; only an observed completed sign-in gets `signedIn`.
Fields that only indicate verification, including inputs limited to fewer than six characters, stay pending (`otp: unsupported`); no TOTP is fetched or submitted automatically. This includes five-character Steam fields; inspect those before explicit `--totp`.
See `core/authentication` for setup, authorization and custom-sequence limits.

Regular Human pointer clicks now use a seeded 60–200ms settling pause after movement and before pressing. Fast clicks settle for a seeded 15–55ms and Off presses at once. A move that starts from rest (no pointer move for 300ms) reaches the target in several small moves at Off and Fast, not one long jump. Off inserts text without key events and scrolls without wheel events, and it failed the input-behavior checks on 2026-10-27, so use it only on pages that do not watch for automation. Human selector/ref clicks recheck the same live element at the landing point after the pause. A verified top-level `@ref` hidden by a small fixed/sticky bar on a viewport edge (a header, navigation bar or toolbar, whatever its tag) may use one trusted wheel gesture toward a clear position. The gesture is bounded to 10 seconds, uses humanize pacing, and keeps the original live handle and document epoch. Unknown wheel points, transport failures and context changes stop without a DOM-scroll fallback or input replay; the same element must pass the final exact hit-test. When a hover tooltip (`role=tooltip`) covers a `@ref` click target, usually opened by the control the pointer still rests on, the click first moves the pointer off it once (trusted, humanized) to a point outside the tooltip, the target and that control, and checks again before reporting the target occluded. The default trusted path still refuses dialogs, modal/popover blockers and unverifiable targets. `click stopped before press` means no mouse button was sent; inspect before retrying, because the pointer or viewport may have moved.

### Script approval barriers

Scripts pause at approval with `ok:false`, `confirmation_required:true`, the approval ID and prior operation trace; the CLI exits 3. JSON `optional`/`or` and JavaScript catches cannot advance past a held gate. Later bridge calls are blocked for that execution, including raw bridge calls. Existing `autoConfirm` may answer a command prompt, but a second native gate or refusal stops the program. Approve outside the paused execution, then continue only the remaining operations. A named JavaScript context starts a fresh execution next time; this does not approve or consume the held request.

Ordinary operation errors keep their existing catch, optional and fallback behavior. Pending trace entries contain operation names/status, never the held command arguments. Named contexts retain local declarations, so inspect their state after a paused program before continuing.

JSON refusals after `autoConfirm` carry `approval_refused:true` through nested programs; outer optional steps and catches also stop further browser calls. Ordinary errors and initial direct denials retain explicit optional/catch handling.
