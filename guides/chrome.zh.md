# 安装与连接 Chrome

[返回首页](../README.zh.md) · [English](chrome.md)

[安装](#安装) · [连接你的 Chrome](#连接你的-chrome) · [工作原理](#工作原理) · [标签页归属与恢复](#标签页归属与恢复)

## 安装

**macOS / Linux**

```bash
curl -fsSL https://raw.githubusercontent.com/leeguooooo/chrome-use/main/install.sh | sh
```

**Windows**（PowerShell）

```powershell
irm https://raw.githubusercontent.com/leeguooooo/chrome-use/main/install.ps1 | iex
```

从最新的 [GitHub Release](https://github.com/leeguooooo/chrome-use/releases) 下载对应平台的预编译二进制，安装 `chrome-use`。无需 npm，无需 token。

<details>
<summary>其他安装方式</summary>

- **锁定版本：** `curl -fsSL https://raw.githubusercontent.com/leeguooooo/chrome-use/main/install.sh | AGENT_BROWSER_VERSION=v1.7.14 sh`
- **自定义路径：** `curl -fsSL … | AGENT_BROWSER_BIN_DIR=$HOME/bin sh`
- **macOS 应用包：** 在 Mac 上，安装脚本把签名并公证过的 `ChromeUse.app` 放到 bin 目录旁边的 `<prefix>/share/chrome-use/`（默认 `~/.local/share/chrome-use/`），`chrome-use` 是指向它的软链接。侧栏里的 agent 在「文稿」「桌面」「下载」下的项目里干活时，系统设置 → 隐私与安全性 →「文件与文件夹」里只会出现一条带图标的「ChromeUse」。想装裸二进制就设 `AGENT_BROWSER_NO_APP_BUNDLE=1`。
- **Windows 锁定版本或安装位置：** 在 `irm … | iex` 前先设置 `$env:AGENT_BROWSER_VERSION = 'v1.7.14'` 或 `$env:AGENT_BROWSER_BIN_DIR = 'D:\tools'`。默认装到 `%LOCALAPPDATA%\Programs\chrome-use` 并加入用户 PATH，原有条目原样保留（不想改 PATH 就设 `$env:AGENT_BROWSER_NO_PATH = 1`）。不需要管理员权限。
- **Windows 手动安装：** 从 [Releases 页](https://github.com/leeguooooo/chrome-use/releases) 下载 `chrome-use-win32-x64.tar.gz` 和对应的 `.sha256`，确认 `(Get-FileHash chrome-use-win32-x64.tar.gz -Algorithm SHA256).Hash` 与 `.sha256` 文件一致，用 `tar -xzf chrome-use-win32-x64.tar.gz` 解压，再把 `chrome-use.exe` 放进 PATH。运行前一定先对哈希：下载中断的包照样能解压出 `.exe`，它会在启动时报访问违规（退出码 `-1073741819`，即 `0xC0000005`），而不会提示下载不完整。
</details>

### 用 Nix 安装

免安装直接运行一次：`nix run github:leeguooooo/chrome-use -- --help`。
flake 同时提供 home-manager 模块和 NixOS 模块（`programs.chrome-use.enable = true`）；NixOS 上原生消息 host 是按用户注册的，切换后运行一次 `chrome-use extension connect`（它会像 `extension install` 一样注册 host，然后连上扩展中继）。
开发环境：`nix develop`（rust 工具链 + node 24 + pnpm + chromium + vhs）。
完整片段见[安装指南](https://chrome-use.leeguoo.com/install.html)。

## 连接你的 Chrome

多个配置同时连接时，新会话需要匹配路由、ChooseBrowser 规则或默认配置。用 `chrome-use browsers` 查看配置，再用 `--browser <id>` 指定。要固定默认配置，把 `{"profiles":{"default":"Leo"}}` 合并到 `~/.chrome-use/config.json`，将 Leo 换成自己的配置名。已有会话保留原绑定。

从 Chrome 应用商店安装 [**chrome-use** 扩展](https://chromewebstore.google.com/detail/chrome-use/knfcmbamhjmaonkfnjhldjedeobeafmk)，再注册一次本地桥：

```bash
chrome-use extension install      # 注册原生消息 host（一次性）
chrome-use open https://x.com/home
chrome-use status                 # 查看 Chrome 进程、原生宿主、中继和会话状态
```

在 macOS/Linux 上，`chrome-use extension install` 还会为正在运行、以 `--user-data-dir=<path>` 单独启动的 Chromium 系浏览器注册本地 host，扫描到的自定义目录必须已经存在。如果浏览器尚未运行或无法被扫描到，可执行 `chrome-use extension install --user-data-dir "/path/Chrome Data"`；也接受 `--user-data-dir=<path>`，可重复指定多个目录。显式指定的目录不存在时会报错。命令会列出写入的清单，并回读校验 host 名称和启动器路径。这只确认注册完成；之后请在该 Chrome 里重新打开侧栏，或等扩展自动重连。Windows 使用 HKCU 注册表注册，不支持此选项。 自动扫描仅限当前用户的进程；发现目录写入或校验失败时警告并跳过，可用 `--user-data-dir` 重试，默认或显式目录失败仍报错。成功写入的自定义数据目录记录在 `~/.chrome-use/custom-host-dirs.json`，供状态查询和浏览器停止后的卸载清理使用；记录失败会警告卸载可能残留清单。

之后 `chrome-use open` 就通过**原生消息**驱动你真实、已登录的 Chrome：无调试端口、无 token、**永远不弹 "Allow remote debugging?"**。裸 remote-debugging 端口的备选方案（会弹同意框）见[真实 Chrome 指南](https://chrome-use.leeguoo.com/real-chrome.html)。

在 macOS/Linux 上，生成的 native-host 启动器会固定安装时的 `HOME` 和可选的绝对路径
`CHROME_USE_RELAY_DIR`，避免 Chrome 启动它时切换到别的环境。安装时未指定中继目录，
启动器会清除从 Chrome 继承的目录覆盖。已有启动器需要在目标环境下重跑 `extension install`
才会更新；隔离测试安装还应加 `--no-open --no-profile`，并设置 `CHROME_USE_NO_BROWSER_SCAN=1`。

`browsers --who <域名>` 只检查磁盘上的 Cookie 名称，不读取值；存在 Cookie 不代表会话仍有效。
macOS 先使用 PATH 中的 `sqlite3`，只有工具缺失或可执行格式不支持、无法启动时，才回退到
`/usr/bin/sqlite3`。执行权限拒绝，以及 SQLite 已启动后返回的查询错误，仍会明确报错；
数据库锁定或损坏不会通过换一个工具重试。

中继离线时，先运行 `chrome-use status` 和 `chrome-use browsers`。如果 Chrome 未运行，打开目标 profile。如果原生宿主注册有误，或该 profile 的扩展弹窗显示 **Not paired**，运行 `chrome-use extension install --all-profiles`，完全退出 Chrome，再重新打开。如果扩展已配对但中继仍离线，重新打开扩展弹窗，或在 `chrome://extensions` 重新加载扩展。用 `chrome-use connect --browser <profile>` 确认连接。

`extension install` 是一次性的安装步骤。`chrome-use extension connect`（别名 `chrome-use reconnect`）在扩展已装好的前提下重新连上它的中继，不重装任何东西。被 attach 的 agent 标签页上 Chrome 仍会显示「chrome-use started debugging this browser」提示条；`chrome-use extension connect --silent` 会带 `--silent-debugger-extension-api` 把 Chrome 重启一次来去掉它（标签和登录自动恢复；同时开着多个 Chrome 实例时不会重启）。`--keep-banner` 完全不碰浏览器；两个 flag 都不带时，交互终端里会先问一句。详见[静音提示条](https://chrome-use.leeguoo.com/debugger-banner-silence.html)。

AI 标签默认开在你正在用的窗口里，以后台标签打开、不抢焦点；每个项目有自己的标签组，组名前面带 ✦，一眼能和你自己的标签分开。会话的 daemon 启动时带 `--window dedicated`（或 `AGENT_BROWSER_DEDICATED_WINDOW=1`），则同一 Chrome profile 里这样启动的会话共用一个后台专用窗口（这个参数只在 daemon 启动时读取，之后的命令改不了已在运行的会话）：已有窗口只要标签归属都能确认是 AI，就会复用，全屏也不另开窗口。归属不明或空白占位页清理失败时会报错，避免继续增加窗口。不会为回收窗口而搬走或删除用户页。你在 AI 窗口里开了或拖进了自己的页面，这个窗口就归你：里面已有的 AI 标签照常工作，新的 AI 标签开到一个新的 AI 窗口，之后的会话共用它。

`--no-tab-group`（或 `AGENT_BROWSER_NO_TAB_GROUP=1`）让会话的标签不进任何标签组，你看到的是普通的后台标签。窗口关闭时还开着的标签组会被 Chrome 保存下来并显示在书签栏，扩展无法删除它，所以这个选项适合经常在你关闭 Chrome 时还开着标签的会话。标签归哪个会话与标签组无关。这个选项在会话的 daemon 启动时读取，已连接的扩展也要支持它：旧版扩展照样会把标签放进标签组，每条打开了标签的命令都会在返回里带上警告。Chrome 自动恢复上次会话时，这样的标签会回到它的会话：会话下一次 `close` 或 `done`，或会话结束后的清理，会关闭它。扩展按网址和标签在窗口里的位置认出它；恢复后位置变了的（例如 Chrome 没有恢复某个尚未加载内容的标签）、无法与别的标签区分的、显示在窗口最前面的、你在会话回来之前切换过去并停留至少 1.5 秒的，以及你之后自己找回的标签（按 Ctrl+Shift+T，或在崩溃后恢复），都会留给你。有一个例外：Chrome 在没有任何窗口时仍在运行（macOS 上会这样），这时扩展分不清一个窗口是你找回的还是 Chrome 恢复的；其中网址和位置都与会话标签相同、又不在最前面的标签，会被当作会话的标签。下文的「关闭 Chrome 恢复的 agent 标签页」只管标签组，不涉及这些标签。

Chrome 恢复上次会话时，退出时还开着的 agent 标签组会一起回来。扩展会把这些标签移出标签组（Chrome 保存的标签组也随之删除），标签留给你；仍在运行的会话不会收回它们，它的下一条命令会新开一个标签。给 agent 无人值守使用的浏览器，可以在扩展设置的「任务标签页」里打开「关闭 Chrome 恢复的 agent 标签页」，或把托管策略 `closeRestoredAgentTabs` 设为 `true`（见[权限](https://chrome-use.leeguoo.com/permissions.html#managed)），设置了策略时以策略为准：扩展会在浏览器启动时关闭这些标签，除非这样会关掉浏览器的最后一个窗口。`chrome-use extension state` 的 `closeRestoredAgentTabs` 字段是下次启动时采用的设置。

扩展设置中有 **将新任务标签页静音** 的版本默认启用这项功能。Chrome 按原有导航流程打开任务标签页，扩展会在 Chrome 返回新标签页后立即将其静音，跨站嵌入的播放器也会静音。Chrome 报告弹窗来自 agent 标签页后，扩展会将弹窗静音。用 `tab duplicate` 复制原生标签页时，扩展会在 Chrome 返回新标签页 ID 后静音。你自己的标签页和交给 agent 操作的已有标签页保留原有声音设置。关闭该设置后，之后新开的任务标签页和弹窗可以播放声音。`keep` 和 `done --keep` 只尝试撤销扩展自动设置的静音。走扩展中继时，运行 `chrome-use --json done --keep t2` 可查看 `kept[].audioRestored` 和 `notes`。之后用 `keep --release` 收回标签页时，仍保留它当时的声音设置。

chrome-use 默认对后台标签页做焦点模拟，让它们照常全速渲染、跑计时器。在我们的测试里（Chrome 158，Linux），这样的标签页报告 `document.visibilityState` 为 `visible`、`document.hasFocus()` 为 true，页面可能据此行动：聊天应用可能把打开的会话标为已读，或把你显示为在线。在 daemon 的环境里设置 `AGENT_BROWSER_KEEP_HIDDEN=1`（改动后运行 `chrome-use daemon restart`），agent 标签页就保持 `hidden`、不获得焦点。此时命令需要画面时，chrome-use 会在不显示页面的情况下绘制一帧；页面没有输入焦点时用 `Input.insertText` 输入文字；滚动用 `scrollBy`，除非 `--at` 或 `--frame` 明确要求滚轮。点击和输入仍会让页面获得输入焦点。

浏览器命令通常要求所选 Chrome profile 已有打开的窗口。如果 Chrome 正在运行、relay 未连接，且 Local State 未把该 profile 列为 active，恢复流程会先等同一个 profile 持续未列出满 20 秒，给刚打开的窗口或 relay 留出启动时间；状态变为 active 或无法判断时，会取消待发出的开窗请求。之后最多请求打开一个 profile 窗口，并在请求后 20 秒再次检查，总等待仍不超过原有的 45 秒。打开窗口不代表 relay 已连接。这项恢复在 macOS 上可能短暂把 Chrome 提到前台；焦点恢复只是尽力而为，不保证回到原来的另一个 Chrome 窗口。这个例外仅限 profile 恢复，普通标签页操作仍留在后台。`status` 只读元数据，不会打开窗口。`AGENT_BROWSER_NO_AUTO_RECONNECT` 可关闭自动恢复。元数据缺失或格式错误时不会请求开窗。进程参数有歧义时，仍按用户浏览器正在运行处理；只有能明确识别为其他数据目录下的自动化实例才会排除。恢复后仍未连接时，按错误中给出的 profile 或 relay 状态处理，不要只因 relay 断开就重启 Chrome。

中继超时仅表示命令未在期限内完成。标签元数据无法证明 JavaScript 阻塞或命令通道正常。
截图仍在等待时，JavaScript 也可能正常回答。保留标签，检查 `status` 和 `tab inspect <ref>`，
避免重叠重试截图，并在重复执行操作前确认它是否已经生效。探针失败时也应先查看原因，不要直接认定标签已关闭。

### 多 profile 的 Chrome：读 ChooseBrowser 的规则

同时开着工作号、个人号、客户号的人，心里本来就清楚「哪个站点用哪个账号」，只是每次都要用 `--browser` 再告诉我们一遍。[ChooseBrowser](https://choosebrowser.leeguoo.com) 是一个 macOS 链接路由工具，它把这份映射存了下来。装了它之后，`chrome-use open <url>` 在你没显式指定 `--browser` 时会按你自己写的规则选 profile，并且会说明来源：

```
$ chrome-use open https://github.com/my-org/repo
· using Chrome profile Profile 14 — a ChooseBrowser rule routes this site there
  (github.com|/my-org*). Override with --browser <id|email>, or skip with
  --no-choosebrowser.
```

只读，没装的话完全无感：没有规则文件就不改变任何行为、也不打任何提示。规则是硬约束：chrome-use 不会把这个站点开到别的 profile 里。规则指向的 profile 没连上时，命令直接失败，并给出 `chrome-use connect --browser <profile>`；当前 session 已经绑定在另一个 profile 上时，命令同样失败，提示换一个新的 `--session` 或加 `--no-choosebrowser`。显式 `--browser` 和配置文件里的路由仍然优先。这条检查同样覆盖 `batch` 的每一步、MCP 工具调用和 script 步骤。规则指向的 profile 在本机已不存在时只给警告，不拦截。`chrome-use doctor` 会逐条列出规则，以及它指向的 profile 现在是否已连接。在显式 `--browser` 后面加 `--remember`，chrome-use 会请 ChooseBrowser 把规则写回去，由它自己的确认弹窗把关。

<a href="https://choosebrowser.leeguoo.com"><img src="../docs/assets/choosebrowser-profiles-zh.jpg" alt="ChooseBrowser：每个 Chrome profile 一行" width="640" align="right"></a>

**ChooseBrowser** 是 chrome-use 作者做的 macOS 链接路由器。设为默认浏览器之后，你点的每个链接都会先问一句：开在哪个浏览器、哪个 Chrome profile。

- Chrome、Edge、Brave、Vivaldi、Chromium 的每个 profile 都是独立的一行，工作、个人、客户账号各走各的。
- 规则可以匹配路径，不只看域名，同一个网站可以有两个去向。
- `⌘1`–`⌘9` 直接打开，`⌥↵` 记住一次，它还会学你在每个网站的偏好。
- 无账号、无跟踪、无统计。多台 Mac 同步走你自己的 iCloud，可选。

免费试用 7 天，之后 **US$4.99 一次性买断，最多 3 台 Mac**。公证过的 `.dmg`，需要 macOS 26 或更高。[下载](https://choosebrowser.leeguoo.com) · [完整介绍](https://chrome-use.leeguoo.com/choosebrowser.html)。chrome-use 不依赖它。

<br clear="all">

已安装的发现入口应引导 agent 执行 `chrome-use skills get core`，不应另带一套命令手册。若旧副本只有自己的操作说明而没有这一步，应先用 `chrome-use skills update` 刷新入口，再比较 core 指南的变化。

独立无头任务可以用 `moli serve --host 127.0.0.1 --port 9222 --layout` 启动 Moli，再用 `chrome-use --cdp 9222 open <url>` 连接。在 macOS arm64 上，chrome-use 1.5.296 配合 Moli 1.1.29 已在两个本地页面通过导航、交互快照、填写、点击、截图和标签清理测试。

如果云端 Chrome 已在运行，可以把完整的浏览器级 WebSocket 地址交给 `--cdp`。参见[云端 Chrome 标签查询示例](https://chrome-use.leeguoo.com/commands.html#remote-chrome-inventory)，通过已知标签页确认该地址指向预期浏览器。

## 工作原理

![工作原理](../assets/how-it-works.webp)

你的 **chrome-use CLI** 和一个小**浏览器扩展**通信：Chrome 通过**原生消息（native messaging）**为扩展启动一个本机宿主程序，宿主程序在 `127.0.0.1` 上提供 WebSocket 给 CLI 连接，地址带一段不可猜测的路径，宿主程序把它写进一个文件供 CLI 读取，默认是 `~/.chrome-use/relay-cdp-url`（`CHROME_USE_RELAY_DIR` 可以改它的位置；改名前装的版本沿用 `~/.agent-browser`）；**无 token、无远程服务器**。扩展用 `chrome.debugger` 驱动你指定的标签页（在你**已登录**的 Chrome 里），再把结果交还给 CLI。全程都在你本机。

![架构](../assets/architecture.webp)

每个项目拿到**自己的彩色标签组** `✦ <项目名>`：项目是工作目录所在的 git 仓库，否则是工作目录（侧栏对话若有项目文件夹且该文件夹存在，就用它）。同一项目的会话共用这个组；会话一直留在它第一次加入的组里，之后从别的项目再用也不变。Chrome 的标签组只在一个窗口内，所以项目的标签分在两个窗口时，每个窗口各有一个组；一个窗口里也可能有这个项目的不止一个组，比如改名之后。扩展怎样找组、怎样改名，见会话指南。默认每个 `--session` 只操作自己的标签：它打开的标签（放进组里）、用 `tab adopt` 或 `--tab <handle> --force` 拿到的标签（留在原处），以及 daemon 启动时它的记录里写着的标签（包括同项目已结束的会话打开的标签）。daemon 启动时已经记在项目名下、但没有任何记录写着的标签（比如别的会话收养的标签，或你自己的标签进了这个组）只列出、不操作：会话没有自己的标签时，页面命令直接报错，不会落到这类标签上，要用 `tab adopt` 才能拿。daemon 运行期间才加入项目的标签（比如会话自己的操作弹出的标签），会在重新读取标签时（比如 `tab list`）拿走。仍在工作的别的会话打开的标签、留给用户的标签（比如用 `keep` 留下的），不管在哪里都不拿。由 `chrome-use adopt <spec>` 启动的 daemon 启动时只拿它指明的那个标签；会话之前已加入项目组的，之后重新读取标签时照上面的规则拿，以这种方式启动的新会话则不加入项目组，而是用以会话命名的组。其他标签只有用针对那个标签的命令才会拿到：`tab adopt` 收养用户的或别的会话的标签（那个会话在运行也一样），`--tab <handle> --force`（在用户要求时用）原地拿到它，并在上面执行这条命令。之后的命令不用再指明，也能操作这个标签。会话收养的标签只能操作、不能关闭；`tab close <handle> --force`（同样在用户要求时用）关闭不属于本会话的标签。所以不同会话的 agent 可以同时共用同一个真实浏览器；除了上面这些情况，谁也不会操作别人的标签，也不动你自己的标签页。会话依次取自 `--session`、`AGENT_BROWSER_SESSION`、配置里的 `session`（当前目录下的 `chrome-use.json` 优先于 `~/.chrome-use/config.json`；`--config` 或 `AGENT_BROWSER_CONFIG` 指定的文件取代这两个）。项目里的 `chrome-use.json` 只能设置偏好、增加限制；除非你在 `~/.chrome-use/config.json` 的 `trustedProjects` 里列出这个文件夹，它不能指定浏览器程序、用户配置、扩展、脚本、代理或策略文件，也不能取消你设置的限制。`AGENT_BROWSER_SESSION` 设为空值时，配置里的 `session` 也会被跳过。否则 chrome-use 按 agent 的 id（比如 Codex 的 `CODEX_THREAD_ID`）派生稳定的会话，没有的话按终端的 id（比如 `TMUX_PANE`），再没有就用 `default` 会话。落到同一个会话的 agent（比如共用配置里的会话的，或同一个终端窗格里两个没有 agent id 的）共用它的 daemon 和当前标签，所以要给它们各用一个不同的 `--session`。会话命名、`session list` / `stop` / `prune`、所有权交接与 daemon 恢复见[会话指南](https://chrome-use.leeguoo.com/sessions.html)。

用 `chrome-use --session work session name --json` 查看会话自己设的 `name` 和编组时使用的 `label`。v1.7.11 及更早版本请把全局选项放在命令前面，写在后面的选项值可能覆盖会话名。加入项目组后，`chrome-use --session work session name "查订单"` 会更新共享组名，并请求 Chrome 给已打开的组改名。`chrome-use --session work session name --clear` 只清除这个会话设的名字。

## 标签页归属与恢复

升级磁盘上的程序不会替换正在运行的 native host。升级时 Chrome 已打开的，等 agent 会话空闲后，在 chrome://extensions 重新加载 chrome-use 扩展。重连会话 daemon 不会替换 host。status 的 health.nativeHostVersion 来自运行中 host 的握手，无法取得时为 null；与磁盘 CLI 版本及 hostLauncherHealthy 分开显示，无法核实或版本不一致时给出警告。

`status`、`extension status` 和 doctor 的中继检查使用一个诊断连接读取 `ABExt.state`，总预算为 10 秒；收到错误回复时，在同一连接上回退到 `ABExt.inspectTab`，不发送 debugger 命令。debugger 摘要被动统计最近十分钟的已回答命令（包括非超时错误）和超时次数；完整窗口显示“in the last 10 min”，否则显示“since the extension worker started <age> ago”；不足 120 秒使用整数秒（如“45s”），否则使用整数分钟（如“3 min”）。没有样本时显示“not exercised”，旧扩展没有健康数据时明确说明。计数使用有界的一秒桶，service worker 重启后清空。命令持续失败时，在 `chrome://extensions` 重新加载 chrome-use 扩展或重启 Chrome。

扩展 0.5.48 增加 Thermo 使用的原生标签组操作。它只接受已明确预览的标签清单，逐页重查，保留已有标签组和当前、固定、音频、隐私、agent 标签，不跨窗口或 profile；执行前记录，执行后核对，并支持一次性撤销，不重放结果不明确的操作。普通 chrome-use 会话仍不能修改不属于自己的标签。

新原生主机会确认诊断连接并跳过 `attachAll`。仍在运行的旧主机会像以前一样执行一次 `attachAll`；诊断提示会建议升级后重新加载扩展以启动新主机。疑似重复扩展检测读取 sidecar 身份，并发执行最多一秒的 TCP 存活检查，不进行 WebSocket 握手。同账号、同浏览器且扩展 id 不同不能证明属于同一 Chrome profile；只有确认同一 profile 安装了两份时才禁用其中一份。

同一标签页的并发附加共享完整初始化。 旧原生主机连接的回复不会重放给新连接；重新连接时会重新公告当前标签页状态。自动重连跳过 Chrome 已废弃（discarded）的标签页。可选的闲置 debugger 释放（`ab_idle_detach_secs`，默认关闭）保留每个窗口的当前标签，并在释放后台标签前再次检查是否有命令正在执行。

JSON 健康摘要只包含 `transportResponsive`、`hostDiagnostic`、`nativeHostVersion`、`debugger` 和 `extensionHealth`（`windowMs`、`workerAgeMs`、`answered`、`timedOut`、`lastTimeout`，或 null），保留 `connectedProfiles` 和 `warnings`。`extension status --json` 的 `relayUp` 仍表示存在中继地址，`installed` 仍指 native-messaging host；`extensionState`（`enabled` / `disabled` / `absent`）是扩展本身在各 profile 的状态，文本输出会像 `browsers` 一样把被停用的 profile 标出来，并给出解码后的原因（如 `1024 = corrupted`）和修法。需要中继的命令（如 `open`）在扩展所有安装处都被停用时直接失败、不再干等，其他情况在 CLI 约 45 秒的重连等待后失败（以前 daemon 还会再等一轮，总共约 4 分钟）；`connect --browser` 遇到被停用的 profile 也直接失败，除非带 `--wait <秒>`。PATH 里没有 node/npm 时，`site update` 会说明跳过了 OpenCLI 及原因；`status --json` 则表示收到扩展传输回复。旧扩展在有已发布新版时更新扩展；当前扩展比 CLI 预期更新时运行 `chrome-use upgrade`。仅 `installType: development` 表示开发版。macOS/Linux 上 doctor 显示一分钟负载和 CPU 数；负载超过 CPU 数两倍时警告，并在 relay/CDP 超时错误中附带负载提示。

输入框里显示了你的文字，不代表页面已经记下。`fill` 发现表单的保存/提交按钮在填写前后都处于禁用时会警告；
`click` 拒绝点击禁用的控件，退回到不可信的 `element.click()` 时会报告 `dispatch: dom`；
`snapshot` 会把内嵌勾选框的按钮标成 `[toggles=checkbox(checked=true)]`，因为点它会切换设置
（在 LinkedIn 的档案语言弹窗里，这会删除该语言的档案）。`click`、`dblclick`、`press`、`focus`
和 `tap` 也会拒绝快照标为 `[hidden]` 的 ref（`hidden_target`），藏在自定义样式标签下的复选框、
单选框和开关仍可操作。`select` 退回 value setter 后会随后读回字段，选中了其他选项时以
`select_wrong_option` 失败，`<select>` 被替换时以 `select_unconfirmed` 失败。`upload`
按调用方当前工作目录解析相对路径，路径不是文件时在传给 Chrome 前以 `upload_file_missing`
失败。`upload ... --expect-origin https://example.com` 只把文件交给该站点自己页面上的输入框，独立进程的 iframe 按自身来源校验，同进程的 iframe 会被拒绝。
在别的站点上以 `upload_origin_mismatch` 失败；页面中途跳转时上传同样报错，新页面收不到文件。在未交接的会话上运行 `session done` 不会关闭任何标签，而是提示 `chrome-use --session <name> done`。

如果会话里与网址匹配的标签都已被 Chrome 回收，`open <url>` 会在新后台标签里加载网址，
并从新标签读取页面地址确认加载结果。原标签会保留。缺少 `ABExt.inspectTab` 的旧扩展依赖缓存，仍可能复用已回收的标签。

在 Vivaldi 8.3 中，新建的后台标签有时会卡在 `Page.enable`。默认模式下，标签组位于你的浏览器窗口中。ab-connect 0.5.110 及以上版本会先确认它仍是本会话创建的同一标签、处于非活动状态、没有用户操作记录，且当前网址和待加载网址均为空白。确认后，扩展会在该标签打开 `about:blank`，供 CLI 重试一次初始化。专用窗口模式（`--window dedicated`）跳过这项恢复。

新建、选择与接管标签默认在后台进行。在 macOS 上，网页自行打开标签时，Chrome 可能短暂切到前台。
点击结果的 `focusRestored` 表示是否已确认恢复焦点，未确认时可查看 `focusNote`。
如果 Chrome 已到前台、扩展还没列出弹窗，chrome-use 会等 150 毫秒再查一次。新弹窗明确来自刚点击的标签页时，才会切回原应用。
只想读取普通 `href` 链接时，`click @ref --new-tab` 会在后台打开目标地址，跳过页面的点击处理函数。
在 Chrome 155 的回环同源测试里，首次请求带上了 `SameSite=Strict` 会话 cookie，原标签页仍被选中。
`--activate`（别名 `--front`）和 `bringToFront` 是显式的例外：它们会切换可见标签、
聚焦那个 Chrome 窗口并让目标保持在前台，所以 agent 只在你要求时才用。新标签初始化失败后，
chrome-use 会保留该标签并报告目标 ID。保持相同 session 和连接端点，执行
`chrome-use tab select <targetId> --activate`，再用 `chrome-use snapshot -i`
验证恢复。不要反复执行 `tab new`，也不要自动重放结果未知的动作。

标签 id 和标签名在重新连接后（例如 relay 重启）仍绑定到同一个 Chrome 标签页；
原标签页已不在的 id 或标签名会被拒绝，不会转给其他标签页。如果 agent 正在操作的标签页不见了，
作用于当前标签页的命令会被拒绝，直到它用 `tab select <ref>`、`tab new` 或 `--tab <ref>`
选定一个标签页，因此不会在它没选过的标签页里执行任何操作。

`--allow-focus-recovery` 仅为本次命令允许一次原生 Escape 恢复。Windows 扩展中继需要扩展 0.5.103 或更新版本，以及支持恢复的 native host；遇到阻止调试器访问的 Bitwarden 菜单时，可能短暂聚焦当前绑定的 agent 窗口。一次聚焦请求后最多等待 500 毫秒核验原生前台，不会再次请求聚焦。目标必须是 agent 自己创建的活动标签，窗口不能最小化，且只能包含 agent 标签；恢复前会核验同一页面和原生菜单，结束后尝试恢复原前台窗口。目标不明确、平台不支持或检测到用户输入变化时会拒绝。默认关闭，环境变量、配置和复用的 daemon 都不会授权。只读探针确认访问恢复后才执行原操作，不会重放结果未知的操作。JSON 的 `nativeFocus` 和警告分别报告输入提交及焦点恢复结果；系统接收输入不代表页面收到，焦点恢复也可能无法确认。macOS 目前只有只读权限探针，不支持原生焦点恢复。

Windows CLI 会先核验自身、daemon 和 native host 来自同一二进制构建，再向核验过的 Chrome 父进程申请前台资格。该申请不向 daemon 授权，也不主动聚焦或输入；Windows 可以拒绝。`nativeFocus.foregroundAuthorization` 区分 `Admitted`、`AlreadyForegroundProcess`、`OsDenied` 和旧客户端的 `Unavailable`，申请获准并不代表焦点已切换或按键已送达。构建不匹配时先更新并重启 native host，再发起新命令，不要盲目重试结果未知的操作。

```bash
chrome-use --allow-focus-recovery click @e1
```

旧 relay 仅在明确不支持 `ABExt.inspectTab` 时，回退到原有 renderer 方式读取 `get url`；权限、受保护框架等其他错误仍报错。显式导航遇到已消失的 tab id 时，只沿已有的 Chrome replacement/target 记录恢复并复查授权，已关闭的标签仍拒绝。

自动填充扩展的框架阻止调试器访问时，`get url` 仍可读取 Chrome 中当前固定标签页的实时记录。地址栏诊断不证明页面可操作或已登录；内部来源检查仍读取实际文档。
显式 `open <url>` 会先走浏览器标签 API，再处理调试器恢复，旧页面的受保护框架或恢复失败
不会永久拦住这次导航。标签页授权检查仍然生效；子框架导航和带 referrer 的导航仍需要 CDP。
不会重放输入、表单提交或登录。这提供的是显式离开阻塞页的路径，不保证隐身模式下能自动关闭
第三方扩展的弹层。导航恢复需要 relay 扩展 0.5.98+。
