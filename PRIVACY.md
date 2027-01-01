# chrome-use privacy policy

Last updated: 2026-10-13

chrome-use is an open-source command-line tool and skill published by Guo Li
(leeguooooo). It controls the Chrome browser on your own computer.

## What data it handles

- The content of web pages you ask it to open or act on, read from your Chrome,
  including pages you are signed in to.
- Values it types into forms on your instruction. Card numbers, security codes,
  passwords and one-time codes are masked in its output by default.
- Local state it needs while it runs: open tabs, element references, and which
  tabs it created.

## Where data goes

chrome-use has no server of its own. The publisher does not receive, collect,
store or sell your browsing data, page content, cookies or credentials, and the
tool sends no telemetry or analytics.

Besides driving your browser, it makes only these requests:

- **Updates:** `chrome-use upgrade` (and its update check) asks the public
  GitHub API for the latest release and downloads it from GitHub. No personal
  data is sent.
- **Site adapters:** `site update` downloads adapter packs from GitHub, or from
  other sources you add yourself.
- **Test browser:** `chrome-use install` downloads Chrome for Testing from
  Google's public download servers.
- **`read <url>`:** fetches that URL directly over HTTP (without your browser's
  cookies) to extract its text.
- **Cloud browsers (optional):** if you configure Browserbase, Browserless,
  Browser Use or Kernel with your own API key, the browser runs on that service
  and your browsing goes through it, under that provider's privacy policy.

Websites you visit receive your requests as they would from your own browsing,
under their own privacy policies. When you use chrome-use through an AI
assistant, the page content the assistant reads becomes part of that
conversation and is handled under the assistant provider's privacy policy.

## Local agent side panel

On macOS/Linux, the side panel uses your installed Codex, Claude Code, OpenCode
or Pi CLI and its existing authentication/provider configuration. Codex uses
app-server, Claude Code uses stream-json, OpenCode uses ACP, and Pi uses JSONL
RPC. Conversation messages, replies and tool results are stored on this computer
in a Chrome-profile-scoped journal under `~/.chrome-use/agent-panel`. The
extension communicates with the local native host, not a model server directly.
The chosen CLI may send tasks and requested page content to its configured model
service, whose terms and privacy policy apply.

The current-page tag sends the active webpage's title, URL and tab identifier
with the next message unless you remove it with ×. Model menus use CLI catalogs;
a custom model ID overrides the menu choice. Metadata does not prove execution
access. Codex/Claude offer approval prompts or full access; OpenCode follows its
own permission rules and may not ask. Pi's Browser only mode exposes only
chrome_use MCP tools; full access enables the CLI's full tool set. Full access
automatically answers supported permission requests.

Deleting a stopped conversation removes its local panel history and browser
session. It also removes matching Codex rollout or Claude session files, calls
OpenCode session/delete, or removes Pi session files with the conversation
folder. Codex's SQLite cache is not modified. Cleanup failures or unconfirmed
tab closure are reported. The panel does not ask you for an agent API key. Login and credential setup
remain with the chosen CLI; discovery does not return credential values.

## Inspect & Ask

Inspect & Ask is off until you enable it. When you press its shortcut or the
popup button, the extension shows an element picker in that tab. When you
select elements it reads their text, sanitized HTML, styles, component names
and source locations, and takes a screenshot of the visible tab for them. When
you press Send, the native host writes this to
`~/.chrome-use/inspect/ctx/<id>/` (readable only by your user account, removed
after 7 days) and hands a summary to the agent session you chose through ocs on
this computer. That agent's CLI may then send it to its configured model
service. Copy puts the same content on your clipboard instead. Site-to-project
bindings and consents are stored in `~/.chrome-use/inspect/bindings.json`.
To match a page to a project, the native host reads git-tracked
`.chrome-use/inspect.json` files in the repositories of running agent
sessions and asks git about the page's revision there; nothing from these
checks leaves your computer.
After 7 days each delivery record is reduced to a tombstone holding only the
batch id and its outcome (no page content, origin or session), kept
permanently so the same batch is never sent twice. The extension keeps drafts
of your own words (instruction and per-element notes) in Chrome storage and
deletes them 7 days after the last edit; for a batch whose outcome is
unconfirmed it keeps only the batch id and state until you check it.

## What it keeps on your computer

chrome-use does not collect a general browsing history. Task-related page
content can be retained in the local panel journal. Under `~/.chrome-use` it stores:

- profile-scoped panel messages, replies, tool results and conversation workspaces;
- small session bookkeeping files (which tabs a session opened; no page
  content);
- Inspect & Ask bindings, per-request context folders (removed after 7 days)
  and delivery tombstones (batch id and outcome only, kept so an id is never
  sent twice);
- installed site adapters and, if downloaded, Chrome for Testing;
- on macOS, the last copy it read of Chrome's `Local State` (profile names,
  directories and signed-in account emails) and of ChooseBrowser's
  `rules.json`, in `foreign-copies/` (readable only by your user account),
  and which profile directory each connected extension was last found in
  (`relay-profile-dirs.json`), so profiles and rules still resolve while the
  screen is locked and macOS refuses to read the originals;
- logins you choose to save with `auth save`, encrypted (AES-256-GCM) with a key
  kept on your computer;
- browser state you choose to export with `state save`, and screenshots,
  downloads or recordings you ask for, where you ask for them.

For a session started with `--no-tab-group`, the extension keeps the address of
each of its tabs in Chrome storage, to know the tab again when Chrome restores
it. An address is kept until the tab is closed or left to you; that of a tab
still open when Chrome's last window closes is kept until Chrome opens a window
again.

Deleting `~/.chrome-use` removes chrome-use's local state. Agent-managed history
and credentials remain in the CLI's own locations; use the panel's conversation
delete action for the session cleanup described above. Your browser's own data
stays under your control in Chrome.

## Contact

Questions: open an issue at https://github.com/leeguooooo/chrome-use/issues or
email leeguooooo@gmail.com.
