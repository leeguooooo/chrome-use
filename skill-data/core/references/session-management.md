# Session Management

On the extension relay, agent tabs open in the background of the user's own
window, in the tab group of the project the session works on, titled
`✦ <project>`. The project is the side panel conversation's project folder,
else the git repository around the working directory, else the working
directory, so two terminals in one repository share one group. A title
another project already uses gets its parent folder added, once. With no
project (no working directory) a session has a group of its own. Each session
has its own references and drives only its own tabs: a tab another running
session opened is that session's lease, never adopted. Cookies and login
state belong to the profile and are shared.

`open <url>` does not open a page twice: when another of the session's tabs
already shows it (same url without its `#fragment` and tracking parameters
such as `utm_*`, `fbclid`, `gclid`), it switches to that tab in the
background without reloading it (`reusedTab: true`). If Chrome discarded every
matching tab, `open` loads the URL in a new background tab, reads its URL from
the renderer and leaves the discarded tabs in place. Older relays without
`ABExt.inspectTab` use cached tab state and can reuse an unloaded tab.
`open --new-tab <url>` opens
another tab anyway; `tab new <url>` always does. Different
projects never share tabs. The user's own tabs are never moved or grouped.
`AGENT_BROWSER_DEDICATED_WINDOW=1` puts them in a separate agent window instead.
`--no-tab-group` or `AGENT_BROWSER_NO_TAB_GROUP=1`, read when the session's daemon
starts, leaves the session's tabs out of any group: Chrome saves a group that is
open when its window closes, and no extension can delete it. An extension older
than the option makes the group all the same; the reply that opened the tab then
carries a `warning`, and the session works as usual.
`tab list --all` uses a passive connection even in a fresh session: no daemon,
window, tab or page attachment is created. Its `--match`, `--host` and
`--owner` filters work on that passive path too. When a daemon is running,
the CLI checks its `tab-list-filters` capability and verifies the returned
filters before displaying results.

## Ending a task: `done`

```bash
chrome-use done                      # close every tab this session opened
chrome-use --json done --keep t3     # keep nonblank t3 and read the handoff result
chrome-use done --keep --keep docs   # the active tab and the tab labelled docs
```

Run it at the end of every task that opened tabs, and decide yourself what to
keep; the user should never be asked. Keep only what they need to see or
continue: a page they asked to open, a result to act on, a logged-in page left
for them. Each kept tab leaves the session's close list before relay handoff.
The rest close and are read back like `close`. With `--launch`, `done --keep`
refuses to end the session because that would close the entire browser.

On the relay, include `--json` when running `done --keep` to see `notes`
and each `kept[]` entry. Check `ungrouped`,
`audioRestored` (automatic mute only), `released` (extension ownership) and
`detached` (debugger). Each is true on confirmation, false on failure and
null if unverified, including older replies. `unsupported` lists missing
extension methods. A partial handoff still protects the tab from cleanup.

Tabs you adopted or the user lent stay open either way. The JSON reply lists
adopted tabs left open in `adoptedTabsLeftOpen`. Blank task tabs close even
when selected with `--keep`. You get a `notes` entry for an adopted, lent
or blank tab only if `--keep` selected it.

`done` is safe to repeat: with nothing open it closes nothing and succeeds. After the
daemon's idle exit, `done --keep` reconnects first so it can find the tab. The MCP form is
`chrome_use_tabs` with `action: "done"` and `keep: ["t3"]`.

What happens without it:

- The daemon exits after 10 idle minutes but leaves its tabs open, so the next
  command of the same session picks them up again.
With ab-connect 0.5.119 and CLI 1.5.318, idle maintenance sleeps verified, untouched agent tabs after the session ends and 30 minutes of inactivity. Chrome keeps the tab and reloads it on return. In-page state can be lost. Set `AGENT_BROWSER_GROUP_CLEANUP_MS=0` before starting the daemon to opt out. Explicit close commands and manual `tabs cleanup` remain destructive.

