# Skill installation and installer checks

If the binary is missing, install it from GitHub Releases:

```bash
curl -fsSL https://raw.githubusercontent.com/leeguooooo/chrome-use/main/install.sh | sh
```

On Windows, in PowerShell:

```powershell
irm https://raw.githubusercontent.com/leeguooooo/chrome-use/main/install.ps1 | iex
```

If the runner cannot discover chrome-use, run `chrome-use skills install`.
It installs and verifies the binary's bundled discovery entry offline.
`chrome-use skills update` refreshes the same entry; restart the runner or
reload its skills afterward. Use `--project` for a local install.

Skill content is bundled into the binary, so upgrading the binary updates it.
`skills update` refreshes the runner's installed discovery stub instead. If
the installed entry contains its own command manual without loading core,
refresh that entry before relying on it. `chrome-use skills get core --full`
includes every reference and template; use it only when you need the whole
collection.

`chrome-use skills install` installs the discovery entry bundled with the CLI.
`skills update` and `skills refresh` do the same. No Node, npx, Git, network
access or administrator privileges are needed for this step. It replaces only
`chrome-use/SKILL.md`, reads it back, and reports each verified path. Any failed
destination makes the command exit nonzero; JSON includes paths and errors.

Global destinations are `~/.agents/skills` (including Codex),
`~/.claude/skills` and `~/.cursor/skills`. `CLAUDE_CONFIG_DIR` replaces the
Claude configuration root. A second copy in `~/.codex/skills` is not created,
because Codex would discover both. Doctor still recognizes legacy Codex copies,
including `CODEX_HOME`. Existing configurations also
receive a copy: `~/.pi/agent`, `~/.codeium/windsurf`,
`${XDG_CONFIG_HOME:-~/.config}/opencode`, `~/.codebuddy`, `~/.trae`,
and `~/.trae-cn`, each under `skills/chrome-use/SKILL.md`.

`--project` writes into the current project's `.agents/skills` and
`.claude/skills`, plus existing `.pi`, `.windsurf`, `.codebuddy` and `.trae`
configuration directories under that project. It does not update global skills.
Other runners can still use `npx skills add leeguooooo/chrome-use -g`.

`chrome-use upgrade` installs the latest release and then refreshes every
installed copy: the Claude Code plugin (`claude plugin update`), a git checkout
(`git pull --ff-only`), and these installer folders. For a copy made by
`npx skills add` elsewhere it prints `npx skills update chrome-use`.
`chrome-use upgrade --check` / `--json` only report, and exit 2 when the check
fails. When another command prints `chrome-use X is available`, tell the user
and offer `chrome-use upgrade`.

Restart the runner or reload its skills after installation. An installed file
proves disk installation, not that an already-running agent has reloaded it.

Both installers treat skill failures as errors unless `AGENT_BROWSER_NO_SKILL`
explicitly skips the step. PowerShell extracts the skill through
`skills get chrome-use --json`, including from older pinned releases; it reads
UTF-8 explicitly so Chinese text survives Windows PowerShell 5.1.
If an agent omits the usual Windows architecture environment variables, the
installer queries the OS instead. CLI JSON error details are preserved.
The shell installer needs a current CLI for dependency-free installation.

The Windows self-check is bounded to 30 seconds. A timeout or doctor failure
is reported as an installation error, even if the binary and skill were saved.
Rerun after repairing the named path or upgrading the CLI. `doctor` reads Chrome's
version without launching it, checks Windows disk space, uses PowerShell API-key
guidance, and omits macOS-only ChooseBrowser checks on other platforms. Missing
optional provider keys are informational; an encryption key is generated on
first auth save. Windows still needs the user to install the Chrome Web Store
extension once. Registration and CLI installation do not verify that connection.

## Contributing from a source checkout

The Git pre-push hook does not sync to ClawHub by default. Ordinary pushes do
not require pnpm or ClawHub. Maintainers may opt in for one push with
`CHROME_USE_CLAWHUB_SYNC=1 git push`; only `1` enables sync, and
`SKIP_CLAWHUB_SYNC=1` takes precedence. A sync failure warns but does not block
the push. Explicit `pnpm run clawhub:sync` publishing is unchanged. These are
Git-hook variables, not installed-CLI settings. Do not enable publishing merely
to contribute a patch.

On Linux with Docker and a cached `node:24-bookworm` image, run
`sh scripts/test-pre-push-sandbox.sh` for isolated hook acceptance tests. It
never downloads an image or dependencies, uses no network or host mounts, and
tests temporary local Git pushes with a fake publisher as an unprivileged user.

### Native host updates

Run chrome-use extension install with USE_NO_AUTOUPDATE=1 or CHROME_USE_NO_UPDATE_CHECK=1 to disable checks and upgrades in the native host started by Chrome. CHROME_USE_AUTO_UPGRADE=0 keeps checks only. Run extension install again without either opt-out to restore defaults. Doctor repairs preserve the saved choice.
