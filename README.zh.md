<h1 align="center">chrome-use</h1>

<p align="center"><strong>在你已登录的 Chrome 里，给 AI 助手一个标签页。</strong></p>

<p align="center">
  <a href="https://github.com/leeguooooo/chrome-use/releases/latest"><img alt="最新版本" src="https://img.shields.io/github/v/release/leeguooooo/chrome-use?sort=semver&amp;color=2563eb"></a>
  <a href="https://github.com/leeguooooo/chrome-use/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/leeguooooo/chrome-use/actions/workflows/ci.yml/badge.svg?branch=main"></a>
  <a href="https://chromewebstore.google.com/detail/chrome-use/knfcmbamhjmaonkfnjhldjedeobeafmk"><img alt="Chrome 应用商店" src="https://img.shields.io/badge/Chrome-Web_Store-16803c"></a>
  <a href="LICENSE"><img alt="Apache 2.0" src="https://img.shields.io/badge/license-Apache_2.0-64748b"></a>
</p>

<p align="center">
  <a href="#安装">安装</a> ·
  <a href="#上手">上手</a> ·
  <a href="https://chrome-use.leeguoo.com/">文档</a> ·
  <a href="https://github.com/leeguooooo/chrome-use/releases/download/film-why-chrome-use/why-chrome-use-zh.mp4">5 分钟演示</a> ·
  <a href="README.md">English</a>
</p>

<p align="center">
  <a href="https://chrome-use.leeguoo.com/agent-panel.html"><img src="assets/side-panel.webp" width="800" alt="Chrome 侧栏把当前页面的三种套餐整理成价格对比表"></a>
</p>

你可以让 Codex 或 Claude Code 查看需要登录的后台、对比多个标签页的报价，或填好表单等你确认。扩展通过 Chrome 原生消息连接本机命令行，沿用当前账号的登录状态，无需导出 Cookie 或开放调试端口。

## 安装

**macOS 和 Linux**

```sh
curl -fsSL https://raw.githubusercontent.com/leeguooooo/chrome-use/main/install.sh | sh
```

**Windows PowerShell**

```powershell
irm https://raw.githubusercontent.com/leeguooooo/chrome-use/main/install.ps1 | iex
```

按提示在你要使用的 Chrome 个人资料里安装[扩展](https://chromewebstore.google.com/detail/chrome-use/knfcmbamhjmaonkfnjhldjedeobeafmk)。安装脚本会一并装好助手技能。如果跳过了浏览器设置，运行一次 `chrome-use extension install` 即可。

[手动安装和 Nix](https://chrome-use.leeguoo.com/install.html) · [下载发行包](https://github.com/leeguooooo/chrome-use/releases/latest)

## 上手

**先试一个公开页面。** 下面三条命令会打开示例页，列出可操作的控件，再关闭本次会话打开的标签页。

```sh
chrome-use open https://example.com
chrome-use snapshot -i
chrome-use done
```

第二条命令会列出类似 `- link "Learn more" [ref=e1]` 的链接。想点进去看看，可以在 `done` 前运行 `chrome-use click @e1`。编号以你的快照为准，跳转后重新获取快照。

**让助手做一件事。** 打开 [Chrome 侧栏](https://chrome-use.leeguoo.com/agent-panel.html)，或者把下面这句话发给能运行命令的编程助手。

> 用 chrome-use 打开我在 GitHub 上提交的 PR，按仓库分组，标出检查失败的项，附上每个 PR 的链接。只查看，不改动。

**拿到结构化数据。** 用[站点适配器](https://chrome-use.leeguoo.com/site-adapters.html)读取 Hacker News 排名前三的帖子，返回的 JSON 里有标题、分数和链接。

```sh
chrome-use site hackernews/top --count 3 --json
chrome-use done
```

用 `jq` 提取标题时，在第一条命令后加上 `| jq -r '.data.result.data.posts[].title'`。

<details>
<summary>接入 MCP 客户端</summary>

把下面的配置合并到客户端的 MCP 设置中，确保客户端能从 PATH 找到 `chrome-use`。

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

[客户端设置与工具选择](https://chrome-use.leeguoo.com/mcp.html)

</details>

## 使用指南

| 要做什么 | 从这里开始 |
| --- | --- |
| 切换账号或用 `--no-tab-group` 取消编组 | 运行 `chrome-use browsers` · [多账号与会话](guides/chrome.zh.md) |
| 接入助手或录制流程 | [助手配置](guides/agents.zh.md) · [示范录制与重放](https://chrome-use.leeguoo.com/teach.html) |
| 读页面、填表、截图 | [命令行示例](guides/commands.zh.md) · [命令手册](https://chrome-use.leeguoo.com/commands.html) |
| 用 Bitwarden、1Password 或实验版 KeyTomo 登录 | [登录与凭据](guides/login.zh.md) |
| 排查中继断线或 `debugger_url_denied` | 运行 `chrome-use status` · [故障排查](https://chrome-use.leeguoo.com/troubleshooting.html) |

[企业 Chrome 权限排查](https://chrome-use.leeguoo.com/troubleshooting.html) · [HTTP 429 限流处理](https://chrome-use.leeguoo.com/site-adapters.html)

## 权限与安全

同一份 Chrome 个人资料下的标签页共享登录状态。助手能以你的身份操作网站，只给可信的助手授权，并在 Chrome 里核对敏感操作。升级时请同时更新命令行和扩展。

[权限设置](https://chrome-use.leeguoo.com/permissions.html) · [安全指南](guides/safety.zh.md) · [私下报告漏洞](SECURITY.md)

## 参与项目

[问题列表](https://github.com/leeguooooo/chrome-use/issues) · [提交问题](https://github.com/leeguooooo/chrome-use/issues/new/choose) · [查看 PR](https://github.com/leeguooooo/chrome-use/pulls) · [开发与测试](guides/development.zh.md) · [贡献者](https://github.com/leeguooooo/chrome-use/graphs/contributors) · [更新日志](CHANGELOG.md)

[付费接入](mailto:leeguoooo@gmail.com?subject=chrome-use%20paid%20setup)、[赞助与广告合作](mailto:leeguoooo@gmail.com?subject=chrome-use%20sponsorship)请邮件联系维护者。请勿附上凭据或账号隐私信息。

项目最初基于 [vercel-labs/agent-browser](https://github.com/vercel-labs/agent-browser)，采用 [Apache 2.0](LICENSE) 许可。