Use `chrome-use tabs sleep preview` for exact duplicates in one window, `apply` to sleep eligible copies once, or `on` / `off` to toggle the five-minute check in this profile. Each pass checks up to 12 candidates idle for at least an hour, preserving a loaded copy. Active, pinned, audible, grouped, protected and editable pages are skipped. Missing site permission skips the page. A repeated `open` can reuse the session's current loaded background document at the same URL. Use `--new-tab` for a separate copy.

- When the last session working in a project's group idles out, the group is
  collapsed in the user's window at once; its tabs wait there for the
  project's next session, or for the 30-minute cleanup.
- A new session of the project takes over the tabs of the project's sessions
  whose daemon is gone (their lease has ended) and reuses them, the same page
  included, instead of opening more. Running sessions keep theirs.
- `done` in one of two running sessions of a project closes only the tabs
  that session opened or took over.
- A session from an older build, whose tabs are in a group named after the
  session, moves them under its project's group the first time it runs again.
- `chrome-use tabs cleanup` does all of that now for every ended session and
  also clears groups left by older builds (`⬉`, `🤖` or a bare session id in
  the title). Only tabs an agent created are ever closed.
- When Chrome restarts and restores its last session, the agent groups that
  were open come back. The extension (0.5.81+) takes their tabs out of the
  group and leaves them for the user; the session does not get them back, and
  its next command opens a new tab in a new group. Where the extension's option
  **Close agent tabs Chrome restores** is on, or the managed policy
  `closeRestoredAgentTabs` is set to true (a set policy decides instead of the
  option), the extension closes them at browser start instead;
  `chrome-use extension state` reports the setting as `closeRestoredAgentTabs`
  when the extension supports it. A tab of a session with `--no-tab-group` goes
  back to that session instead, where the extension can tell it from the other
  tabs by its address and its place in the window: the next command still opens
  a new tab, and `close`, `done` or the cleanup closes the restored one too. It
  stays open for the user when it comes back at another place in its window,
  when it is in front of it, when the user has stayed on it for 1.5 seconds,
  and when a session adopts it.

With ab-connect 0.5.50+, native-host disconnect schedules a first connection retry after 1 second.
Repeated failures back off through 2, 4, 8, 16 and at most 30 seconds; a
confirmed host resets the backoff. The Chrome alarm still recovers a restarted
worker. Command and event waits end when their socket closes, even if a session
or inspector still holds the old client. Old replies are not queued into a
replacement host; reconnect rebuilds current validated tab records.
Send failures and lost command replies report `action_outcome_unknown` with
`retryable: false`, because earlier parts of the operation may already have run. On the extension relay, a read-only command whose reply is lost reconnects and reads again once by itself.
For an interrupted write, inspect the page before deciding whether to repeat it.

If `close` remains incomplete because an old ownership record has only a
targetId and no tab identity, `close --forget-untracked` explicitly abandons
only untracked records omitted by two valid Chrome target-registry reads.
It never guesses a tab to close. JSON `ownershipDropped` names the records;
`verifiedAbsent: false` and `tabClosureUnverified: true` mean the original
Chrome tabs were not identified or reported closed. Defaults stay strict.
The option requires the relay and cannot be combined with a tab or `--all`.
One exception: a record taken over from an ended session that has no tab id is
dropped by `close`/`done` itself when the same two reads omit its target. Such
targets are listed in `ownershipDropped` and never in `tabsClosed`.

If a record still cannot be settled, look at `tab list` and `keep` any tab worth saving, then run `chrome-use session stop <session> --force`: it tries once more to close the tabs, drops the record of any it could not close and leaves those open.

