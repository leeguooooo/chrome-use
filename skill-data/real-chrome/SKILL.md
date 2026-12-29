---
name: real-chrome
description: Drive the user's real, already-open logged-in Chrome via the chrome-use extension + native messaging relay (no debug port). Use for connecting to the user's live Chrome, multi-profile selection (browsers/--browser), relay-drop recovery, OAuth/SSO cross-process handoff, strict multi-agent tab-group isolation, adopting an existing tab, anti-detection ranking, silent background operation, --humanize behavioural stealth, and Cloudflare cf-status. Load when the task needs the user's real session rather than a launched browser.
allowed-tools: Bash(chrome-use:*), Bash(npx chrome-use:*)
---

# chrome-use — Real Chrome (Extension)

Drive the user's *live*, already-open, logged-in Chrome window through the extension-connect relay instead of a freshly launched browser.

## Driving the user's real, already-open Chrome (extension)

When the task needs the user's *live* logged-in window (their real session, the
window they're looking at — not a fresh browser), use the extension connect flow.
One-time setup:
1. `chrome-use extension install` — registers the native-messaging host.
2. Install the **chrome-use** extension. Easiest (and restart-stable):
   the **Chrome Web Store**, one-click *Add to Chrome*:
   <https://chromewebstore.google.com/detail/chrome-use/knfcmbamhjmaonkfnjhldjedeobeafmk>
   (Dev fallback: `chrome://extensions` → Developer mode → *Load unpacked* →
   `extensions/ab-connect`. Load-unpacked can be disabled on Chrome restart, so
   prefer the Store build for unattended setups.)

> **macOS: the "silent, all profiles" policy makes Chrome managed.** Approving
> the configuration profile `extension install` offers puts Chrome in "managed by
> your organization" mode — which locks the "Use secure DNS" (DoH) setting (#187)
> and strips the extension's manual update/remove buttons (#186). Use
> `chrome-use extension install --no-profile` to never write it, or
> `profiles remove -identifier com.leeguoo.chrome-use.connect` to undo it (Chrome
> then uninstalls the policy-installed extension — re-add it from the Store).

## Site rules and profile selection

On macOS, `open` / `goto` / `navigate` / `tab new <url>` consult existing ChooseBrowser site rules when no explicit connection or browser is selected. `--browser <id|email>` takes precedence; `--no-choosebrowser` skips rule lookup. Reads are local and do not modify the rules.

To write one back, add `--remember` alongside an explicit `--browser`: after the navigation succeeds it asks ChooseBrowser to route that domain to that profile from now on. It is a request, not a save — ChooseBrowser shows its own dialog and reports no result back, so never tell the user a rule was saved. If `--remember` cannot produce a valid request it refuses before navigating and says why. It needs ChooseBrowser ≥ 0.2.1 (the version that registers the `choosebrowser://` scheme; `chrome-use doctor` reports what is installed); on an older one nothing handles the url and chrome-use says so — no rule is proposed.

A matching rule is binding; chrome-use never substitutes another profile for the one it names. `open` / `goto` / `navigate` / `tab new <url>` fail with the fix when:

