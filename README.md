<h1 align="center">chrome-use</h1>

<p align="center"><strong>Give your AI agent a tab in the Chrome profile you already use.</strong></p>

<p align="center">
  <a href="https://github.com/leeguooooo/chrome-use/releases/latest"><img alt="Latest release" src="https://img.shields.io/github/v/release/leeguooooo/chrome-use?sort=semver&amp;color=2563eb"></a>
  <a href="https://github.com/leeguooooo/chrome-use/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/leeguooooo/chrome-use/actions/workflows/ci.yml/badge.svg?branch=main"></a>
  <a href="https://chromewebstore.google.com/detail/chrome-use/knfcmbamhjmaonkfnjhldjedeobeafmk"><img alt="Chrome Web Store" src="https://img.shields.io/badge/Chrome-Web_Store-16803c"></a>
  <a href="LICENSE"><img alt="Apache 2.0" src="https://img.shields.io/badge/license-Apache_2.0-64748b"></a>
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#usage">Try it</a> ·
  <a href="https://chrome-use.leeguoo.com/en/">Docs</a> ·
  <a href="https://github.com/leeguooooo/chrome-use/releases/download/film-why-chrome-use/why-chrome-use-en.mp4">5-minute demo</a> ·
  <a href="README.zh.md">简体中文</a>
</p>

<p align="center">
  <a href="https://chrome-use.leeguoo.com/en/agent-panel.html"><img src="assets/side-panel.webp" width="800" alt="Chrome side panel comparing three pricing plans from the current page"></a>
</p>

Ask Codex or Claude Code to review a private dashboard, compare prices across tabs, or fill out a form and stop before submitting. The extension connects to your local CLI through Chrome's native messaging. Your existing sign-ins work without exporting cookies or opening a debugging port.

## Install

**macOS and Linux**

```sh
curl -fsSL https://raw.githubusercontent.com/leeguooooo/chrome-use/main/install.sh | sh
```

**Windows PowerShell**

```powershell
irm https://raw.githubusercontent.com/leeguooooo/chrome-use/main/install.ps1 | iex
```

Follow the installer prompts to add the [Chrome extension](https://chromewebstore.google.com/detail/chrome-use/knfcmbamhjmaonkfnjhldjedeobeafmk) to the profile you want to use. The installer also sets up the agent skill. If you skipped browser setup, run `chrome-use extension install` once.

[Manual install and Nix](https://chrome-use.leeguoo.com/en/install.html) · [Release downloads](https://github.com/leeguooooo/chrome-use/releases/latest)

## Usage

**Try a public page first.** This opens a tab, lists the controls you can interact with, then closes the session's tab.

```sh
chrome-use open https://example.com
chrome-use snapshot -i
chrome-use done
```

Look for `- link "Learn more" [ref=e1]`. Before `done`, you can use `chrome-use click @e1` to follow that link. Use the ref from your own snapshot and take a new snapshot after navigation.

**Give your agent a task.** Open the [side panel](https://chrome-use.leeguoo.com/en/agent-panel.html) or paste this into a coding agent with shell access.

> Use chrome-use to open my GitHub pull requests. Group them by repository, flag failing checks and link to each PR. Leave the PRs unchanged.

**Get structured data.** This [site adapter](https://chrome-use.leeguoo.com/en/site-adapters.html) returns three Hacker News stories with titles, scores and links.

```sh
chrome-use site hackernews/top --count 3 --json
chrome-use done
```

To print just the titles, append `| jq -r '.data.result.data.posts[].title'` to the first command.

<details>
<summary>Connect an MCP client</summary>

Add this entry to your client's MCP configuration. The client must be able to run `chrome-use` from its PATH.

```json
{
  "mcpServers": {
    "chrome-use": {
      "command": "chrome-use",
      "args": ["mcp"]
    }
  }
}
```

[Client setup and tool selection](https://chrome-use.leeguoo.com/en/mcp.html)

</details>

## Guides

| I want to… | Start here |
| --- | --- |
| Choose a profile or skip groups with `--no-tab-group` | Run `chrome-use browsers` · [Profiles and sessions](guides/chrome.md) |
| Connect an agent or record a workflow | [Agent setup](guides/agents.md) · [Teach by demonstration](https://chrome-use.leeguoo.com/en/teach.html) |
| Read pages, fill forms or capture screenshots | [CLI examples](guides/commands.md) · [Command reference](https://chrome-use.leeguoo.com/en/commands.html) |
| Use Bitwarden, 1Password or experimental KeyTomo | [Login and credentials](guides/login.md) |
| Resolve a relay disconnect or `debugger_url_denied` | Run `chrome-use status` · [Troubleshooting](https://chrome-use.leeguoo.com/en/troubleshooting.html) |

[Managed Chrome permissions](https://chrome-use.leeguoo.com/en/troubleshooting.html) · [Handling HTTP 429](https://chrome-use.leeguoo.com/en/site-adapters.html)

## Permissions and safety

The agent can act as you on sites where you're signed in. Grant access only to trusted agents, review sensitive actions in Chrome and keep the CLI and extension up to date together. Separate tabs in the same profile share sign-ins.

[Permission settings](https://chrome-use.leeguoo.com/en/permissions.html) · [Safety guide](guides/safety.md) · [Report a vulnerability privately](SECURITY.md)

## Contributing

[Issues](https://github.com/leeguooooo/chrome-use/issues) · [New issue](https://github.com/leeguooooo/chrome-use/issues/new/choose) · [Pull requests](https://github.com/leeguooooo/chrome-use/pulls) · [Development and tests](guides/development.md) · [Contributors](https://github.com/leeguooooo/chrome-use/graphs/contributors) · [Changelog](CHANGELOG.md)

[Paid setup](mailto:leeguoooo@gmail.com?subject=chrome-use%20paid%20setup) · [Sponsorship and advertising](mailto:leeguoooo@gmail.com?subject=chrome-use%20sponsorship). Please leave credentials and private account data out of your email.

Originally based on [vercel-labs/agent-browser](https://github.com/vercel-labs/agent-browser). Released under [Apache 2.0](LICENSE).
