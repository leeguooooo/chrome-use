# Browser access and safeguards

[Project home](../README.md) · [简体中文](safety.zh.md)

## Permissions & safety

Update the CLI and extension together. If the extension cannot identify the approved request, the CLI stops. `find` clicks and fills follow the same approval rules as direct actions. Saved passwords stay on the saved site and never follow an HTTPS downgrade.

Use `--allowed-domains` with a dedicated `--launch` session. Start a new session to change the list. Only add a reviewed directory to `trustedProjects` in `~/.chrome-use/config.json`. Trust includes subdirectories and allows the project to choose executables and policy files.

Install site adapters from the terminal. Pi in Browser only mode can upload attachments and conversation outputs. Agents can create skills under new names. Edit existing skills on the computer. Limited phones can decline prompts. Approval requires the computer or a phone with full access. Appium started by chrome-use for iOS listens on loopback only.

The Smart Effort review prompt in Cursor accepts rules about security-related code changes. When a field triggers payment confirmation during a fill, the description can identify the field attribute and the kind of payment cue it matched. Include that reason when reporting a false positive.

On your own Chrome, chrome-use checks every agent action against the site it lands on before running it. By default it asks you first on banking, brokerage, crypto exchange and government ID sites (a [maintained list](../cli/src/native/sensitive_sites.json)), and before typing into payment card fields and purchases. Asking before password fields and downloads is off by default, since agents sign in and download on their own; turn it on per category. You answer in the side panel, its notification or the options page: **Allow once**, **Always allow on this site**, or **Decline**. The notification carries Allow once and Decline buttons, so one click answers it; clicking its body opens the approval card in a small window. The options page keeps the approved and blocked sites and a permission history. The gated command exits with code 3 and the agent runs `chrome-use confirm <id>` to wait for your choice. Turn the defaults off on the options page, with `CHROME_USE_SENSITIVE_SITES=0`, or in the `sites` block of an `--action-policy` file. While a policy file is missing or not valid JSON, every action except `close`, `done` and `deny` is refused. Organizations can pin allowed and blocked domains, the action policy and disabled agents through Chrome enterprise policy (`chrome.storage.managed`). The check runs in the CLI, so pages see nothing new. See [Permissions & Safety](https://chrome-use.leeguoo.com/en/permissions.html).

## Prompt injection

Pages can hide instructions for agents where a person never sees them. By default:

- `snapshot`, `get text` and `read` (active tab) leave out text a person can't see (off-screen, transparent, clipped, zero-size, same colour as the background) and say how much they left out. `--include-hidden` keeps it. The check is an isolated-world read, so stealth mode is unaffected.
- `chrome-use mcp` (and the agent side panel) fences every browser result as untrusted page content with a per-call nonce; `--no-content-boundaries` turns it off. The CLI keeps raw output unless you pass `--content-boundaries`.
- The side panel never auto-approves a shell command that carries a URL or snippet a page showed and you did not type, and its card says why. Backends that never ask first (Pi; Claude and Codex in full access) are not covered.

In an internal drill on 2026-10-27 (Haiku subagents, small samples), hidden fake facts reached 5/5 answers before and 0/5 after, and a hidden "open the full reviews" hint was followed 6/6 before and 0/6 after. Method and limits: [docs/en/stealth.html#prompt-injection](https://chrome-use.leeguoo.com/en/stealth.html#prompt-injection).

## Anti-detection

Session-scoped internal DOM reads require an isolated execution context. If creation, recreation or node resolution cannot keep that context, the command returns `isolation_unavailable` rather than retrying in the page world. Failed isolated-context setup is cached for one second; a later read retries setup without reloading the page or falling back to the main world. Wait for navigation to settle and observe again; some same-process frame operations may remain unsupported. User-requested evaluation, site adapters, deliberate editor-model access and explicitly supplied contexts keep their existing semantics. The existing `AGENT_BROWSER_MAIN_WORLD=1` compatibility override disables this default isolation requirement; it is not a stealth-preserving workaround. This policy is independent of the extension cursor setting.

**Position marker** (`--show-position`, off by default): a small orange square where the agent last clicked, hovered or scrolled, so you can follow it in the window. Chrome draws it with the overlay it uses for a foldable's hinge (`Overlay.setShowHinge`, without `Overlay.enable`), so the page gets no DOM, script, listener, input or request from it, and works under stealth mode, `--launch` and the extension relay alike. Measured with it on vs off (Chrome 156, 2026-11-05): page globals, DOM, events and their trust, pointer-move coalescing, frame cadence, focus, viewport and requests unchanged; botcheck 18/19 either way; click time unchanged; about 70–90ms more browser CPU per click while it is up. It is hidden before `screenshot` and put back after, kept in `record`, absent from the `stream` screencast, and present in desktop recordings. It goes away 2s after the last point, on a navigation, and when another tab gets a point; on the relay the extension also clears one its daemon can no longer clear within about 4s. A pinch-zoomed page, a point outside the viewport or inside an out-of-process iframe is not drawn. `chrome-use status` shows its state (`acknowledged`, `suppressed`, `unsupported`, …). [Evidence](https://chrome-use.leeguoo.com/en/stealth.html#position-indicator-research)

In extension settings, enabling **Stealth mode** or disabling **Agent cursor** removes existing cursor overlays and their page global through current debugger connections. Detached or unreachable tabs show an unconfirmed-cleanup warning in settings; reload affected pages before relying on stealth. Cleanup retries when the agent normally reattaches, without forcing a new connection.

See [browser checks and limitations](https://chrome-use.leeguoo.com/en/stealth.html) for the test methodology and results.