- the rule's profile is not connected — the error names the rule and `chrome-use connect --browser <profile>`. That can open a window in the user's Chrome, so **ask the user first**.
- the session is already bound to a different profile — sessions never switch profiles. Use a new `--session <name>` (it picks the rule's profile), or pass `--no-choosebrowser` if the user wants the site in the bound profile anyway.

An explicit `--browser` or a config route still wins over the rule. A rule whose profile no longer exists on this machine is ignored with a warning (`warning` in `--json`); tell the user the rule is stale rather than assuming the account is right. A rule whose key fits several profiles is refused. The check applies to `batch` steps (a batch needing two profiles is refused before anything runs), MCP tool calls and script steps too. `chrome-use doctor` lists each rule and whether its profile is connected. `click` and `snapshot` do not consult routing rules.

Once installed, plain `chrome-use open <url>` auto-connects through the
extension relay — `auto_connect_cdp` **prefers the live relay over a raw
`--remote-debugging-port`**, so Chrome 136+'s "Allow remote debugging?" consent
popup never fires. `chrome-use extension connect` is the explicit form of the
same path. Zero-confirmation, zero-token. Use `--launch` instead when a fresh,
isolated browser is fine.

> **Many Chrome profiles? See which one — and pick it.** The relay binds to
> whichever profile's extension worker is talking to the native host. If a site
> comes back logged out, confirm it's the right profile before assuming the login
> is gone:
> - `chrome-use browsers` — lists profiles found on disk and connected relays.
>   Check the connected and default columns for the profile you intend to use.
> - `chrome-use --browser <id|email> <cmd>` — pins THIS session to that profile.
>   It's **sticky per session** (the session's daemon binds on first connect), and
>   each session can pick a different profile, so concurrent agents don't fight.
> - `chrome-use extension status` / `doctor` also report the current driving profile.
>
> A logged-out result on the *wrong* profile is not a missing login — run
> `browsers`, then re-run with `--browser <the right one>`.
>
> **Many ACCOUNTS on one site? Verify identity, don't assume it.** Profile
> selection picks the browser; `whoami`/`--as` pick the *account* (backed by the
> [cookie-use](https://github.com/leeguooooo/cookie-use) vault, hash-compare only —
> no stored cookie values are read):
> - `chrome-use whoami [site]` — which vault account each site's live session is.
> - `chrome-use --as <site/acct> <cmd>` — verifies BEFORE acting; on mismatch
>   auto-applies that account's stored session and re-verifies. `--as-strict`
>   fails (exit 1) instead of switching. Re-verified on every invocation —
>   sessions drift (logouts, other agents, account choosers).

`--launch` opens an **isolated, empty test profile** — no cookies, no login, no
extensions (so the extension-relay path is off). Its window is labelled
`chrome-use (<session>)` in Chrome's profile menu so a human watching the
desktop knows which session owns it. If a launched session needs more:

- **Real cookies / login / extensions** → drop `--launch`, use `--profile auto`
  (reuses the user's real Chrome profile), or set `AGENT_BROWSER_PROFILE=auto`
  once so every call does it by default.
- **A specific unpacked extension in the test profile** →
  `--launch --args "--load-extension=<dir>"`.

**If you DO hit the "Allow remote debugging?" dialog**, don't keep retrying (every
attempt re-pops it). One of two things is true:

1. **You're on a stale build.** The relay-preference that avoids this dialog has
   shipped for many releases — if you still hit it, your `chrome-use` is old.
   Upgrade and retry:
   ```bash
   curl -fsSL https://raw.githubusercontent.com/leeguooooo/chrome-use/main/install.sh | sh
   ```
   If `which -a chrome-use` shows more than one install, an old **npm/pnpm**
   copy (the npm registry lags behind — GitHub Releases are the source of truth)
   may be shadowing the upgraded one; remove the stale copy
   (`npm rm -g chrome-use` / `pnpm rm -g chrome-use`) so the `install.sh` build
   wins. A tool that bundles its *own* pinned copy needs that copy upgraded too.
2. **The extension relay is offline.** Check the selected profile as follows.

**Diagnose an offline relay.** Run `chrome-use status` for the Chrome process,
native host registration and live relay. Run `chrome-use browsers` to find
the target profile. A listed profile exists on disk or has a connected relay;
a missing selector is a separate error. A window request from
`chrome-use connect --browser <profile>` can bring up the user's Chrome.
The command waits up to 120 seconds by default for the selected relay to answer.
If its port already accepts connections, it waits without opening another window.
`browsers` reports the listener; `status` checks for an extension reply.

1. **Chrome stopped.** Open Chrome in the target profile. If the process state
   is unknown, check whether Chrome is open.
2. **Host registration or pairing needs repair.** Check the extension popup
   in that profile. If it says **Not paired**, or the host registration is
   missing or unhealthy, run `chrome-use extension install --all-profiles`.
   Fully quit Chrome, reopen that profile, then check `chrome-use browsers`.
3. **Paired, still offline.** Open the popup to wake the extension, or reload
   it at `chrome://extensions`. Verify that the profile is connected before
   resuming the session. An offline relay alone cannot identify a sleeping
   worker. Check the page before repeating an action whose outcome is unknown.

4. **Automatic recovery.**
   Browser commands normally require an open window in the selected Chrome profile. If its
   relay is down while Chrome is running and Local State does not list that profile as
   active, recovery first waits for the same profile to remain unlisted for 20 seconds.
   This gives a recently opened window or relay time to finish starting; active or unknown
   metadata cancels the pending window request. Recovery then requests one profile window
   and checks again 20 seconds after that request, within the existing 45-second relay
   wait. Opening a window does not prove the relay connected. This recovery can briefly
   bring Chrome to the foreground on macOS. Focus restoration is best effort; it does not
   guarantee returning to another Chrome window. This exception applies only to profile
   recovery; ordinary tab actions stay in the background. `status` only reads metadata and
   never opens a window. `AGENT_BROWSER_NO_AUTO_RECONNECT` disables automatic recovery.
   Missing or malformed metadata does not trigger a window request. An ambiguous process
   command line still counts as a running user browser; only a clearly separate automation
   instance on another data root is excluded. If recovery still cannot connect, follow the
   reported profile or relay error; do not restart Chrome merely because its relay is
   down.

**Never** tell the user to quit/restart Chrome with `--remote-debugging-port`
to recover a dropped relay — that throws away their tabs and defeats the
extension path.

`chrome-use reconnect` is a friendly alias for `extension connect` — re-binds
the session to the running Chrome without any reinstall.

> Concurrent multi-agent use is supported — each `--session`
> drives only its own tabs (sessions of one project share its tab group) (see *Strict multi-agent
> isolation* below). Give each agent a distinct `--session` and let them run in
> parallel; you don't need to run them one at a time.

**Can't restore the browser at all?** Don't stall waiting for a screenshot —
   **fall back to non-visual verification**: `get text` / `eval` / read the
   deployed page over `curl`/`WebFetch`. Confirming a change via the DOM/HTML or
   the live URL is a *correct* result, not a failure. Reserve screenshots for a
   genuine visual check you report to the user.

> **OAuth/SSO popups and redirects work.** A login handoff
> (GitHub/Google OAuth, SSO) navigates the tab *across processes*. The relay
> **auto-reattaches the opener across that cross-process nav** and retries a
> read briefly while the new process settles, so reads
> (`snapshot`/`screenshot`/`eval`/`get`) keep working through the handoff and
> "Sign in with Google" / OAuth-popup logins complete end-to-end. (The
> cross-origin Google GSI iframe — the "Continue as <user>" button — is pierced
> only on Chrome 125+; on older Chrome that one button may stay unreachable.)

Each `--session` that connects gets its **own colored Chrome tab group** (named
after the session) and drives only its own tabs — multiple agents share the one
real browser without cross-talk, and the user's own tabs are never grouped. CDP
drives the page without moving the user's mouse/keyboard, so it doesn't fight
them for control.

> **Per-agent isolation is automatic.** The session *name* is the isolation key:
> it maps to a dedicated tab group **and a dedicated daemon** (the port is derived
> from the name). With no `--session` / `AGENT_BROWSER_SESSION`, the name is
> derived per agent — **the derivation rules live in the core skill** (`chrome-use
> skills get core/connection`, "Per-agent isolation"), so there is one description of them
> rather than two that drift apart. What matters here: when each agent has a
> per-agent id in its environment (the usual case under an agent harness), **two
> agents in the same repo get different tab groups** and do not stomp each
> other's active tab, and the name is stable across one agent's commands. That
> prerequisite is real: with neither a per-agent nor a per-terminal id — two
> plain shells, or two agents sharing one terminal tab — the derivation falls
> back to the shared `default` session and they *do* share a tab group. When
> separation has to be guaranteed rather than derived, pass `--session <name>` /
> `AGENT_BROWSER_SESSION` explicitly; setting them to the **same** value across
> agents makes them deliberately *share* one tab group.

**Strict multi-agent isolation.** A session over the relay drives **only the tabs
it created or explicitly adopted**. A pop-up that **your own action
opened** — e.g. the OAuth account-chooser window from a "Sign in with Google"
click — is followed and drivable as part of your session (switch to it and drive
the chooser). But it does **not** adopt the user's existing tabs, other agents'
tabs, or *unrelated* pop-ups (a login window the user opened on their own is
theirs), so several agents (and other tools opening tabs) can work in the same
real Chrome concurrently without ever dropping or stealing each other's tabs —
another agent's tab churn can't make your bound tab vanish or drift your commands
onto the wrong page. `tab list` may surface other tabs for recovery, but marks
them `foreign`; they cannot be selected or closed. Use `adopt` as the explicit
opt-in before driving one. Adopted tabs remain user-owned and cannot be closed by
the session. Created ownership persists across daemon restarts for the same named
session and connected browser endpoint, so interrupted cleanup can resume safely.

> **No debugger banner on the user's pages.** The extension attaches Chrome's
> debugger **only to tabs the agent owns** (ones it created, or that you `adopt`),
> never to the user's own tabs — so Chrome's "chrome-use started debugging this
> browser" bar never covers a page they're working in (it only appears on attached
> tabs, and the agent's are background tabs). `adopt <url>` attaches that one tab
> on demand (the bar then shows on *that* tab — it's the one you asked to drive).
> No Chrome restart, fully seamless. Since extension 0.5.19 the bar also goes
> away by itself: after 30 s without agent activity on a tab the extension
> releases the debugger from it, the tab stays known to the relay, and the next
> command re-attaches transparently (enabled domains are replayed). The delay is
> configurable on the extension options page ("Release idle tabs after", 0 =
> never). Clicking Cancel on the bar is honoured until the agent's next command.
> Trade-off: passive captures (network/console logging) miss events during a
> released interval.

> **Need to read a tab the user already has open?** Use `chrome-use adopt
> <url-substring|targetId>` — it finds that pre-existing tab (the user's own, or
> another session's) across groups and drives it **without opening a new tab**.
> e.g. `adopt "claude.ai/design"` then `snapshot`/`eval`/`get text` on it.
> On a miss, the error gives only the eligible tab count when available.
> The session has no current tab. Check the selected profile and retry with
> a distinctive part of the current URL or an attached tab's targetId.
> If the task calls for listing tabs, `tab list --all` gives a `chrome-tab:<id>`
> handle that also works for an unattached tab.

**Anti-detection ranking: this real logged-in Chrome (extension
connect) > a headed launched browser > headless (forbidden).** A genuine human
browser has no headless/automation tells at all, so prefer it for anything
anti-bot-sensitive.

**Silent by default.** When driving the user's real Chrome the agent works
entirely in the background — new tabs open un-focused and the agent never
force-fronts a tab. Focus is emulated, so the page keeps rendering and keeps
running timers instead of being throttled. You don't need to do anything; just
don't expect the user's view to follow you.
Profile-recovery exception: reopening a profile window can briefly foreground
Chrome; focus restoration is best effort and does not preserve another Chrome
window. This does not change ordinary tab actions.

**But a background tab really is hidden.** `document.visibilityState` stays
`'hidden'` — focus emulation does not change it, and no CDP override does
either (issue #215). Almost nothing cares. The exception is a page that
deliberately gates its UI on visibility (a device lease that must not be kept
alive by a background tab, a video player, a game that pauses): it renders its
background branch, so `snapshot` can come back empty and the controls you
expect may be missing or unavailable. `snapshot` now says so when the tree is near-empty and the
tab is hidden. When you hit that, surface the tab on purpose with
`chrome-use bringToFront` and read it again — that is also the only thing that
makes the user's view follow you, so use it deliberately, not by habit.

**Keeping agent tabs hidden.** Focus emulation can make a page act as if
someone were reading it: in our tests (Chrome 158, Linux) a background agent
tab reported `visibilityState` `visible` and `document.hasFocus()` true, and a
chat app may mark the open conversation read. When the user wants agent tabs
left in their real background state, they set `AGENT_BROWSER_KEEP_HIDDEN=1` in
the daemon's environment (`chrome-use daemon restart` after a change). Pages
then stay `hidden` and unfocused; commands still work: a frame is drawn
without showing the page when a command needs one, typing on a page without
input focus inserts the text, and `scroll` uses `scrollBy` unless `--at` or
`--frame` asks for the wheel. Clicks and typing give the page input focus.

**Human-like input for behavioural anti-bot.** Beyond fingerprint stealth,
`--humanize off|fast|human` (or `AGENT_BROWSER_HUMANIZE`) makes clicks follow a
curved, decelerating path with in-element landing jitter, typing use variable
cadence, and scroll/drag ease. Default `off`; a per-navigation detector
auto-escalates pages guarded by Akamai/PerimeterX/DataDome to `human`. Leave it
on auto; force `human` only when you already know the target scores behaviour.

**Cloudflare clearance — solve once, reuse.** Passing a Cloudflare challenge
mints a `cf_clearance` cookie (HttpOnly — invisible to `eval`/`document.cookie`;
read it via `chrome-use cookies`). It's bound to your **IP + User-Agent**: reuse
the same exit IP and UA and you skip the challenge until it expires. Driving the
user's real Chrome (relay) persists it natively; for isolated sessions,
`--session-name <name>` save/restores it. Before spending effort solving, run
`chrome-use cf-status` (aliases `cf`, `clearance`): it reports whether the page
is *currently* a Cloudflare challenge and whether a still-valid `cf_clearance`
exists, with a recommendation — `proceed` (already cleared, don't re-solve),
`solve` (challenge up, no clearance), or `reissue` (clearance present but page
still blocks → IP/UA drifted, re-solve). Use it as a preflight to avoid
re-solving what you already cleared.
