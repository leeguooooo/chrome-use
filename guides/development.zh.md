# 开发与测试

[返回首页](../README.zh.md) · [English](development.md)

提交 PR 前请阅读 [AGENTS.md](../AGENTS.md)。

## 远程构建与测试

先用 `git config --local chromeuse.remoteHost <SSH 别名>` 配置构建机。
`pnpm build:190`、`pnpm test:190` 在远端运行 Cargo；`pnpm build:native` 也走远程构建，再取回校验过 SHA-256 的二进制。连接失败时不会回退到本机编译。

脚本打包 Git 列出的当前工作文件，包含未提交修改。新源文件先用 `git add -N <路径>` 纳入清单。`cli/target/remote-build-receipts/` 保存输入哈希、远端工具链、命令、退出状态和产物校验值，详见[远程构建说明](../scripts/REMOTE-BUILD.md)。

## 参与开发

中英文 README 保持简短并同步更新。高级参数、排障步骤和版本差异放在相应指南中，首页只留入口。

`AGENTS.md` 是这个仓库的约定：文档放在哪、怎么构建和测试，以及两条用教训换来的
规矩：绝不发出假成功、怎么诚实地做性能测量。进行中的工作在
[issues](https://github.com/leeguooooo/chrome-use/issues) 里追踪。

Git pre-push hook 默认不会同步到 ClawHub，普通推送不需要 pnpm 或 ClawHub。
维护者可用 `CHROME_USE_CLAWHUB_SYNC=1 git push` 为单次推送启用同步；只有值 `1`
才会启用，`SKIP_CLAWHUB_SYNC=1` 始终优先跳过。同步失败只发出警告，不阻止 Git
推送。手动执行 `pnpm run clawhub:sync` 的行为不变。这些变量仅控制源码仓库的
hook，不影响已安装的 CLI。

在 Linux 上安装了 Docker 且本地已有 `node:24-bookworm` 镜像时，可运行
`sh scripts/test-pre-push-sandbox.sh` 测试 hook。脚本不会拉取镜像或安装依赖，
只将 hook 和测试文件复制到无网络、无宿主目录挂载、非特权用户运行的容器中，
使用只读根文件系统、临时存储和资源限制。测试先检查隔离条件，再使用模拟发布器
验证临时本地仓库之间的实际推送。

## 文档里还有

- [站点适配器](https://chrome-use.leeguoo.com/site-adapters.html)：把一个网站变成「结构化数据 CLI」（`chrome-use site`）
- [自动化测试](https://chrome-use.leeguoo.com/testing.html)：用 `chrome-use test` 跑可重跑的 YAML 套件
- [无障碍审计](https://chrome-use.leeguoo.com/commands.html)：`chrome-use a11y` 运行 axe-core
- [更省字节地读页面](https://chrome-use.leeguoo.com/reading.html)：`snapshot -i --diff`、`--max-bytes`、`--from`
- [读之前的等待](https://chrome-use.leeguoo.com/waiting.html)：settle 检测、`--settle-ms`、`--with-screenshot`；到上限仍未稳定时会点名还在进行的请求（`settle.pendingRequests`）
- [在字段内部编辑，以及带格式粘贴](https://chrome-use.leeguoo.com/interacting.html)：`select-text`、`paste --format html`
- [点击之外的动作](https://chrome-use.leeguoo.com/interacting.html)：`actions`、`do expand|showMenu|increment`
- [查找元素与稳定 ref](https://chrome-use.leeguoo.com/finding.html)：`find`、XPath、shadow DOM ref
- [下载](https://chrome-use.leeguoo.com/interacting.html)：`download`、`download-url`、`downloads`
- [本地 HTTP API](https://chrome-use.leeguoo.com/http-api.html)：每个会话 stream 端口上的版本化 `/api/v1` 接口
- [网络拦截](https://chrome-use.leeguoo.com/network.html)：`network route` 伪造、改写或拦截
- [类人输入（humanize）](https://chrome-use.leeguoo.com/stealth.html)：`--humanize off|fast|human`，自适应反爬升档
- [静默操作](https://chrome-use.leeguoo.com/real-chrome.html)：后台标签，绝不抢你的前台标签
- [调参](https://chrome-use.leeguoo.com/commands.html)：`AGENT_BROWSER_*` 环境变量
- [独立模式（`--launch`）](https://chrome-use.leeguoo.com/real-chrome.html)：全新隔离浏览器，`--profile auto` 保留登录
- [标签、对话框与会话](https://chrome-use.leeguoo.com/commands.html)：`tab duplicate|select|adopt|inspect`、`dialog`、`dialog cert`、`session handoff`
- [MCP server](https://chrome-use.leeguoo.com/mcp.html)：`chrome-use mcp`、`--tools all`
- [排障](https://chrome-use.leeguoo.com/troubleshooting.html)

[相关工具](https://chrome-use.leeguoo.com/family.html) · [项目沿革](https://chrome-use.leeguoo.com/lineage.html)
