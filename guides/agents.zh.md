# 助手与工作流

[返回首页](../README.zh.md) · [English](agents.md)

[安装 AI agent skill](#安装-ai-agent-skill) · [从 MCP 客户端使用（Claude Desktop 等）](#从-mcp-客户端使用claude-desktop-等) · [本机 agent 侧栏](#本机-agent-侧栏) · [点选改代码（Inspect & Ask）](#点选改代码inspect--ask) · [示范录制：做一遍，之后不用模型就能重放](#示范录制做一遍之后不用模型就能重放) · [Agent 循环（实验性）](#agent-循环实验性) · [下一步要等别人回复时](#下一步要等别人回复时)

## 安装 AI agent skill

使用新版 CLI 时，安装脚本直接安装并校验内置的发现入口，不需要 Node、npx、Git 或额外下载。手动安装或刷新：

```bash
chrome-use skills install
chrome-use skills install --project
```

全局安装覆盖 `~/.agents/skills`、Claude Code、Codex 和 Cursor，以及检测到配置目录的 Pi、OpenCode、Windsurf、CodeBuddy 和 Trae；遵循 `CLAUDE_CONFIG_DIR`、`XDG_CONFIG_HOME`。项目安装写入 `.agents/skills`、`.claude/skills`，以及已有的 `.pi`、`.windsurf`、`.codebuddy`、`.trae` 配置目录。安装后重启 agent 或重新加载技能。任一目录写入失败都会报错，即使其他目录已成功。详见[安装说明](https://chrome-use.leeguoo.com/install.html)。

**Claude Code，插件市场（推荐）：** 全局安装 skill（所有项目可见）、自动更新，并列出 [`*-use` 家族](https://github.com/leeguooooo/plugins)的其他成员：

```
/plugin marketplace add leeguooooo/plugins
/plugin install chrome-use@leeguooooo-plugins
```

**更多 runner：** 内置目录映射之外的 runner 仍可通过 [skills.sh](https://skills.sh) 安装；这条可选路径需要 Node 及其自身依赖：

```bash
npx skills add leeguooooo/chrome-use -g
```

> 上面的一行安装命令已安装内置技能，可用 `AGENT_BROWSER_NO_SKILL=1` 跳过。PowerShell 安装脚本也能从固定的旧版 CLI 提取技能，绕过旧版的 npx 安装逻辑。安装错误会中止完成提示；脚本完成不代表 Chrome 扩展已经连通。

> **Codex 用户注意：** Codex 自带浏览器插件，遇到浏览器任务会优先选它。在一台装了很多 skill 的机器上实测，Codex 还会把每个 skill 的描述截到只剩几个字符（甚至没有），所以 skill 描述赢不了路由，在 prompt 里点名 `chrome-use` 也不够。有效的做法是在项目的 `AGENTS.md` 里加一行：
>
> ```
> Use the `chrome-use` CLI from the shell for every browser task; start with `chrome-use skills get core`. Do not use the built-in Chrome plugin for browser work here.
> ```

执行 chrome-use extension install 时设置 USE_NO_AUTOUPDATE=1 或 CHROME_USE_NO_UPDATE_CHECK=1，Chrome 启动的原生宿主也会关闭检查和自动升级。只设置 CHROME_USE_AUTO_UPGRADE=0 则保留检查。清除这些变量后重新安装可恢复默认，doctor 修复会保留设置。

升级二进制**不会**更新已经拷到 runner 里的 SKILL.md；那份副本在二进制之外。`chrome-use upgrade` 两样都管：先装最新的 GitHub Release，再逐个刷新找到的 skill 副本（Claude Code 插件、git checkout、安装脚本写入的目录；`npx skills add` 拷的副本会提示运行 `npx skills update chrome-use`）。`chrome-use upgrade --check`（或 `--json`）什么都不改，只报告当前版本、最新版本和 skill 装在哪；退出码 2 表示检查失败。其他命令，以及 Chrome 每次启动本机连接时，每天最多在后台检查一次；有新版本就在后台原地安装（下次运行生效），并刷新 skill 副本。设 `CHROME_USE_AUTO_UPGRADE=0` 可关掉自动安装，改为每次在 stderr 打一行提示；设 `CHROME_USE_NO_UPDATE_CHECK=1` 或全家通用的 `USE_NO_UPDATE_CHECK=1` 连检查一起关掉。装在没有写权限的位置（包管理器的路径）时不会替换，只提示要运行的命令。扩展的弹窗和侧边栏也会显示 CLI 是否过旧，带"更新 CLI"按钮，扩展自己有更新待装时同样会提示。只刷新 skill 用 `chrome-use skills update`（`refresh` / `install` 是同一个命令；加 `--project` 装到 `./` 而不是全局）。

## 从 MCP 客户端使用（Claude Desktop 等）

对于**支持 MCP 但不能执行任意 shell 命令**的宿主（Claude Desktop、ChatGPT connectors、n8n/Dify），把 chrome-use 作为 MCP stdio server 写进 Claude Desktop 的 `claude_desktop_config.json`：

```json
{
  "mcpServers": {
    "chrome-use": { "command": "chrome-use", "args": ["mcp"] }
  }
}
```

## 本机 agent 侧栏

Windows 侧栏会查找原生可执行文件和 npm 批处理启动器，以及标准安装目录中的 Node。如果 Codex 在侧栏初始化前退出，可以在终端用选中的可执行文件运行 `app-server --listen stdio://` 查看启动错误。

完整使用说明：[插件对话](https://chrome-use.leeguoo.com/agent-panel.html)。

<p align="center">
  <img src="../assets/side-panel.webp" alt="chrome-use 侧栏：agent 对比价格页上的套餐，用表格给出结果" width="820">
</p>

只想用 CLI/MCP 桥接？取消勾选 **扩展选项 → 侧栏 agent → 启用 Agent 侧边栏**（默认开启，仅保存在本机当前浏览器配置文件中）。此时点击工具栏图标会弹出连接状态，网站审批仍可用。此设置也会停用点选改代码（Inspect & Ask），包括向终端会话发送请求。随时可以在原处重新开启侧栏。

默认情况下，点击扩展图标打开侧栏，**Settings** 打开连接设置。macOS、Linux 和 Windows 可选择 **Codex**、**Claude Code**、**OpenCode** 或 **Pi**，沿用已安装 CLI 的登录和模型服务配置。菜单只列出当前主机支持的 agent；旧主机需升级才能使用新增适配器。Windows 同样支持聊天、配置预览/应用/恢复、技能、图片、会话参数和定时任务。旧 Windows 主机需升级 CLI，不需要管理员权限。agent 进程通过独立 Windows Job 管理，面板私有文件仅允许当前用户和 SYSTEM 访问。

Codex 走 app-server 协议，Claude Code 走 stream-json，OpenCode 走 ACP，Pi 走 JSONL RPC。每个会话使用独立浏览器 session。输入框上方的页面标签会随下一条消息附带当前网页，让 agent 知道要操作哪个标签页；点 **×** 可从这条消息中去掉它。

模型下拉来自所选 CLI 的目录。**Default model** 沿用 CLI 配置的模型；在 **＋** 菜单填写 **Custom model ID** 可覆盖下拉选择，**Reload models from CLI** 重新读取目录。版本、账号状态和模型目录不证明实际调用可用。**Agents & models** 可发现程序、预览配置改动、写入读回及恢复，恢复时保留后来的修改。保存默认模型不会改变已经运行的会话。

权限开关只作用于当前会话。新会话默认开启 **Full access**，除非你保存过其他选择：

- **Codex / Claude Code**：关闭后显示 **Ask first**，由你处理审批请求。完整权限模式不再逐次询问，并自动回复支持的审批；agent 提问仍需你回答。
- **OpenCode**：关闭后显示 **CLI permissions**，遵循 OpenCode 自己的规则，部分工具可能无需询问。收到的审批会显示在侧栏，完整权限模式按 **Allow once** 自动回复，不改它保存的权限规则。
- **Pi**：没有逐次审批机制。关闭后显示 **Browser only**，只开放 `chrome_use` MCP 工具，不开放 shell 或文件工具；这些工具只能把你附加到对话里的文件或对话自己保存的文件交给网页；开启后使用 CLI 的完整工具集。

在侧栏右上角 … 菜单中选择界面语言，可跟随 Chrome，或指定简体中文、繁体中文、英语、日语、韩语、西班牙语、巴西葡萄牙语、德语、法语、俄语、意大利语或印尼语。应用后刷新当前侧栏，请先处理草稿。快捷任务会填入对应语言的提示词，历史消息和助手回复保持原文。

在侧栏右上角的 **…** 菜单中打开 **侧栏主题**，可选 **星幕 · 静态** 或 **星幕 · 动态**。默认关闭，跟随系统。点击背景右侧的「关闭星幕」即可恢复默认，选择保存在当前 Chrome 配置。动态版显示约 13 秒后静止，隐藏时停播，并遵循系统的减少动态效果设置。

按 **Ctrl/Cmd+K** 搜索会话标题、网站或模型，可置顶会话、筛选进行中与待发送的任务。输入 **@** 引用当前窗口的标签页，插入标题和链接，省略查询参数与片段，不授予操作权限。**＋** 菜单提供元素选取、录制和优先发送，右上角菜单可以切换紧凑布局和回车偏好。

展开待发送消息可以编辑、移除、上移或下移。执行中可以指定下一条，空闲时可以单独发送其中一条。正常回复完成后，新追问自动继续。已有暂停任务仍需点 **按顺序继续**。默认回车发送、Shift+回车换行、Ctrl/Cmd+回车停止并优先发送。输入框为空时按 Esc 停止当前任务。重连后先按消息 ID 核对送达状态。在副本中点「查看原会话队列」可逐条将文字加入草稿，原消息仍留在队列中。

历史显示流式回复、可展开的工具行和请求。工具返回不代表浏览器任务成功。回复中发送的消息进入队列，开始前可编辑或删除；长预览先点 **Load full text**。失败或中断后队列暂停，点 **按顺序继续** 恢复。 失败或中断后，新发的消息会在原会话中使用原模型立即开始；旧队列仍暂停，需手动恢复。**Stop & send** 或 Ctrl/Cmd+Enter 等收到终止确认或确认进程退出后才优先发送，普通队列仍暂停。重连只读回历史，不重发。发送结果未确认时，可明确选择按原消息 ID 重试；清除提示不会取消可能已送达的任务。

面板回复会原样显示围栏代码块。示例内含三个反引号时，请在外层使用更长的围栏。结束围栏须使用相同字符，长度不得短于起始围栏，后面只能有空白。

删除会话前先停止回复，再点顶部删除按钮并确认。删除内容包括面板历史和该会话的浏览器 session，以及 Codex rollout 文件、Claude 会话文件及目录、通过 `session/delete` 删除的 OpenCode 历史，或会话文件夹内的 Pi 会话文件。Codex 的 SQLite 缓存不改动。清理失败或标签页关闭未确认时，侧栏会提示。

会话菜单每行提供“初始网页”“最终网页”和“删除会话”。初始网页打开首次记录的 HTTP(S) 网址；最终网页打开最近记录的网址，任务运行中也按最近记录为准。已记录的标签页网址一致时直接定位，否则在新标签页打开。打开初始网页不会覆盖最终地址。旧会话没有初始地址时会明确提示。点击标题切换聊天；打开网页不会发消息、重跑任务或恢复未保存的输入。地址仅保存在本机扩展存储中。删除需确认，清理失败会提示；回复中需先停止再删除。

在 /resume 选择器中，更换 agent 或修改搜索内容会立即清除旧选项。Enter 只选择当前列表中的会话；加载中、列表不可用或结果为空时不会打开或继续会话。更换 agent、修改搜索或关闭选择器也会清除旧确认框，旧的继续请求返回后不会打开之前的会话；已发给主机的请求仍可能完成，等待期间可以选择新的结果。

如果另一个窗口占用 Codex 会话，侧栏会重试两次恢复请求。只有在发送前仍明确被占用时，才会从已保存的历史创建独立副本，核对来源后仅发送本次消息一次。原窗口保持打开，之前失败的消息不会自动补发。送达状态不明时，请先核对会话再重试。

`/resume` 可以接着用你在终端里开始的 Claude Code、Codex、OpenCode 或 Pi 会话；新会话也可以在项目文件夹中工作，网站可以记住它的项目。详见[继续终端里的会话](https://chrome-use.leeguoo.com/agent-panel.html#resume)和[项目文件夹](https://chrome-use.leeguoo.com/agent-panel.html#project)。

Chrome 替换已记录的初始网页标签页时，会话会跟随替换后的标签页，不会重复打开。已保存的初始网址和最终网址仍分别保留。

面板历史按 Chrome profile 保存在本机 `~/.chrome-use/agent-panel`。所选 CLI 可能把任务和网页内容发送给它配置的模型服务，该服务的隐私政策适用。侧栏没有新增网页 content script，打开时仍可能改变页面视口。下面的点选改代码只在你按快捷键或按钮时才注入页面。自定义程序需填写绝对路径。

点击任务通知会激活对应会话的标签页，并聚焦该标签页所在的窗口，即使之前使用的是另一个 Chrome 窗口，或当前窗口尚未确定。已绑定的会话标签优先于最后聚焦的窗口。

侧栏还支持以下功能：

- **技能：**输入 `/` 选择内置技能、用户技能或当前 Chrome profile 的技能库条目。在 **Agents & models → Skill library** 编辑、启停库内技能，或从本机绝对路径目录、ZIP/.skill 压缩包、HTTPS Git 仓库导入。用户和 CLI 原有技能目录在这里只读。发送前会保存所选技能及文件的副本，排队和明确重试使用同一份内容。面板中的 agent 可通过 `chrome_use_skills` 列出、读取技能或当前所选技能的相对路径文本文件，并在用户要求时保存库内说明。
- **图片：**用 **Attach images** 选择图片，也可粘贴或拖入，每条消息最多五张 PNG/JPEG/WebP/HEIC。Chrome 无法解码 HEIC，由本地 CLI 用系统编解码器转成 JPEG（macOS 用 `sips`；Windows 需要从 Microsoft Store 安装 HEIF 图像扩展和 HEVC 视频扩展；Linux 需要 `heif-convert` 或带 HEIF 支持的 ImageMagick），按照片方向转正，并去掉包括 GPS 在内的 EXIF 信息。传输前缩到最长边 2000 像素，每张不超过 512 KiB。图片随会话保存，队列编辑和重试会保留，删除会话时一起清理。ACP agent 必须声明支持图片输入，不支持时会报错，不会丢掉图片只发送文字。附件会交给所选模型服务。
- **会话参数：**选择允许的工具，Codex/Claude 可另设推理强度，Codex 可设服务等级。空闲时保存，下一次回复生效，不改 CLI 全局配置。Codex 能限制写入，但无法移除可以读文件的 shell；OpenCode ACP 无法保证限制内置工具，仍遵循它自己的权限规则。审批开关只决定是否自动处理当前工具范围内的请求，Pi 没有逐次审批。
- **定时提示：**在 **Agents & models → Scheduled prompts** 设置间隔、每天或工作日的本地时间、五字段 cron，并保存 agent、模型、会话参数、技能和明确的工具范围。**Run now** 不改变下一次到期时间。任务使用独立后台浏览器 session，结果保留在历史，完成通知可打开对应会话。主机上的本地服务需要运行，关闭侧栏不会停掉服务。重启或唤醒后，错过的周期只补跑一次；上次仍在执行或结果未确认时，不会重叠执行或重放。确认未知结果前先看历史。聊天不能创建比自己工具范围更大或审批权限更高的任务；定时聊天不能修改或触发定时任务，也不能重写供未来任务使用的技能库。消息已接收、agent 已结束和网页目标已达成仍需分别确认。
- **完成通知：**侧栏任务完成、失败、被停止、需要恢复或等待你批准时，Chrome 会弹出通知（结果加上脱敏后回答的第一行），工具栏图标显示未看的数量。点通知会在侧栏打开对应会话。侧栏已在当前窗口显示的会话不会通知。可在 **Settings → Notify when a task finishes** 关闭。定时任务仍用它自己的完成通知。

Chrome 拒绝显示侧栏任务通知时，同一次扩展后台运行期间的后续检查会重试。已关闭的通知和正在查看的任务仍不会弹出通知。通知创建期间查看过的任务，即使创建随后失败，也不会在后续检查或扩展后台重启后重复通知。

## 点选改代码（Inspect & Ask）

即使只向终端会话发送请求，也需要勾选 **启用 Agent 侧边栏**。单独开启 Inspect & Ask 不能替代这一设置。

按 **Alt+Shift+C**（或工具栏弹窗里的 **Inspect element**），点一个元素，写一句要改成什么样，回车。chrome-use 会把这句话、元素的源码 `文件:行号`、裁好的截图和样式，通过 [ocs](https://github.com/leeguooooo/open-cross-session) 交给已经在这个项目里运行的 Claude Code、Codex 或 Pi 会话。本地 dev server 和测试环境域名都能用，用的是你已登录的 Chrome。

- **源码位置**来自 [code-inspector-plugin](https://github.com/zh-lx/code-inspector) 注入的 `data-insp-path`（Vite、webpack、Rspack、esbuild、Turbopack；React、Vue 等）。React 18 和 Vue 的开发构建不接插件也能读到；都读不到时消息会标明“没有源码位置”，并附上选择器和文本。页面没有标记时，面板会列出要改的地方，征得你同意后再让 agent 接入插件。测试构建需要显式打开，生产构建永远不开。
- **多选与标注**：Shift+点击或拖框最多选 8 个，↑/↓ 切换父子元素，P 暂停动画，每个元素可写备注，截图上可以画笔标注。**Copy** 不经过 ocs，直接复制成 Markdown；**Open in editor** 用 VS Code、Cursor、Windsurf 或 WebStorm 打开对应文件。
- **项目和会话**：每个站点（或路径）一张确认卡，只有本地证据才会预选：仓库里提交的 `.chrome-use/inspect.json` 写明了站点域名（支持一层子域名通配），或本地 dev server 的进程目录，并且这个项目里正好只有一个会话。也可以在会话里执行 `chrome-use inspect link <网址>` 认领；站点已属于别的会话时，要等你在面板里确认。临时换目标用 **Only this tab**。不同 worktree 严格区分，页面数据只参与排序。
- **投递不会重放**：每批请求有自己的 ID，ocs 的“已存储”和“已唤醒”分开显示，结果不明时只查询、不重发。完整上下文写在 `~/.chrome-use/inspect/ctx/<id>/`，只有你能读，7 天后清理；之后只留下批次 ID 和结果的记录，保证同一批不会发两次。
- **边界**：默认关闭；不常驻页面，也不出现调试提示条。输入框运行在扩展自己的 iframe 里，凭一次性密钥认证，页面脚本读不到也改不了你写的内容；每次发送前都重新确认输入框完整可见。页面内容标注为不可信数据，投递不会提高接收会话的权限。

详见 [点选改代码文档](https://chrome-use.leeguoo.com/inspect.html)。

## 示范录制：做一遍，之后不用模型就能重放

```bash
chrome-use open https://shop.example/cart && chrome-use teach start --name checkout
# ……在这个标签页里亲手做一遍……
chrome-use teach stop                       # 写到 ~/.chrome-use/teach/checkout.json，并列出步骤供检查
chrome-use teach replay ~/.chrome-use/teach/checkout.json --arg-env password=SHOP_PW
```

`teach stop` 生成 `chrome-use script` 步骤列表：优先用语义定位，CSS 选择器作为 `or` 备选，连续按键合成一次 fill，换页后自动等待，最后检查结束的网址。加 `--adapter` 则生成站点适配器骨架（`args.ui` 输入，配合 `--until-done`）。密码、卡号、一次性验证码不会被记录，变成 `--arg-env` 参数。侧边栏的**录制**按钮对当前标签页做同样的事，保存前先列出步骤。录制器运行在隔离环境里，只有那个环境有回传用的绑定，页面看不到任何东西，隐身模式下也一样。详见[示范录制](https://chrome-use.leeguoo.com/teach.html)。

## Agent 循环（实验性）

`jev run` 端到端地推进一个目标：由 TypeSafe 的 Jev 在带编号的元素表里选每一步的
操作和目标，只有需要填字时才调用一个小模型。需要 `TYPESAFE_API_KEY`（或
`~/.config/typesafe/key`）。

```bash
chrome-use jev run --goal "查苏黎世到伦敦的航班" --url https://www.google.com/travel/flights
```

每次运行会报告时间花在哪里——`jev_ms`（模型）、`act_ms`、`observe_ms`、
`fresh_ms`——因为答案通常是「模型」而不是浏览器：实测一次运行是模型往返 64%、
真实页面加载 29%、我们自己的命令 6%。

`--terminal-shadow` 在同一次请求里多问一个问题：这个动作是不是就完成了目标；然后
把这个断言和收尾决策的实际判断对照记录（`terminal_predicted`、
`terminal_condition_observed`、`terminal_confirmed_done`）。它不改变完成判定的
控制流——收尾决策照常做、照常说了算。它的存在是为了衡量「跳过那次决策」将来是否
可能安全：单靠一个便宜的本地检查并不能判定完成，因为结账被踢回 `/login` 时，页面
变化和成功时一模一样。

`JEV_TRACE=<文件>` 每次决策追加一行 JSON：发出去的请求、模型看到的候选（id、类型、标签、
当前值、勾选状态）、它的选择，以及 Jev 带概率的原始回答。不设置就不启用。它会记录目标文本、
页面文字和字段值，也就包括表单里已经填进去的内容，所以请把这个文件当作敏感数据。运行报告还会把 `act_ms`
拆成 `act_read_ms`、`cmd_click_ms`、`cmd_press_ms`、`cmd_insert_ms`。

## 下一步要等别人回复时

agent 发完一个问题，没必要反复打开网页看有没有人回。[式神](https://github.com/leeguooooo/shikigami/blob/main/README.zh-CN.md)可以替它等：通过 chrome-use 看 X 上的回复，有人回了就叫醒当初提问的会话。你抖音作品下有新评论，它也会写好回复草稿，由你点发送。这两个网站都可能锁定像自动操作的账号，所以两项默认都是关的。
