# Sessions and tabs in full

<!-- Moved verbatim from skill-data/core/SKILL.md when the entry point was slimmed to an everyday loop (issue #781, G7). -->

## Sessions and tabs

On the extension relay your tabs open in the background of the user's own
window, in your project's tab group (`✦ <project>`: the panel's project
folder, else the git repository, else the working directory), shared by every
session working on that project; each session drives only the tabs it opened.
`status` names the group. `open <url>` switches to your tab already showing
that page instead of opening it twice; `open --new-tab <url>` opens another. `tab list --all` uses a passive connection: even a fresh session
starts no daemon, opens no window or tab, and attaches to no page.

Extension versions with **Mute new task tabs** in settings enable it by
default. Chrome opens task tabs through its normal navigation path. The
extension mutes each new tab as soon as Chrome returns it, including audio
in cross-origin frames. It mutes popups after Chrome reports an agent tab as
the opener and native `tab duplicate` results after Chrome returns the new tab
ID. Personal and adopted tabs keep their audio settings. The user can turn
off the setting to allow audio in future agent tabs and popups.

A new background tab can time out at `Page.enable` before loading its first
page. In the default tab group in the user's window, ab-connect 0.5.110+
can open `about:blank` in that tab so chrome-use can retry setup once.
Dedicated windows (`--window dedicated`) skip this recovery. The extension verifies that it is the same tab the
session created, is inactive and untouched, and has blank current and pending
URLs. If the relay requests an extension update, update ab-connect in the
connected browser profile. If setup still fails, follow the reported cleanup
result before opening another tab.

**End every task that opened tabs with `done`.** Decide yourself which tabs
the user still needs; do not ask them. `done --keep <tab>` (repeat it; bare
`--keep` is the active tab) leaves a page the user asked to see, a result they
will act on, or a logged-in page left for them to finish. Every other tab you
opened closes, including blank task tabs named with `--keep`, and the session
ends. On the relay, use `--json` with `done --keep` to check `kept[]` and
`notes` before claiming the tab left the group or the debugger detached.
With `--launch`, save the pages first and use plain `done` because ending the
session closes the browser.
Both `keep` and `done --keep` try to clear only the automatic mute when handing a tab
back. `keep --release` preserves the tab's current audio settings when
reclaiming it.
Close searches, sources, intermediate steps, errors and duplicates. A session
that ends without `done` has its tabs closed after 30 idle minutes
(`AGENT_BROWSER_GROUP_CLEANUP_MS`; `0` turns this off), except a
tab the user is looking at or switched to. A new task in the same project
takes over the tabs of the project's ended sessions that their records name.
Any other tab already in the group when your daemon starts is listed but not
driven: with no tab of your own, `eval`, `snapshot` and clicks are refused
instead of landing on it. `open <url>` starts your own tab; `tab adopt`
takes that one only when the user asked you to work in it. `tabs cleanup` clears
ended sessions' groups now, when the user asks for that.
After `done` or `close`, `tab list` says the session ended and opens nothing.
Extension 0.5.48 has a separate guarded native-grouping capability for Thermo;
it does not grant chrome-use sessions ownership of the user's tabs.