After upgrading with Chrome open, the running native host may still be the
previous binary. Installed-file checks do not refresh it. When agent sessions
are idle, reload the chrome-use extension at `chrome://extensions` to replace
the host; reconnecting a session daemon does not do that. `status` reports
`health.nativeHostVersion` from the live handshake (null when unavailable),
separately from the installed CLI and `hostLauncherHealthy`. Missing or
mismatched runtime versions produce warnings. Missing call capability can
come from the host or extension; check both before deciding which to update.

The isolated cookies/storage described below apply to separately launched
browsers (`--launch`), not to sessions in your real Chrome profile.

**Related**: [authentication.md](authentication.md) for login patterns, [SKILL.md](../SKILL.md) for quick start.

## Contents

- [Named Sessions](#named-sessions)
- [Session Isolation Properties](#session-isolation-properties)
- [Session State Persistence](#session-state-persistence)
- [Common Patterns](#common-patterns)
- [Default Session](#default-session)
- [Session Cleanup](#session-cleanup)
- [Best Practices](#best-practices)

## Named Sessions

Use `--session` flag to isolate browser contexts:

```bash
# Session 1: Authentication flow
chrome-use --session auth --launch open https://app.example.com/login

# Session 2: Public browsing (separate cookies, storage)
chrome-use --session public --launch open https://example.com

# Commands are isolated by session
chrome-use --session auth fill @e1 "user@example.com"
chrome-use --session public get text body
```

## Session Isolation Properties

Each session has independent:
- Cookies
- LocalStorage / SessionStorage
- IndexedDB
- Cache
- Browsing history
- Open tabs

## Session State Persistence

### Save Session State

```bash
# Save cookies, storage, and auth state
chrome-use state save /path/to/auth-state.json
```

### Load Session State

```bash
# Restore saved state
chrome-use state load /path/to/auth-state.json

# Continue with authenticated session
chrome-use open https://app.example.com/dashboard
```

### State File Contents

```json
{
  "cookies": [...],
  "localStorage": {...},
  "sessionStorage": {...},
  "origins": [...]
}
```

## Common Patterns

### Authenticated Session Reuse

```bash
#!/bin/bash
# Save login state once, reuse many times

STATE_FILE="/tmp/auth-state.json"

# Check if we have saved state
if [[ -f "$STATE_FILE" ]]; then
    chrome-use state load "$STATE_FILE"
    chrome-use open https://app.example.com/dashboard
else
    # Perform login
    chrome-use open https://app.example.com/login
    chrome-use snapshot -i
    chrome-use fill @e1 "$USERNAME"
    chrome-use fill @e2 "$PASSWORD"
    chrome-use click @e3
    chrome-use wait --load networkidle

    # Save for future use
    chrome-use state save "$STATE_FILE"
fi
```

### Concurrent Scraping

```bash
#!/bin/bash
# Scrape multiple sites concurrently

# Start all sessions
chrome-use --session site1 open https://site1.com &
chrome-use --session site2 open https://site2.com &
chrome-use --session site3 open https://site3.com &
wait

# Extract from each
chrome-use --session site1 get text body > site1.txt
chrome-use --session site2 get text body > site2.txt
chrome-use --session site3 get text body > site3.txt

# Cleanup
chrome-use --session site1 close
chrome-use --session site2 close
chrome-use --session site3 close
```

### A/B Testing Sessions

```bash
# Test different user experiences
chrome-use --session variant-a open "https://app.com?variant=a"
chrome-use --session variant-b open "https://app.com?variant=b"

# Compare
chrome-use --session variant-a screenshot /tmp/variant-a.png
chrome-use --session variant-b screenshot /tmp/variant-b.png
```

## Default Session

When `--session` is omitted, chrome-use first looks for a stable runner ID.
Codex exposes `CODEX_THREAD_ID`, so separate Codex tasks automatically receive
different `cu-…` sessions. Other runners can set
`AGENT_BROWSER_SESSION_ID`. A plain shell with no recognized runner ID uses the
`default` session:

```bash
# These use the same derived task session, or "default" in a plain shell
chrome-use open https://example.com
chrome-use snapshot -i
chrome-use close
```

The derived name is `cu-<repo>-<tag>`: `<tag>` comes from the agent/terminal
ID and `<repo>` is only the cwd basename. Running a command from another
directory would mint a different name and hit a fresh daemon with no refs, so
when a live daemon already carries the same agent tag under another prefix,
that session is reused and your tabs and refs survive a `cd`. Explicit
`--session <name>` / `AGENT_BROWSER_SESSION` still win.

An "Unknown ref" error names the session that answered and says whether it
holds any refs. "no snapshot has run in this session" means the command reached
a different session than the one you snapshotted (another directory or
terminal): run `chrome-use session list` and pin with `--session`. If it lists
the ref range it does have, the page changed since the snapshot.

## Session Cleanup

The background daemon recycles after its idle timeout. In a real/external
Chrome this disconnects without closing session-created tabs, so their URL and
in-page state survive until the next command reconnects. Explicit `close` or
`session stop` remains the intentional cleanup path and closes created tabs.
`close` reads the tabs back and reports `tabsClosed` and `verifiedAbsent`; when
one is still open or cannot be confirmed gone it fails with `close incomplete`,
names the tab, and keeps the session and its ownership so `close` can be retried.
After idle exit, stop rediscovers the browser and validates persisted ownership.
If rediscovery fails or identifies another browser, reconnect using the original
connection options and run close; stop reports failure and retains ownership.

```bash
# Close specific session
chrome-use --session auth close

# List active sessions
chrome-use session list

# Stop the current session daemon gracefully
chrome-use session stop

# Stop a named session daemon
chrome-use session stop auth

# Stop all session daemons
chrome-use session prune
```

Files of sessions unused for a day are removed when a daemon starts, and by `session prune`: not a session that still owns, keeps or lent out tabs, nor a `--launch` session nobody closed. `AGENT_BROWSER_SESSION_GC_TTL_SECS` changes the age; `0` turns off the automatic pass only.

## Best Practices

### 1. Name Sessions Semantically

```bash
# GOOD: Clear purpose
chrome-use --session github-auth open https://github.com
chrome-use --session docs-scrape open https://docs.example.com

# AVOID: Generic names
chrome-use --session s1 open https://github.com
```

### 2. Always Clean Up

```bash
# Close sessions when done
chrome-use --session auth close
chrome-use --session scrape close
```

### 3. Handle State Files Securely

```bash
# Don't commit state files (contain auth tokens!)
echo "*.auth-state.json" >> .gitignore

# Delete after use
rm /tmp/auth-state.json
```

### 4. Timeout Long Sessions

```bash
# Set timeout for automated scripts
timeout 60 chrome-use --session long-task get text body
```

## Idle recovery and persisted session names

Every other session's launched browser *is* closed after the daemon sits idle
(`AGENT_BROWSER_IDLE_TIMEOUT_MS`, default `600000`; set `0` to keep it). If that
happens, the next command launches a fresh browser rather than failing — and
says so in a warning. Read it: the new window is empty, so a half-filled form,
a logged-in tab, or anything typed into the old window is gone. That warning is
the difference between "the page navigated away" (it did not) and "the browser
was replaced" (it was). For a long-running flow with idle gaps, set
`AGENT_BROWSER_IDLE_TIMEOUT_MS=0` or keep the session busy.

To reclaim daemon workers without restarting every browser connection, use
`chrome-use session stop [name]` for one session or `chrome-use session prune`
for all active session daemons. Both commands stop workers gracefully.

### Persist session across runs

```bash
# Log in once, save cookies + localStorage
chrome-use state save ./auth.json

# Later runs start already-logged-in
chrome-use --state ./auth.json open https://app.example.com
```

Or use `--session-name` for auto-save/restore:

```bash
AGENT_BROWSER_SESSION_NAME=my-app chrome-use open https://app.example.com
# State is auto-saved and restored on subsequent runs with the same name.
```
