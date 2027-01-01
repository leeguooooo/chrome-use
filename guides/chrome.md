# Install and connect Chrome

[Project home](../README.md) · [简体中文](chrome.zh.md)

[Install](#install) · [Connect to Chrome](#connect-to-chrome) · [How it works](#how-it-works) · [Tab ownership and recovery](#tab-ownership-and-recovery)

## Install

**macOS / Linux**

```bash
curl -fsSL https://raw.githubusercontent.com/leeguooooo/chrome-use/main/install.sh | sh
```

**Windows** (PowerShell)

```powershell
irm https://raw.githubusercontent.com/leeguooooo/chrome-use/main/install.ps1 | iex
```

Downloads the prebuilt binary for your platform from the latest [GitHub Release](https://github.com/leeguooooo/chrome-use/releases) and installs `chrome-use`. No npm, no tokens.

<details>
<summary>Other ways to install</summary>

- **Pin a version:** `curl -fsSL https://raw.githubusercontent.com/leeguooooo/chrome-use/main/install.sh | AGENT_BROWSER_VERSION=v1.7.14 sh`
- **Custom location:** `curl -fsSL … | AGENT_BROWSER_BIN_DIR=$HOME/bin sh`
- **macOS app bundle:** on a Mac the installer puts `ChromeUse.app` (signed and notarized) in `<prefix>/share/chrome-use/` next to the bin directory, `~/.local/share/chrome-use/` by default, and `chrome-use` is a symlink into it. That way System Settings → Privacy & Security → Files and Folders lists chrome-use once, as "ChromeUse" with its icon, when an agent you run from the side panel works in a project under Documents, Desktop or Downloads. `AGENT_BROWSER_NO_APP_BUNDLE=1` installs the bare binary instead.
- **Windows, pin a version or location:** `$env:AGENT_BROWSER_VERSION = 'v1.7.14'` or `$env:AGENT_BROWSER_BIN_DIR = 'D:\tools'` before the `irm … | iex` line. It installs to `%LOCALAPPDATA%\Programs\chrome-use` by default and adds that to your user PATH, keeping the existing entries exactly as they were (opt out with `$env:AGENT_BROWSER_NO_PATH = 1`). No admin rights needed.
- **Windows, by hand:** download `chrome-use-win32-x64.tar.gz` and its `.sha256` from the [Releases page](https://github.com/leeguooooo/chrome-use/releases), check that `(Get-FileHash chrome-use-win32-x64.tar.gz -Algorithm SHA256).Hash` matches the `.sha256` file, extract with `tar -xzf chrome-use-win32-x64.tar.gz`, and put `chrome-use.exe` on your PATH. Check the hash before running it: an interrupted download still extracts into an `.exe`, which then fails at launch with an access violation (exit code `-1073741819`, `0xC0000005`) rather than anything that says the download was incomplete.
</details>

### Install with Nix

Run it once, no install: `nix run github:leeguooooo/chrome-use -- --help`.
The flake also ships a home-manager module and a NixOS module (`programs.chrome-use.enable = true`); on NixOS the native-messaging host is registered per-user, so run `chrome-use extension connect` once after switching (it registers the host the same way `extension install` does, then attaches to the extension relay).
Dev shell: `nix develop` (rust toolchain + node 24 + pnpm + chromium + vhs).
Full snippets: [install guide](https://chrome-use.leeguoo.com/en/install.html).

## Connect to Chrome

With multiple connected profiles, new sessions require a matching route, ChooseBrowser rule, or default. Run `chrome-use browsers` and choose `--browser <id>`. To keep a default, merge `{"profiles":{"default":"Leo"}}` into `~/.chrome-use/config.json` using your profile name. Existing sessions keep their bindings.

Install the [**chrome-use** extension from the Chrome Web Store](https://chromewebstore.google.com/detail/chrome-use/knfcmbamhjmaonkfnjhldjedeobeafmk), then register the local bridge once:

```bash
chrome-use extension install      # register the native-messaging host (one-time)
chrome-use open https://x.com/home
chrome-use status                 # Chrome process, native host, relay, and session health
```

On macOS/Linux, `chrome-use extension install` also registers the native host in existing custom data directories of running Chromium-family browsers started with `--user-data-dir=<path>`. For a browser that is not running or cannot be discovered, use `chrome-use extension install --user-data-dir "/path/Chrome Data"`; `--user-data-dir=<path>` is also accepted and the option may be repeated. Every explicit directory must already exist. The command lists written manifests and reads back their name and launcher path. This confirms registration only: reopen the side panel in that Chrome or wait for automatic reconnection. Windows uses HKCU registration and rejects this option. Discovery scans only the current user’s processes. Failures in discovered directories warn and skip that registration; default and explicit directory failures remain errors (retry with `--user-data-dir`). Successful custom registrations are recorded in `~/.chrome-use/custom-host-dirs.json` for status and uninstall even when the browser is stopped. Recording failures warn that uninstall may leave manifests behind.

`chrome-use open` then drives your real, logged-in Chrome over **native messaging**: no debug port, no token, and **no "Allow remote debugging?" dialog, ever**. The raw remote-debugging-port alternative (which pops a consent dialog) is described in the [real Chrome guide](https://chrome-use.leeguoo.com/en/real-chrome.html).

On macOS/Linux, the generated native-host launcher keeps the installation's
`HOME` and optional absolute `CHROME_USE_RELAY_DIR`, even if Chrome starts it
with a different environment. Without an override at installation it clears an
inherited relay override. To refresh an existing launcher, rerun `extension
install` with the intended environment; private rigs should also pass
`--no-open --no-profile` and set `CHROME_USE_NO_BROWSER_SCAN=1`.

`browsers --who <domain>` inspects cookie names on disk, never values; presence
is not proof that a session is still accepted. On macOS, SQLite reads use the
PATH `sqlite3` first and fall back to `/usr/bin/sqlite3` only when it cannot
start because it is missing or has an unsupported executable format. Execution
permission denials and errors from an already-started SQLite query remain
explicit errors; locked or corrupt databases are not retried with another tool.

If the relay is offline, run `chrome-use status` and `chrome-use browsers`. Open the intended profile if Chrome is stopped. If the native host needs repair or the extension popup in that profile says **Not paired**, run `chrome-use extension install --all-profiles`, fully quit Chrome, and reopen it. If the extension is paired and the relay stays offline, reopen the popup or reload the extension at `chrome://extensions`. Retry `chrome-use connect --browser <profile>` to verify the connection.

`extension install` is the one-time setup. `chrome-use extension connect` (alias `chrome-use reconnect`) re-attaches to an already-installed extension's relay without reinstalling anything. Chrome still shows its "chrome-use started debugging this browser" bar on attached agent tabs; `chrome-use extension connect --silent` removes it by restarting Chrome once with `--silent-debugger-extension-api` (tabs and logins are restored; it refuses when several Chrome instances are running). `--keep-banner` leaves Chrome alone, and without either flag it asks first in an interactive terminal. `chrome-use reconnect` and `extension connect --browser <profile>` restart Chrome only with `--silent`, and never when the selected profile's relay is refusing connections.

AI tabs open by default as background tabs in the window you are using, without taking focus; each project has its own tab group, whose title starts with ✦, so it stands apart from your own tabs. Sessions whose daemon starts with `--window dedicated` (or `AGENT_BROWSER_DEDICATED_WINDOW=1`) share one background agent window per Chrome profile instead, and your own window stays separate. The option is read when a session's daemon starts: a later command of a running session does not switch it. Existing windows with verified agent ownership are reused, including fullscreen windows. Unknown ownership or failed placeholder cleanup refuses instead of creating more windows. User tabs are never moved or deleted to reclaim a window. If you open or drag your own tabs into the agent window, that window becomes yours: agent tabs already there keep working, and new agent tabs go to one fresh agent window that later sessions share.

`--no-tab-group` (or `AGENT_BROWSER_NO_TAB_GROUP=1`) leaves a session's tabs out of any tab group: you see plain background tabs. Chrome saves a tab group that is still open when its window closes, shows it in the bookmarks bar, and lets no extension delete it there, so the option suits a session that often has a tab open when you close Chrome. Which tabs belong to the session does not depend on the group. The option is read when the session's daemon starts, and the connected extension has to know it: an older one puts the tabs in the group all the same, and the reply of each command that opened one carries a warning. When Chrome restores its last session by itself, such a tab goes back to its session, and the session's next `close` or `done`, or the cleanup once the session has ended, closes it. The extension knows the tab by its address and its place in the window. A tab that comes back at another place (Chrome leaves out a tab that had not loaded anything), one it cannot tell from another one, one in front of its window, one you switch to and stay on for at least 1.5 seconds before the session returns, and one you bring back yourself later (with Ctrl+Shift+T, or after a crash) stay open for you. One exception: while Chrome runs without any window, as it can on macOS, the extension cannot tell a window you bring back from one Chrome restores. A tab in it that has the session's page at the same place, and is not in front, then counts as the session's. **Close agent tabs Chrome restores** (below) is about tab groups and does not reach these tabs.

When Chrome restores its last session, the agent tab groups that were open come back with it. The extension takes their tabs out of the group, which also deletes the tab group Chrome saved, and leaves the tabs open for you; a session that is still running does not take them back, and its next command opens a new tab. For a browser an agent works in unattended, turn on **Close agent tabs Chrome restores** under Task tabs in the extension's options, or set the managed policy `closeRestoredAgentTabs` to `true` (see [Permissions](https://chrome-use.leeguoo.com/en/permissions.html#managed)), which decides instead of the option when it is set: the extension then closes those tabs at browser start, unless that would close the browser's last window. `chrome-use extension state` reports the setting the next start will use as `closeRestoredAgentTabs`.

Extension versions with **Mute new task tabs** in settings enable it by default. Chrome opens task tabs through its normal navigation path, and the extension mutes each new tab as soon as Chrome returns it. Chrome applies the mute to the whole tab, including audio from embedded cross-origin players. The extension mutes popups after Chrome reports the agent tab that opened them and mutes native `tab duplicate` results after Chrome returns the new tab ID. Personal and adopted tabs keep their audio settings. Turn off the setting to allow audio in future agent tabs and popups. Both `keep` and `done --keep` try to undo only the automatic mute. On the relay, run `chrome-use --json done --keep t2` to see `kept[].audioRestored` and `notes`. Reclaiming it with `keep --release` preserves its current audio settings.

By default chrome-use emulates focus on its background tabs, so they keep rendering and running timers at full rate. In our tests (Chrome 158, Linux) such a tab reported `document.visibilityState` `visible` and `document.hasFocus()` true, and a page can act on that: a chat app may mark the open conversation read or show you as active. Set `AGENT_BROWSER_KEEP_HIDDEN=1` in the daemon's environment (`chrome-use daemon restart` after a change) to leave agent tabs `hidden` and unfocused. chrome-use then draws a frame without showing the page when a command needs one, inserts typed text with `Input.insertText` on a page without input focus, and scrolls with `scrollBy` unless `--at` or `--frame` asks for the wheel. Clicks and typing still give the page input focus.

Browser commands normally require an open window in the selected Chrome profile. If its relay is down while Chrome is running and Local State does not list that profile as active, recovery first waits for the same profile to remain unlisted for 20 seconds. This gives a recently opened window or relay time to finish starting; active or unknown metadata cancels the pending window request. Recovery then requests one profile window and checks again 20 seconds after that request, within the existing 45-second relay wait. Opening a window does not prove the relay connected. This recovery can briefly bring Chrome to the foreground on macOS. Focus restoration is best effort; it does not guarantee returning to another Chrome window. This exception applies only to profile recovery; ordinary tab actions stay in the background. `status` only reads metadata and never opens a window. `AGENT_BROWSER_NO_AUTO_RECONNECT` disables automatic recovery. Missing or malformed metadata does not trigger a window request. An ambiguous process command line still counts as a running user browser; only a clearly separate automation instance on another data root is excluded. If recovery still cannot connect, follow the reported profile or relay error; do not restart Chrome merely because its relay is down.

A relay timeout means a command missed its deadline. Tab metadata cannot prove
blocked JavaScript or a healthy command channel; screenshots can remain pending
while JavaScript answers. Preserve the tab, inspect `status` and `tab inspect <ref>`,
avoid overlapping capture retries, and verify an action's effect before repeating
it. If the probe also fails, inspect its reason before treating the tab as closed.

### Multi-profile Chrome: ChooseBrowser rules

If you keep several Chrome profiles (work, personal, a client's), you already know which account each site belongs to, and you tell us with `--browser` every time. [ChooseBrowser](https://choosebrowser.leeguoo.com) is a macOS link router that stores that mapping. When it is installed, `chrome-use open <url>` without an explicit `--browser` follows the rule you already wrote for that site, and says so:

```
$ chrome-use open https://github.com/my-org/repo
· using Chrome profile Profile 14 — a ChooseBrowser rule routes this site there
  (github.com|/my-org*). Override with --browser <id|email>, or skip with
  --no-choosebrowser.
```

Read-only, and invisible if you do not use it: no rules file means no behaviour change and no message. A rule is binding: chrome-use never opens the site in a different profile. If the rule's profile is not connected, the command fails and names `chrome-use connect --browser <profile>`. If the session is already bound to another profile, it fails and suggests a new `--session` or `--no-choosebrowser`. `--browser` and config routes still win. The check covers `batch` steps, MCP tool calls and script steps as well as direct commands. A rule whose profile no longer exists only warns. `chrome-use doctor` lists each rule and whether its profile is connected. Add `--remember` to an explicit `--browser` and chrome-use asks ChooseBrowser to write the rule back, behind its own confirmation dialog.

<a href="https://choosebrowser.leeguoo.com"><img src="../docs/assets/choosebrowser-profiles-en.jpg" alt="ChooseBrowser: every Chrome profile gets a row" width="640" align="right"></a>

**ChooseBrowser** is a macOS link router by the chrome-use author. Set it as your default browser once, and every link you click asks which browser, or which Chrome profile, it should open in.

- A row for every profile in Chrome, Edge, Brave, Vivaldi or Chromium; work, personal and client accounts stay apart.
- Rules that match a path, not just a domain, so one site can route to two browsers.
- `⌘1`–`⌘9` opens instantly, `⌥↵` teaches it once, and it learns which browser you prefer per site.
- No accounts, no tracking, no analytics. Optional sync through your own iCloud.

Free for 7 days, then **US$4.99 one-time for up to 3 Macs**. Notarized `.dmg`; macOS 26 or later. [Download](https://choosebrowser.leeguoo.com) · [Full guide](https://chrome-use.leeguoo.com/en/choosebrowser.html). chrome-use does not depend on it.

<br clear="all">

For standalone headless tasks, start Moli with `moli serve --host 127.0.0.1 --port 9222 --layout` and connect with `chrome-use --cdp 9222 open <url>`. On macOS arm64, chrome-use 1.5.296 and Moli 1.1.29 passed navigation, interactive snapshots, form input, clicks, screenshots and tab cleanup on two local pages.

For a running hosted Chrome, pass its full browser-level WebSocket URL to `--cdp`. The [remote tab inventory example](https://chrome-use.leeguoo.com/en/commands.html#remote-chrome-inventory) shows how to check the named endpoint for a known tab before using it.

## How it works

![how it works](../assets/how-it-works.webp)

Your **chrome-use CLI** talks to a tiny **browser extension** through a small
native host that Chrome starts for the extension over **native messaging**. The
host serves the CLI on a WebSocket bound to `127.0.0.1`, at an unguessable path
that it writes to a file for the CLI, by default `~/.chrome-use/relay-cdp-url`
(`CHROME_USE_RELAY_DIR` moves it; an install from before the rename keeps
`~/.agent-browser`): *no token, no remote server*. The extension uses
`chrome.debugger` to drive the tabs you target in **your own, already-logged-in
Chrome**, then hands results back to the CLI. Everything stays on your machine.

![architecture](../assets/architecture.webp)

Each project gets its **own colored Chrome tab group**, `✦ <project>`: the git
repository around the agent's working directory, else that directory (a side
panel conversation uses its project folder instead, when it has one and the
folder exists). The sessions of a project share its group, and a session keeps
the group it first joined, also when it is used again from another project.
Chrome keeps a tab group within one window, so a project with tabs in two
windows has a group in each, and one window can hold more than one group of the
project, for example after a rename; the sessions guide says how the extension
finds and renames groups. By default each `--session` drives only its own tabs:
those it opened, which go into the group; those it took with `tab adopt` or
`--tab <handle> --force`, which stay where they were; and those its
record names when its daemon starts, including the tabs an ended session of
the project opened. A tab already filed under the project when the daemon
starts that no record names (one another session adopted, or one of yours that
ended up in the group) is listed but not driven: a session with no tab of its
own refuses page commands rather than run them there, and `tab adopt` takes
it. A tab that joins the project's tabs while the daemon runs, such as a pop-up
of the session's work, is taken when the session re-reads its tabs (`tab
list`, for example). It leaves out, wherever they are, the tabs another
session still at work opened and those left for the user (with `keep`, for
example). A daemon started by `chrome-use adopt <spec>` takes only the tab that
names when it starts. If the session had already joined its project's group, its
later re-reads take tabs as above; a new session started this way does not join
the group and works in a group named after the session instead. A session takes
any other tab only through a command aimed at that tab: `tab adopt` takes the
user's or another session's tab, also a running one's, and
`--tab <handle> --force`, meant for when the user asks for it, takes one in
place and runs its command there. Later commands can then act on that tab
without naming it again. A tab a session adopted it can drive but not close;
`tab close <handle> --force`, also meant for when the user asks, closes a tab
the session does not own. So agents in different sessions can share one real
browser concurrently; outside the cases above, none drives another's tabs, or
yours. The session comes from `--session`, else `AGENT_BROWSER_SESSION`, else a
`session` in the config: the `chrome-use.json` in the current directory over
`~/.chrome-use/config.json`, or the one file `--config` or
`AGENT_BROWSER_CONFIG` names. A project's `chrome-use.json` sets preferences and
may add guards; it cannot choose a browser, profile, extension, script, proxy or
policy file, or drop a guard you set, unless you list the folder under
`trustedProjects` in `~/.chrome-use/config.json`. An `AGENT_BROWSER_SESSION` set to an empty value
skips the config's `session` too. Otherwise chrome-use derives a stable session
from the agent's ID, such as Codex's `CODEX_THREAD_ID`, else from the terminal's
ID, such as `TMUX_PANE`, and otherwise uses the `default` session. Agents that
end up with the same session, such as two that share a configured session or two
without an agent ID in one terminal pane, share its daemon and active tab, so
give them distinct `--session` values. Session naming, `session list` / `stop` /
`prune`, ownership handoff, and daemon recovery are covered in the [sessions
guide](https://chrome-use.leeguoo.com/en/sessions.html).

Use `chrome-use --session work session name --json` to read the session's own
`name` and the stored group `label`. Keep global options first on v1.7.11 and
earlier, where trailing option values can overwrite the name. After joining
the project group, `chrome-use --session work session name "Order tracking"`
updates the shared title and asks Chrome to rename existing groups.
`chrome-use --session work session name --clear` clears only the session's own name.

## Tab ownership and recovery

Upgrading installed files does not replace an already-running native host. With Chrome open during an upgrade, reload the chrome-use extension at chrome://extensions when agent sessions are idle. Reconnecting a session daemon does not replace the host. Status reports health.nativeHostVersion from the live handshake (null when unavailable), separately from the installed CLI and hostLauncherHealthy; unavailable or mismatched runtime versions produce warnings.

After a refused first `open`, `tab list --all` can still inspect the session's bound profile or configured CDP endpoint passively, with the same `--match`, `--host` and `--owner` filters. It creates no driving connection and does not bypass mixed-window guards. When using a running daemon, the CLI checks that it advertises `tab-list-filters` and confirms the requested filters.

Before using a filter such as `chrome-use tab list --all --host docs.example --limit 5`, check that `chrome-use tab --help` lists `--host <hostname>`. Older CLIs can silently ignore filters and return unrelated tabs.

A passive query includes adopted tabs under `--owner self` when the browser and target match the session's record. If the daemon requests approval, the CLI and MCP return the `confirmation_id` and approval details before any tab rows.

`status`, `extension status`, and doctor's relay check read `ABExt.state` over one diagnostic connection with a total 10-second budget. An error reply falls back to `ABExt.inspectTab` on that same connection. They send no debugger commands. The debugger summary passively counts answered commands (including non-timeout errors) and timeouts with “in the last 10 min” for a full reporting window, otherwise “since the extension worker started <age> ago” (whole seconds below 120 seconds, such as “45s”; whole minutes otherwise, such as “3 min”). No samples means “not exercised”; an older extension without health data reports that explicitly. Counts use bounded one-second buckets and reset when the service worker restarts. If commands keep failing, reload the chrome-use extension at `chrome://extensions` or restart Chrome.

Extension 0.5.48 adds a guarded native-tab-group operation used by Thermo. It accepts only an explicitly reviewed list, rechecks every tab, preserves existing/current/pinned/audible/private/agent tabs, keeps windows and profiles separate, journals before mutation, verifies the result, and supports one-shot undo without replaying an uncertain action. Ordinary chrome-use sessions still cannot mutate tabs they do not own.

New native hosts acknowledge diagnostic connections and skip `attachAll`. A still-running older host performs its usual `attachAll` once; the diagnostic notice recommends reloading the extension after upgrading to start the new host. Possible duplicate extensions are identified from sidecar identities and concurrent TCP liveness checks with a one-second limit and no WebSocket handshake. Matching account/browser with distinct extension ids does not prove a shared Chrome profile: disable one only if both are installed in the same profile.

Concurrent requests attaching the same tab share one complete attachment. Replies from an old native-host connection are never replayed onto its replacement; reconnect re-announces the current tab state. Automatic detach recovery skips tabs discarded by Chrome. Optional idle debugger release (`ab_idle_detach_secs`, disabled by default) preserves active tabs in every window and rechecks command activity before releasing a background tab.

JSON health contains `transportResponsive`, `hostDiagnostic`, `nativeHostVersion`, `debugger`, and `extensionHealth` (`windowMs`, `workerAgeMs`, `answered`, `timedOut`, `lastTimeout`, or null). `connectedProfiles` and `warnings` remain available. `extension status --json` retains `relayUp` as endpoint presence and `installed` as the native-messaging host; `extensionState` (`enabled` / `disabled` / `absent`) is the extension itself across profiles, and text output lists a disabled profile with Chrome's decoded reason (`1024 = corrupted`) and its fix, as `browsers` does. A command that needs a relay, such as `open`, fails at once instead of waiting when the extension is disabled everywhere it is installed, and otherwise fails after the CLI's ~45s reconnect wait (it used to wait again in the daemon, about 4 minutes in all), and `connect --browser` does the same for a disabled profile unless `--wait <secs>` is given. Without node/npm on PATH, `site update` says OpenCLI was skipped and why; `status --json` uses an extension transport reply. Update an older extension when a newer version is published; if the live extension is newer than this CLI expects, run `chrome-use upgrade`. Only `installType: development` identifies a development install. On macOS/Linux, doctor shows one-minute system load and CPU count; load above twice the CPU count warns and adds a hint to relay/CDP timeout errors.

A field that shows your text is not proof the page saved it. `fill` warns
when the form's Save/Submit was disabled before the edit and still is,
`click` refuses a disabled control and reports `dispatch: dom` when it had to
fall back to an untrusted `element.click()`, and `snapshot` marks a button
that wraps a checkbox as `[toggles=checkbox(checked=true)]`, because clicking
it flips a setting (in LinkedIn's profile-language dialog, it deletes that
language's profile). `click`, `dblclick`, `press`, `focus` and `tap` also
refuse a ref the snapshot marked `[hidden]` (`hidden_target`), except hidden
checkbox, radio and switch controls behind a styled label. After the
value-setter fallback, `select` reads the field back and fails with
`select_wrong_option` if another option is selected or `select_unconfirmed` if
the `<select>` was replaced. `upload` resolves relative paths against the
caller's working directory and fails with `upload_file_missing` before
attaching when a path is not a file. `upload ... --expect-origin https://example.com`
hands the file over only to an input on that site's own page. Out-of-process frames use their own origin. Same-process child frames are refused. On another site it
fails with `upload_origin_mismatch`; when the page redirects meanwhile the upload
fails too, and the new page gets nothing. Running `session done` on a session that
is not handed off closes nothing and suggests `chrome-use --session <name> done`.

When `open <url>` finds only discarded copies of that page in the session, it
loads the URL in a new background tab and checks that its renderer responds.
Chrome keeps the discarded tabs. Older relays without `ABExt.inspectTab` rely on cached tab state and can reuse an unloaded tab.

In Vivaldi 8.3, a newly created background tab can stall at `Page.enable`.
In the default tab group in your browser window, ab-connect 0.5.110+ checks that
the session still owns the same inactive, untouched tab and its current and
pending URLs are blank. It can then open `about:blank` in that tab so chrome-use
can retry setup once. Dedicated windows (`--window dedicated`) skip this recovery.

Tab creation, selection, and adoption stay in the background by default. On macOS,
a page that opens a tab itself can briefly bring Chrome to the front. The click
reports `focusRestored` and, when restoration is unconfirmed, a `focusNote`.
If Chrome appears before the relay lists the popup, chrome-use checks once more
after 150 ms. On that check, the popup must name the clicked tab as its opener.
For a read-only link with an ordinary `href`, `click @ref --new-tab` opens the
destination in a background tab and skips the page’s click handler. In a
same-origin loopback test on Chrome 155, the first request carried the
`SameSite=Strict` session cookie and the source tab stayed selected.
`--activate` (alias `--front`) and `bringToFront` are the explicit exceptions:
they change the visible tab, focus that Chrome window and leave the tab in the
foreground, so agents are told to use them only when you ask. If new-tab initialization
fails, chrome-use retains the target and reports its ID. Use
`chrome-use tab select <targetId> --activate`, then `chrome-use snapshot -i`
to verify recovery, keeping the same session and connection endpoint. Do not
repeat `tab new` or automatically replay an action whose outcome is unknown.

Tab ids and labels survive a reconnect (a relay restart, for example): each
stays bound to the same Chrome tab, and one whose tab is gone is refused rather
than given to another tab. If the tab the agent was driving is gone, commands
on the current tab are refused until it picks one with `tab select <ref>`,
`tab new` or `--tab <ref>`, so nothing runs in a tab it never chose.

Relays without `ABExt.inspectTab` keep the renderer-based `get url` read only when Chrome reports that method unsupported; permission, protected-frame and other failures still fail. Explicit navigation of a missing encoded tab follows only existing Chrome-confirmed replacement/target recovery, rechecks tab grants and still refuses a closed tab.

When an autofill extension frame blocks debugger access, `get url` can still read
Chrome's live record for the exact pinned tab. This is an address-bar diagnostic,
not a renderer-liveness check or proof of sign-in; internal origin checks still read the document. Explicit `open <url>` uses the
browser tab API before attempting debugger recovery, so an old protected frame
or a failed attachment cannot permanently trap navigation. Tab grants still
apply; child-frame or referrer-bearing navigation still needs CDP. No input,
form submission or login is replayed. This restores an explicit exit path; it
does not guarantee that a third-party menu can be closed automatically under
stealth mode. These navigation changes require relay extension 0.5.98+.

`--allow-focus-recovery` authorizes one native Escape recovery for this invocation only. On Windows extension relay with extension 0.5.103 or later and a recovery-capable native host, a protected Bitwarden menu blocking debugger access may trigger a brief focus change to the bound agent window. Native foreground verification waits at most 500 ms after that single focus request; it never requests focus again. It requires an active agent-owned tab in a non-minimized window containing only agent tabs, verifies the same page and native menu, and attempts to restore the original foreground afterward.

It refuses an ambiguous target, unsupported platform, or changed user input. The default remains disabled; no environment variable, config, or reused daemon grants permission. The original operation runs only after a read-only probe confirms access; an operation with an unknown result is never replayed.

The invoking Windows CLI can request foreground eligibility for the verified Chrome parent after matching the CLI, daemon and native host to the same binary build. This grants no authority to the daemon and performs no activation or input. Windows may deny the request. `nativeFocus.foregroundAuthorization` distinguishes `Admitted`, `AlreadyForegroundProcess`, `OsDenied` and legacy `Unavailable`; admission alone proves neither focus nor key delivery. Update and restart mismatched native hosts before a new attempt; never retry an unknown-effect operation blindly.

JSON `nativeFocus` and warnings report input admission and restoration separately. OS input admission does not prove delivery, and restoration may remain unconfirmed. macOS currently provides only a read-only permission probe, without native focus recovery.

```bash
chrome-use --allow-focus-recovery click @e1
```