Use one session name per task and reuse it. After "session unresponsive",
make the one move it names. Do not close, navigate, or reconfigure tabs or
sessions you did not create or adopt. `done` (or `close`) only your own session;
`close --all` would close other agents' sessions, so it refuses; never force it.
`close` reads every tab back and reports `tabsClosed` and `verifiedAbsent: true`;
`close incomplete` means a tab is still open or unconfirmed, and the session is
kept: read the error and retry `close`, do not trust a chained `; close` exit
code. `tab close` on your session's last tab ends the session
(`sessionClosed: true`), so no separate `close` is needed. Only the
`tabsClosed` rows were closed by the command; `tabsAlreadyGone` tabs were gone
before it. A tab you adopted by name is never closed this way.
Your tab need not be in front: a click on a background tab still lands and its
result arrives later, so `wait --text` for it instead of `tab select --activate`.
The user is working in the same Chrome. Never use `--activate`, `--front` or
`bringToFront` unless the user asked to see the tab: each one switches the tab
in front of a window and can bring Chrome over whatever the user is doing.
Never `tab adopt` a tab the user opened unless they asked you to work in it;
your own tabs are the ones in your group, and that is where you work.
A popup or OAuth window your own tab opened is yours, also when it appeared
after the click returned and `tab adopt` or `tab list` picks it up later —
on the relay once Chrome attributes it to this session and the extension
confirms it as an agent popup — so `tab close` and `done` close it like a tab
you opened; unconfirmed popups keep their existing ownership and are not
closed by `done`.
When the user asks which tabs they have open, or to find one of their tabs,
run `tab list --all`: every tab of the connected profile, across windows, by
observation only (nothing is attached or activated, no page is read). Each
row has a `handle`, window, title, url and owner: `this session`,
`session <name>` (another chrome-use session, live or not) or `the user`.
Prefer a narrow query such as
`chrome-use tab list --all --host docs.example --match report --owner user --limit 5`.
`--match` searches literal title or URL text, ignoring case. `--host` includes
subdomains. `--owner self|session|user` selects this session, other sessions
or the user, and is refused when the extension cannot say who owns the tabs.
Every filter applies before clipping and limiting. Repeat a flag for alternatives.
Check for `--host <hostname>` in `chrome-use tab --help` when switching
binaries. Older CLIs may silently drop the filters.
Urls are as Chrome reports them and may carry tokens: quote only what the
user needs. Acting on a tab you do not own needs `--tab <handle> --force`
(any page command, in place and in the background) or
`tab close <handle> --force`. Use `--force` only when the user asked you to
act on that tab, and tell them which tab you touched (the result's
`forcedTab` has its title and url). Never force another session's tab
unless the user asked; the result warns when that session is live. `close`
never closes a forced tab; it stays open for the user.
For which pages leak or grow (heap, DOM nodes, listeners), run
`diag pages --json` (read-only; `--measure`, `--watch <s>`; `--force` only on
the user's request); its schema is in references/diag-pages.md.
Browser commands normally require an open window in the selected Chrome profile. If its
relay is down while Chrome is running and Local State does not list that profile as
active, recovery first waits for the same profile to remain unlisted for 20 seconds. This
gives a recently opened window or relay time to finish starting; active or unknown
metadata cancels the pending window request. Recovery then requests one profile window and
checks again 20 seconds after that request, within the existing 45-second relay wait.
Opening a window does not prove the relay connected. This recovery can briefly bring
Chrome to the foreground on macOS. Focus restoration is best effort; it does not guarantee
returning to another Chrome window. This exception applies only to profile recovery;
ordinary tab actions stay in the background. `status` only reads metadata and never opens
a window. `AGENT_BROWSER_NO_AUTO_RECONNECT` disables automatic recovery. Missing or
malformed metadata does not trigger a window request. An ambiguous process command line
still counts as a running user browser; only a clearly separate automation instance on
another data root is excluded. If recovery still cannot connect, follow the reported
profile or relay error; do not restart Chrome merely because its relay is down.
`profile not open` names the profile that is still unlisted after recovery.
On a connected relay profile with no window, `--open-profile-window` (or
`AGENT_BROWSER_OPEN_PROFILE_WINDOW=1`) lets that command open an unfocused window
in the same profile and continue; JSON `data.profileWindowRecovery` says whether it
was attempted and opened. Unknown window state is still refused.
`profile window unavailable` means the window state could not be verified.
After
`first_tab_cleanup_incomplete`, run `close` in the same session before
opening again.
An empty tab list is not a disconnected browser: read the error before
restarting anything, and do not escape to `open --launch`.
After a reconnect your tab ids and labels still name the same tabs. If the
reply says the tab you were driving is gone and commands are refused, run
`tab list`, pick the tab you mean with `tab select <ref>` (or `tab new`), then
`snapshot -i` again; do not reuse the old refs or the lost tab's id.
`tab select chrome-tab:<id>` works for your own tabs only; another's is
refused with its owner (use `--tab <handle> --force` only on the user's ask).

Over the relay `close` ends the session and prints `Session ended`, never
`Browser closed` (that is only for a browser chrome-use launched). Tabs you
adopted are not closed: they are listed in `adoptedTabsLeftOpen` and named on
a `Not closed: adopted tab …` line. Close one only if the user asked:
`tab close <targetId> --force`.

When chrome-use got in your way (a failure you worked around, a misleading
error, a missing feature), offer the user `chrome-use report --note "<goal>"`
at the end of the task. File it (`--submit --yes`) only once they agree,
unless `report.auto` is set.

Relay recovery preserves session tabs during extension restarts. When Chrome replaces a discarded tab, the original ref follows the verified replacement. Unloaded tabs get a fresh discard check without activating them.
The ref follows once the extension has followed the replacement, which a command on that tab does; this holds after `session name` too. It keeps following when Chrome unloads the tab again, and the page events a command waits for, such as the load `open` waits for, reach the session from the replacement. `tab list --all` lists a followed replacement under your ref. `close` and `tab close` follow a replaced tab before closing it (the extension reloads a discarded tab in the background first); one they cannot follow is reported `unverified` with `close incomplete`, unless the extension reports its tab gone.

From CLI 1.5.313 and extension 0.5.115, a tab listing can show a verified replacement target under the existing ref before the first command, without waking the tab.
