# 命令行示例与选项

[返回首页](../README.zh.md) · [English](commands.md)

[用法](#用法) · [常用命令速查](#常用命令速查) · [快照与输入](#快照与输入) · [表单与框架](#表单与框架) · [读取、等待与恢复](#读取等待与恢复) · [设备模拟](#设备模拟) · [上传与站点适配器](#上传与站点适配器)

## 用法

第一次运行时，先用公开页面检查连接。确认快照里出现了页面链接，再换成自己的工作页面。

```sh
chrome-use open https://example.com
chrome-use snapshot -i
chrome-use done
```

## 常用命令速查

| 命令 | 用途 |
|---|---|
| `--show-position` | 显示 agent 点击、悬停和滚动的位置：一个橙色小方块，由 Chrome 自己的覆盖层画出，不在页面里（没有 DOM、脚本、输入或请求）。最后一次操作约 2 秒后消失；`screenshot` 截图时隐藏，`record` 录制里保留。默认关闭；也可用 `AGENT_BROWSER_SHOW_POSITION=1` 或 `~/.chrome-use/config.json` 里的 `"showPosition": true` |
| `--humanize off\|fast\|human` | 默认 Fast；Human 常规指针点击增加按种子变化的 60–200ms 停顿，并在按下前回查存活目标。`off` 插入文字时没有按键事件，滚动时没有滚轮事件，行为检测会标记 |
| `--allow-focus-recovery` | 仅为本次命令允许一次 Windows 中继原生 Escape 恢复，可能切换焦点 |
| `chrome-use extension install --user-data-dir <path>` | macOS/Linux：为已有的自定义 Chrome 数据目录注册 host，可重复指定，也接受等号形式；还会自动扫描正在运行的自定义目录。Windows 使用 HKCU，不支持此选项。 |
| `--window user`（默认）/ `--window dedicated` | 扩展连接：AI 标签开在你当前的窗口里，每个项目一个标签组，组名前面带 ✦；`dedicated` 在会话的 daemon 启动时读取，这样启动的会话共用同一 profile 的一个后台窗口 |
| `--no-tab-group` | 扩展连接：会话的标签不进任何标签组，是普通的后台标签；在会话的 daemon 启动时读取（环境变量 `AGENT_BROWSER_NO_TAB_GROUP=1`） |
| `chrome-use open <url>` | 连接你的 Chrome 并导航。25 秒后 `load` 仍没到、但标签页里的页面明显可用时算成功，附 ⚠ 警告；如果无法确认这个页面来自这次请求（走扩展中继时总是如此），返回里带 `commit: "unverified"` 和标签页的真实 URL。页面不可用时报 `navigation_incomplete:`，写明已知的信息（是否提交、readyState、候选资源）。Chrome 根本加载不了的页面（停在错误页：DNS、连接被拒、TLS）报 `navigation_incomplete:` 并带错误码 |
| `chrome-use snapshot -i` | 等页面稳定后读取，不等待滚动联动动画（`-u` 给链接带上绝对 URL） |
| `chrome-use read --links` | 页面正文，外加一段有上限的 `## Links`：`[文字](绝对 URL)`（默认前 100 个，`--max-links <n>` 最多 1000） |
| `chrome-use click "Post"` · `click @e3` · `click 449 320` | 按文本、按快照 ref、或按视口坐标点击 |
| `chrome-use fill "Title" "Hello World"` · `type @e3 "text"` | `fill` 整体替换，`type` 追加，都用可信输入事件；页面没反应时（比如保存按钮一直禁用）给出 ⚠ 警告 |
| `chrome-use extract --schema '{"rows":".item","fields":{"title":"a","url":{"sel":"a","get":"@href"}}}'` | 一次调用取出结构化的行；单写 `"@href"` 读这一行元素自己的属性。看不懂的写法直接报错，某个字段每行都空时用 ⚠ 警告点名，不会静默返回 null |
| `chrome-use hover @e3` | 把真实鼠标移到元素上（可信输入）；确认有可信指针事件落到元素上才输出 ✓，元素被遮挡时直接拒绝 |
| `chrome-use network request <id>` | 从请求所属页面或跨源帧读取响应正文；正文不可用时返回 `responseBodyError` |
| `chrome-use screenshot ./page.png` | 保存视觉证据；图片验证码和 canvas 目标用截图，普通控件用 ref |
| `chrome-use solve-slider 1` · `skills get core/captcha` | 尝试易盾拼图（未通过时非零退出）；加载点选与结果核验流程 |
| `chrome-use find "edit web service settings button"` | 按自然语言描述返回排序后的候选，不自动执行 |
| `chrome-use actions @e15` · `do @e15 expand` | 这个元素此刻支持什么，并只做其中之一 |
| `chrome-use click @e2 --background-link` | 在会话创建的标签页里，<code>click @e2 --background-link --follow</code> 可在 `AGENT_BROWSER_BACKGROUND_LINKS` 设为 `off` 或 `cross-site` 时，单次把符合条件的链接放到后台标签打开。网站脚本仍可能自行开窗。 |
| `chrome-use click @e2 --follow` | 点击打开的新标签（`target=_blank`、`window.open`）以 `openedTab` 报告并归入会话；`--follow` 切过去。在你自己的 Chrome 里只接管由本会话标签打开的标签，并按标签 id 附加（需要 ab-connect 0.5.30+）；否则由 `openedTabWarning` / `openedTabStatus`（`unadopted`、`unknown`）说明原因。从不属于本会话的标签（`tab adopt`、`--tab … --force`、侧边栏操作你的标签）打开的新标签仍归你：只报告，`followed: false`，用 `tab adopt <url>` 接管。网页打开的标签会让 Chrome 跑到你的应用前面，`openedTabWarning` 会说明；在 macOS 上 chrome-use 会把你原来的应用切回前台（`focusRestored`；`AGENT_BROWSER_RESTORE_FOCUS=0` 关闭）。`AGENT_BROWSER_BACKGROUND_LINKS=all`（AI 标签和你共用窗口时默认开启，设 `cross-site` 只管跨站链接，设 `off` 关闭；会话的 daemon 启动时读取）会把普通的 `target=_blank` 链接改在后台标签打开（`openedTabMode: background`），cookie 和 Referer 与正常点击一致；代价：多一条历史记录 |
| `chrome-use tab list` · `tab select t2` · `tab adopt <url-substring\|targetId>` | 列出标签；选择已创建或已接管的标签（`t<N>`、标签名、targetId 或它自己的 `chrome-tab:<id>`；别人的句柄会被拒绝并说明归属）；通过扩展或直接 CDP 连接，不导航地接管已打开的标签。扩展找不到匹配项时，`adopt` 和 `tab adopt` 的报错只显示候选标签的数量（如有）。 |
| `chrome-use tab new [url] --activate` · `tab select t2 --activate` · `tab adopt <targetId> --activate` | 在初始化或存活探针之前激活目标；`--front` 是别名 |
| `chrome-use tab list --all [--limit <n>] [--match <文本>] [--host <主机名>] [--owner self\|session\|user]` | 只读查询当前 profile 各窗口的标签，包括用户和其他会话的标签。首次查询无需启动 daemon、打开窗口或标签、attach 页面。每行包含 handle、窗口、标题、URL、归属，走 relay 时还会标明是否为当前标签。筛选前先确认 `chrome-use tab --help` 列出了 `--host <hostname>`，旧版 CLI 可能静默忽略筛选条件，返回无关标签。用 `--match` 在标题或 URL 中搜索字面子串，忽略大小写。用 `--host` 指定主机名，包含其子域。用 `--owner` 选择本会话、其他会话或用户。不同条件须同时满足，重复同类参数则任一值匹配即可。先筛选再裁剪并应用 `--limit`，计数基于匹配结果。直连 CDP 对前 1,000 个匹配项排序，`windowsPartial` 表示窗口数仅为下限。首次 open 被拒绝后仍可通过已绑定的 profile 或配置的 CDP 地址只读查询，混合窗口保护继续生效。若使用运行中的 daemon，CLI 仅在其声明 `tab-list-filters` 且回传的条件一致时展示筛选结果。URL 可能含 token。扩展重启时保留会话标签页。Chrome 替换休眠标签后，确认新标签身份再沿用原编号。列出全部标签时会复核未加载标签的休眠状态，不激活页面。扩展已跟随到的替换标签按本会话的编号列出。 |
| `chrome-use --tab <handle> --force <命令>` · `tab close <handle> --force` | 在不属于本会话的标签（比如用户自己的）上原地、后台执行命令或关闭它，只在用户要求时使用。结果带 `forced: true` 和该标签的标题、URL；`close` 不会关掉 forced 标签 |
| `chrome-use set device "iPhone 13"` · `set device off` | 模拟设备，或清除尺寸、用户代理和触摸模拟覆盖；`device off` 是别名 |
| `chrome-use dialog status` · `dialog accept\|dismiss` | 处理点击触发的原生 `confirm()` / `prompt()`。`alert` 与 `beforeunload` 会被自动接受，并在看到它们的回复中以 `dialogsHandled` 报告一次 |
| `chrome-use dialog cert` · `dialog cert select <index\|name>` · `dialog cert dismiss` | TLS 客户端证书选择器是 CDP 看不见的原生窗口：标签停在 loading、CDP 命令超时。`dialog cert` 列出证书行（index、name、selected），`select` 只在确认目标行已选中后按 OK/Select，`dismiss` 按 Cancel；`dialogClosed` 以窗口列表实测验证，序号选择还需已验证的 CG windowId（屏幕录制权限）。macOS 优先；读取与按键需要辅助功能权限，检测不需要 |
| `chrome-use download @e2 ./video.mp4 [--timeout 300000]` | 用已登录浏览器的同一份 cookie 下载，且不导航当前标签页（`--timeout` 可覆盖默认 30 秒超时）。遇到 `action_outcome_unknown` 时先查看 Chrome 下载记录，不要重复点击。 |
| `chrome-use network route "*/api/me" --body '{"vip":true}'` | 伪造响应、改写出站请求或拦截请求 |
| `chrome-use network ws\|sse <start\|read\|stop> [--url <pattern>]` | 基于 CDP 的无侵入 WebSocket 帧与 HTTP `text/event-stream` SSE 流式分片捕获，支持游标续读（不调用 `Runtime.enable`，不向页面注入代码） 仅采集启动后建立的 WebSocket 连接。通过扩展采集 SSE 需要 ab-connect 0.7.5 或更高版本。重启守护进程会清空缓冲区。 |
| `chrome-use site github/issues epiral/bb-browser --json` | 运行站点适配器，从网站自己的接口拿干净的 JSON。无法读取当前 URL 时，`site_domain_unverified` 会停止域名导航和回退；重试前先检查 `get url` 和 `snapshot` |
| `chrome-use site info github/issues` · `site info github` | 查看单个适配器的参数和域名，或整个 pack 的适配器、参数和用法 |
| `chrome-use --json done --keep t2` | 保留非空白任务页 t2，关闭本会话创建的其他标签。指定的空白任务页也会关闭。走扩展中继时，`kept[]` 分别报告 `ungrouped`、`audioRestored`、`released` 和 `detached`，`notes` 说明哪些步骤失败或无法确认。`--launch` 下结束会话会关掉整个浏览器，因此命令拒绝结束会话。 |
| `chrome-use tab close t2` · `close` | 关闭一个标签，或结束会话并关闭它创建的全部标签。两者都先读回再报告已关（`tabsClosed`、`verifiedAbsent: true`）；还开着或无法确认已关的标签会返回 `close incomplete`，并保留会话和标签归属以便重试。会话只剩最后一个标签时，`tab close` 直接结束会话（`sessionClosed: true`）。不是本会话创建的标签永远不会被关。Chrome 替换过的标签（休眠后会换新 id）先跟随过去，在后台重新加载后按原编号关闭；跟随不到的标签保持 `unverified`。走 relay 时确认需要 ab-connect 0.5.33+。在你自己的 Chrome 上 `close` 显示 `Session ended`；`Browser closed`（`browserClosed: true`）只用于 chrome-use 自己启动的浏览器。`tabsClosed` 逐个写明标签、URL 和 `ownership`；命令执行前就没了的标签列在 `tabsAlreadyGone`，不算作关闭。接管的标签保持打开，列在 `adoptedTabsLeftOpen` 里；更早就离开标签列表的列在 `adoptedTabsGoneEarlier` 里 |
| `chrome-use session list` · `session stop [name]` | 管理会话 worker |
| `chrome-use auth login --bwu [--item <id\|name>]` | 从 Bitwarden 填写当前登录页，处理 TOTP 和支持的 passkey 两步验证 |
| `chrome-use auth login --bwu --passkey` | 在 `--launch` 浏览器中用 passkey 登录（bwu 0.9.0+） |
| `chrome-use auth login --1password [--item <id\|name>]` | 从 1Password 填写当前登录页（用户名、密码和 TOTP；不含 passkey） |
| `chrome-use auth login --keytomo [--item <id\|name>]` | 用本人在 KeyTomo 里为这个网站授权的账号登录（macOS） |
| `chrome-use status` | Chrome 进程状态、原生宿主注册、中继传输、近期 debugger 超时、重复扩展、版本偏差与会话健康总览。ab-connect 0.5.50+ 的 host 断线后首次重试定时为 1 秒，连续失败逐步退避到 30 秒。旧 socket 的命令与事件等待会结束，旧回复不重放；发送失败或回复丢失报告 action_outcome_unknown 和 retryable: false；走扩展中继时，只读命令丢了回复会自动重连并重读一次；中断的写操作须先检查页面再决定是否重复 |
| `chrome-use close --forget-untracked` | 显式恢复：仅放弃没有标签身份、且两次有效 Chrome registry 查询都未列出的旧归属记录。返回 ownershipDropped，不声称原来的标签已关闭。不能与单个标签或 --all 合用。从已结束会话接手的记录不需要这个参数：`close` 和 `done` 经同样两次查询后自行放弃。仍有记录无法了结时，先看 `tab list`，要留的标签用 `keep` 留下，再运行 `chrome-use session stop <session> --force`：它再试一次关闭标签，关不掉的只放弃记录，标签保持打开。 |
| `chrome-use session prune` | 停止所有会话守护进程并关闭它们打开的标签。超过一天没用的会话文件会在守护进程启动时清理，`session prune` 也会清理；仍拥有、保留或借出标签的会话，以及没有关闭的 `--launch` 会话不清理。`AGENT_BROWSER_SESSION_GC_TTL_SECS` 改时长（秒），设 `0` 只关闭自动清理。 |

## 快照与输入

示例中的 `@e1` 要换成快照里实际显示的链接编号。

`chrome-use skills get core` 包含日常操作循环和普通表单命令。按任务需要加载 `core/reading`、`core/connection` 或 `core/site-adapters`；普通点击不必另读 reference。每次只读取能回答下一步问题的状态，页面给出足以确认目标的信号后就停止验证。

核心循环：打开、读取、操作、只重读变化的部分。

```bash
chrome-use open https://example.com    # 连接你的 Chrome 并导航
chrome-use snapshot -i                 # 每次交互的起点：带 @ref 的可交互元素
chrome-use click @e1 --observe         # 操作，并观察页面的反应
chrome-use snapshot -i --diff          # 只回传相对上一张快照变化的部分
```

限定范围、深度、正则筛选或字节预算的快照，JSON `refs` 只返回正文摘录中出现的引用。会话仍保留完整的实时 ref 映射，缩小输出不会让先前已捕获的 ref 失效；稀疏页面检测仍使用完整映射。 有效增量快照的 JSON `refs` 只包含增量片段中的节点；无变化时为空。会话仍保留完整实时映射和先前引用；回退完整树时保持普通完整快照的行为。

交互快照只给角色和名称重复、且父级命名行无法区分的控件添加 `context`。上下文去掉控件自身名称和纯标点，最多约 100 个字符（无名称控件约 60 个），且不同控件的上下文必须不同。名称唯一的控件不带上下文；缺少商品价格等信息时，读取对应区域或完整快照。

滚动进度驱动的动画不会占用计时等待。普通有限时长动画仍会等待，DOM 变更和请求检查照旧。

用 `snapshot -i -c` 精简控件视图，已知区域用 scoped read；只有上一次观察还留下问题时才用 `--diff`。已知动作序列用 `batch`（每一步可以带自己的 `--observe`：`batch "fill @e1 Ada" "click @e2 --observe"`；`pick`、`hover` 和 `click` 一样可以观察），有条件分支的 observe/decide/act/verify 流程用 `script`，多个字段用 `form fill --map`，最后核验任务要求的结果：`observed.status: complete` 只表示这次捕获完整，不表示任务完成，要等页面自己的最终信号（`wait --text`）。小页面（树不超过 4 KB 且不超过 60 行）的观察直接带整棵当前树 `observed.snapshot` 和只含 `+`/`-` 行的 `observed.changes`；更大的页面照旧给 `delta`。`observed.text` 列出任意帧里变化的可见文字行（回执、日志、页码），不含输入框、文本域、下拉框和可编辑区域的内容，任一密码框带值时一行都不返回（`textStatus: redacted`）；读不到的帧列在 `textFrames` 里，观察随之变成 `partial`。每个 JSON 回复都带 `observed.target`，写明标签页和 target。`observed.announced` 收录动作执行和页面稳定期间出现的 toast 以及 alert/status/aria-live 区域的文字，回复前已经消失的也在（例如“视频审核中，修改未保存”）。元素截图写成 `screenshot <selector> <path>` 或 `screenshot <path> --selector <selector>`。只有树无法回答视觉问题时才加 `--with-screenshot <path>`。

可编辑区域（contenteditable）的 `fill` 在真实输入成功后保留编辑器焦点，不再派发合成的 `change` 或 `focusout` 事件。读回核验失败时会明确报错，不会覆盖编辑器 DOM。需要保存或确认时，请使用页面提供的操作。 文本回读不一致并不能证明页面限制了输入。富文本编辑器可能把字符保存在行内元素中，而纯文本回读会遗漏这些内容。重试或修改文本前，请先检查字段。

`dblclick` 使用两次真实指针点击，并核验目标收到双击事件。目标被遮挡、禁用，或 frame 存在变换、跨源坐标无法可靠映射时会拒绝，不使用合成事件回退。第一次点击后目标变化时停止第二次点击。JSON 包含 `dispatch: "pointer"` 和 `verified`，无法确认事件送达时附带警告。操作中断或结果未确认时，请先检查页面再重试。双击不支持 `AGENT_BROWSER_CLICK_MODE=dom`。

`screenshot --annotate` 在 CLI 中把编号绘制到截图上，不会向页面插入节点或样式。JSON 标注框仍使用相对截图区域的 CSS 像素，图中的编号按图片分辨率缩放。显式裁剪区域优先于全页和元素截图。 框架引用使用所属渲染进程和顶层视口坐标。嵌套跨进程 iframe 通过协议四边形和隔离世界中的视口尺寸测量支持旋转、倾斜、镜像和透视变换，视口尺寸包含滚动条占用的空间，标注框包围投影后的四个角点。变换退化、数值不稳定、跨越透视无穷远线或框架几何信息缺失时会明确报错，不会猜测标注位置。 裁剪也在 CLI 中完成，视口外区域从全页截图中裁出。超出页面范围的区域会被拒绝。

普通元素截图和 `--clip` 区域截图也在 CLI 中裁剪像素，页面滚动后仍按文档坐标取图。视口内区域从现有表面裁出，视口外区域先截全页再裁出；不会滚动或激活标签页。

扩展中继为每次截图捕获保留最多 25 秒，低于 CLI 的 30 秒 CDP 期限。视口或 DPR 改变后，Chrome 原生截图可能比普通命令更慢。这里等待的是同一次捕获，不会重放命令或激活标签。超时仍会报错，也不会取消 Chrome 中尚未完成的捕获，因此应避免重叠重试截图。清除截图背景色时只使用现有连接发送一次，不会为此重置连接或换到其他目标重试。后续普通命令仍按原有流程恢复连接。

Windows 中继的 `screenshot` 从扩展 0.5.101 起会检测最小化窗口，并在捕获前明确拒绝。`--allow-window-restore` 显式允许把当前绑定标签所在的既有窗口恢复到正常状态；请求不聚焦，但焦点仍可能受系统影响。窗口会保持恢复后的状态，不会激活标签或创建窗口。目标改变或无法核验恢复结果时会报错，不会自动重试。JSON 返回 `windowPreparation`。该选项仅支持 Windows 中继；旧扩展的默认截图继续使用原有行为并给出警告。

| 截图选项 | 作用 |
| --- | --- |
| `--allow-window-restore` | 仅为本次 Windows 中继截图允许恢复窗口 |

```sh
chrome-use screenshot report.png --full --allow-window-restore
```

## 表单与框架

扩展中继递归连接嵌套的跨进程 iframe，使快照能够在现有三层展开限制内解析其内容。Chrome 必须允许调试器访问每个目标。若框架或 ref 缺失，请检查 `frames` 并重新获取快照，不要猜测其他目标。

Ant Design / rc-picker 日期范围请先填开始时间，再填结束时间。`fill` 会通过组件支持的真实键盘事件或可见确认控件确认当前边界并读回，避免失焦后重新聚焦清空草稿；焦点按组件自己的流程移动。日期无效、只读或禁用时会明确失败，不会用合成事件强行写入；无法核验弹窗时请直接操作日期选择器。查询前仍需核对完整范围。

只有动作后的捕获失败时，`observed.refs` 说明 ref 怎么处理：`kept-unverified` 保留上一次快照的 ref，但之后的命令使用前会实时确认标签页、frame、文档和元素都没变，确认不了就拒绝，绝不按角色或名称重新定位（DOM 遍历得到的 ref 这时一律拒绝）；`dropped` 表示文档可能已经变了。两种情况都用 `snapshot -i` 取当前 ref，不要重放动作。

语义 `find role/text/label/placeholder/alt/title/testid` 要求恰好一个可见匹配，只定位不操作时也一样。多个匹配会返回最多八个候选及可见状态、选择器和上下文提示，不派发动作，也不输出输入框的值。用 `--name`/`--exact` 消歧，或用 `--within <CSS|@ref>` 限定到唯一容器。范围必须属于当前标签页的主文档，跨 iframe 的 ref 和已选中的 iframe 上下文会被拒绝；可用 iframe 内的直接 ref 动作，或先 `frame main`。`find first/last/nth` 保留显式按序选择；传给动作（`click`、`fill`、`type`、`hover`、`check`、`select`、`drag` 等）的普通 CSS 选择器或 XPath 也必须恰好匹配一个元素：匹配多个时以 `selector_ambiguous` 拒绝，列出前五个匹配的文字和位置，什么都不做。收窄选择器、改用 `@ref`，或用 `find nth <序号> <选择器> <动作>` 按序号指定；旧脚本需要首个匹配时设 `AGENT_BROWSER_STRICT_SELECTORS=0`（会话的 daemon 启动时读取）。role 和 label 名称来自 Chrome 无障碍数据，包含 `aria-labelledby`；每次语义调用重新定位。派发前目标已脱离时安全失败，结果不确定的动作不会重放。

现有 `mcp --tools all` 的 `chrome_use_find` 工具接受 `within`，使用相同的唯一范围规则，工具数量不变。fill/type 的 `text` 按文字原样传入，`--name --observe` 不会被当作 CLI 参数。

语义点击被遮挡时，错误会给出遮挡元素的标签、id/class 和截断文本。点击点检测无法确认目标时直接失败，不猜测遮挡来源，也不派发输入。

语义 find 的 `--observe` 仍按已有行为提示不支持；已知范围和回执时可在同一个 `batch` 中执行范围内 find 动作及任务专属的 `get text` 核验。MCP find 工具不声明 observe 字段。

先从页面发现范围：`find query "Beta account"` 返回候选的选择器锚点；选出对应标题的 article/容器，再执行 `find role button click --name Save --exact --within "<返回的选择器>"`。范围有歧义时用 `snapshot -s "<选择器>"` 查看并缩小范围，不取第一个。未知语义 find 参数和重复 `--within` 会被拒绝；输入像参数的文字可写 `find label Email fill -- --name`。`--exact false` 使用子串匹配。

同一目标和页面连续三次相同的 `click`、`dblclick` 或 `press`，相邻间隔不超过 60 秒，且完整、稳定的观察没有发现树、请求、资源或 frame 活动时，`observed.noProgress` 会提示检查状态或等待任务所需的条件。它不改变动作 success，不证明写入失败，也不会重试。

普通 CLI/MCP 准备连接时，只有成功复用同一浏览器连接、目标和会话，且未加载 storage state，才会保留连续计数。新浏览器、重新绑定、准备失败或加载 storage state 仍会清空计数。

脚本在 `advisories`（CLI `script --json` 顶层；daemon envelope 中为 `data.advisories`） 中保留提示，最多 20 条，嵌套脚本和后续失败的运行也会保留。JSON op-list 的对应 `steps` 条目另带 `noProgress`；文字输出只打印汇总提示一次。JS 脚本失败时保留 `ok:false`、`return:null`、`error`、`logs` 和 `advisories`。daemon envelope 中嵌套脚本的 `data.ok:false` 会使父脚本失败，即使传输层 `success` 为 true；调度成功不能证明程序成功。

切换构建版本后，JavaScript、嵌套脚本和带筛选条件的 `tab_list` 步骤需要声明了 `tab-list-filters` 的 daemon。这些程序可能在 CLI 收到结果前就使用标签列表，CLI 会拒绝把它们交给旧 daemon 执行。

在脚本中筛选标签时，传入 `all: true`，并用非空字符串数组指定 `match`、`host` 或 `owner`。如果把 `host` 写成 `hosts` 等未知参数，`tab_list` 步骤会在查询标签前报错。

脚本遇到审批时返回 `ok:false`、`confirmation_required:true`、审批 ID 和此前的操作记录，CLI 退出码为 3。JSON 的 `optional` / `or` 和 JavaScript 的 `catch` 都不能越过待审批步骤，本次执行后续的 bridge 调用也不会发给浏览器。现有 `autoConfirm` 可以回答命令级确认，但后续的原生审批或安全拒绝仍会停止程序。请在脚本外完成审批，再继续剩余操作，不要重跑已经完成的步骤。命名 JavaScript 上下文的下一次执行会重新开始检查，但不会自动批准或消费原来的请求。

JSON 在 `autoConfirm` 后遇到的安全拒绝会以 `approval_refused:true` 向外层传播，外层 `optional` 或 `catch` 也会停止后续浏览器调用。普通错误和最初的直接拒绝仍按显式 `optional` / `catch` 处理。

普通 CLI `--json` 返回 `success`/`data`/`timing` envelope；加 `--no-timing`（或 `AGENT_BROWSER_TIMING=0`）时回复不带 `timing`，`timing.jsonl` 照常记录。`batch --json` 打印 `{command,success,result,error}` 条目的数组；`script --json` 打印程序结果本身（`ok`、`return`、`logs`、`error`、`advisories` 等）。batch 和 script 的 CLI 输出没有顶层 `timing`。 遇到待确认的操作时，batch 会立即停止并以状态码 3 退出，无论是否加了 `--bail`。最后一项保留批准说明和确认 ID，后续步骤不会发送。批准后先检查结果，再为剩余操作新建 batch。

MCP `chrome_use_snapshot` 可用 `diff: true` 增量重读同一页面；快照选项（包括 filter）必须与基线一致，对应 CLI `snapshot --diff`。无有效基线时返回完整树及 `diffNote`；需要当前完整树时省略 diff 或设为 false。增量是片段，须保留基线，删除行不能当作当前可操作控件。

点击被命中检查拒绝时返回 `element_occluded`、`retryable: false`；遮挡元素文字中的 timeout 或 connection 不再改变分类。此时没有派发点击。先读取新快照、处理遮挡，再决定是否点击；重复原命令不会消除遮挡。

JSON 命令计时包含 `cdpMs`（已完成前台 CDP 请求耗时之和）、`cdpBusyMs`（请求时间区间在命令总耗时内的并集）和 `nonCdpMs`（总耗时减去并集）。请求并发时 `cdpMs` 可以超过总耗时；这些都是经过时间，不是 CPU 占用。后台任务不继承计时器，`nonCdpMs` 也不等于纯 daemon 处理时间。tool/HTTP 调用数不能当成模型回合，模型回合需要调用方 trace。任务测量见[核心循环](https://chrome-use.leeguoo.com/core-loop.html#task-efficiency)。

Agent 在你的 Chrome 里操作：你能实时看到开标签、加载、点击。任意时刻都能接管（比如手动过验证码），然后让 agent 继续。

任务已获授权时，内置 skill 要求 agent 先识别并尝试普通验证码：易盾普通和旋转拼图用 `solve-slider`，能看清的图标点选用截图识别顺序并点击，核验页面结果后继续。用 `chrome-use skills get core/captcha` 加载流程。重试有次数限制；识别不清或缺少操作能力时才交接。这不代表所有厂商和题型都能解开。先激活目标标签再截图取坐标；验证码厂商返回成功或重发倒计时不走，都不能证明网站已接受验证。

常规 Human 指针点击会在移动结束后、按下前加入按种子变化的 60–200ms 停顿，Fast 点击停顿按种子变化的 15–55ms，Off 立即按下。指针静止 300ms 以上后的移动，在 Off 和 Fast 下分几小步到达目标，不再一步跳过去。Human 的元素/ref 点击会在停顿后回查同一个存活元素是否仍位于落点。顶层 `@ref` 若被视口边缘较小的 fixed/sticky 栏（header、导航栏或工具栏，不限标签）遮住，可使用一段可信 wheel 手势滚到可点击位置。整个手势有 10 秒上限，节奏来自 humanize，并保留原元素句柄与文档 epoch。滚轮落点不明、传输失败或上下文改变时停止，不回退到 DOM 滚动，也不重放输入；按下前必须再次精确命中同一个元素。`@ref` 点击目标被悬停提示（`role=tooltip`）遮住时（通常是指针仍停在旁边控件上弹出的），会先用可信、类人的移动把指针移到提示、目标和该控件之外一次，再检查一遍，仍被遮住才报告目标被遮挡。默认可信路径仍会拒绝对话框、模态/弹出层和无法核验的目标。`click stopped before press` 表示尚未发送鼠标按下，指针或视口可能已移动，重试前应先查看页面。若按下前检查仅因目标离开点击点而拦下点击（尚未发送鼠标按键），`click` 会在短暂停顿并确认同一文档仍在加载后自动重试一次。如果已经滚动页面来避开固定页头，目标移位后会停止点击，请重新获取快照。

## 读取、等待与恢复

Element Plus 和 Ant Design Vue 下拉框用可见文本选择，例如 `pick @e4 --option "Tourist"`。继续前检查 `verified`。只读链接可用 `click @e4 --new-tab` 跳过网页点击处理器，查看实际网址和导航警告。

新版扩展对 `eval` 中直接调用并等待返回的 `fetch()` 允许 25 秒，旧版可能在 8 秒后停止等待。间接调用或更长的任务从一开始就用 `eval --background`。超时不会取消请求。

用 `wait --fn "document.readyState === 'complete'" --timeout 60000` 等待条件成立，最长一分钟。`--observe` 在动作前后分别计时（`AGENT_BROWSER_OBSERVE_CAPTURE_MS`，默认 10000 毫秒）。动作后的采集超时，先检查页面再决定是否重试。新页面没有文字时，`read` 会等待渲染（`AGENT_BROWSER_READ_RENDER_MS`，默认 5000 毫秒）。

用 `tab list --all` 查看标签页归属。`done` 后直接执行 `tab list` 可以查看会话结束状态，不会新开标签页。`viewport` 回读尺寸不符时可检查浏览器缩放比例。`extract` 的 CSS 选择器没有匹配项时返回零行。

用 `chrome-use diag pages --measure --json` 按归属查看已测页面的 JavaScript 堆、测量覆盖数和 macOS 内存压力。未测页面显示未知，堆大小只反映渲染进程的一部分内存。

使用扩展 0.5.119 和 CLI 1.5.318 后，自动维护只休眠可核验且未接手的后台代理标签，默认要求会话已结束且闲置满 30 分钟。返回时 Chrome 会重新加载，页内临时状态可能丢失。启动会话前设置 `AGENT_BROWSER_GROUP_CLEANUP_MS=0` 可关闭此行为。显式关闭命令和手动 `tabs cleanup` 仍会关页。

用 `chrome-use tabs sleep preview` 检查同窗口完整网址相同的重复页，`apply` 执行一次，`on` 和 `off` 开关当前配置每 5 分钟一次的检查。每次最多检查 12 个闲置满一小时的候选页，始终保留一份已加载页面。跳过活动、固定、有声、已分组、受保护、可编辑和缺少网站权限的页面。重复 `open` 可以复用当前会话已加载的同网址后台文档，需要独立副本时用 `--new-tab`。

如果能从 Monaco 模块中找到与目标编辑器对应的 API，`fill` 会使用原生输入并验证同一个实时 model（`engine: monaco-native`）；`get value` 也会直接读取该 model，不执行复制或粘贴。这条路径不使用系统剪贴板。Monaco 0.52 压缩 AMD 加载器在全局 API 被移除后保留的已完成模块导出，也可使用这条路径。发现过程只在限定范围内读取模块表，不调用加载器、模块工厂或访问器，不加载模块，也不发起请求。插入前必须验证原生全选已覆盖整个实时 model。model 被替换、焦点丢失、选区不完整或回读不匹配时会报错，输入后不会再通过剪贴板重试。无法找到精确对应的 model API 时，`fill` 和 `get value` 默认在访问剪贴板前拒绝操作。只有用户接受临时改变系统剪贴板后，才在这一次命令中加 `--allow-clipboard-fallback`。该选项仅支持这两个命令，不会持久保存，也不会在原生输入或 model 验证失败后启用回退。实际使用回退时会警告：比较与恢复不是原子操作，可能覆盖同时写入剪贴板的新内容。Monaco 剪贴板回退将事务状态保存在私有闭包中；操作结束、初始化失败或文档仍存活时的 60 秒租约到期都会移除临时监听器。备份使用独立 Blob 构造的剪贴板项，因为浏览器返回的 ClipboardItem 可能在写入后失效。备份为空或不可读时，在暂存前拒绝操作。继续输入和恢复前都会比较内容；内容改变或归属不确定时停止操作。恢复后读取验证结果。仅能备份 Web Clipboard API 暴露的格式，无法保留应用原生元数据。即使编辑器已改变，恢复失败仍报错。执行上下文丢失可能阻止恢复，比较与写入也不是原子操作；请避免同时使用剪贴板。

该选项应放在必填文本或选择器之后，作为最后一个选项；`--` 结束编辑器选项解析，必填文本本身等于这个选项名时仍按原文填写。剪贴板的动作策略和确认要求仍然生效。批准不会越过拒绝规则，扩展持有的站点请求仍需用户在扩展中作出决定。 文档、输入和剪贴板操作的批准绑定原有会话持有的目标及新核实的 HTTP(S) renderer securityOrigin；来源缺失或不透明时拒绝。显式 HTTP(S) 导航绑定原目标（若有）及不可变目的地址，可从 about:blank 或冷启动获批。 既有 `tab new` API 支持 HTTP(S) 或默认 about:blank，`window new` 仍只创建其已声明的 about:blank 目标。这两个创建命令绑定动作和目的地址，批准后创建新的会话目标。window 的非空白地址会被拒绝；打开地址请用 `tab new <https-url>`。原来没有持有目标，或带 `--new-tab` 时，始终创建新的会话目标，保留审批期间出现的页面。导航指定目标时，先用 `chrome-use tab <target>` 选中它；显式目标与实际活动目标不一致时拒绝批准。JavaScript URL 和页内 SPA 操作仍需核实文档来源。`read <http(s) URL>` 绑定原地址和参数，不受浏览器出现或消失影响。 显式 HTTP 读取地址不触发标签页路由或强制接管；没有地址的 read 仍按当前文档核实批准。 HTTP 资源使用 `read` 分类，没有浏览器时也会检查文件中的站点域规则。字段策略检查使用目标自己的引用和 iframe 会话；上下文缺失或不可读时，在输入前拒绝。

跨站导航或重新连接后，页面读取使用当前文档。重建私有读取环境时，如果页面持续跳转，命令会明确失败；请重新观察页面再操作。

`chrome-use mobile serve --bind IP:17345` 在指定 IP 不可用时按 1–60 秒指数退避等待，保持原监听地址，监听成功后才报告就绪。换网后需更新 `--bind` 和手机连接地址，不会自动改为监听所有网卡。其他监听错误仍立即报错。

自定义下拉框会先即时滚入视口，再用真实指针事件打开。字段自己的输入框被隐藏或遮住时（比如 react-select），`pick` 改点外面的控件框；所有指针路径都被遮住时改用键盘（ArrowDown 打开、方向键移到选项、Enter 确认），并从控件显示的值读回结果。对自定义下拉框只选一个值时，`select` 走同一个 `pick`。`pick` 未确认选中时返回 `verified: false` 和警告。页面及容器滚动使用即时移动，避免 CSS 平滑滚动在后台标签页停滞；位置未变化时返回 `scrolled: false` 和警告。

等待条件超时本身不能判断浏览器是否断线。`wait --text` 按区分大小写的子串匹配，需使用页面实际文案；所需回执已经出现时，不要重复等待。

`scrollintoview` 的整个类人滚轮阶段有 10 秒上限，包含目标查找和等待 CDP 回应。该阶段卡住或报错时直接停止，不再接着发直接滚动。若已尝试输入，则返回 `action_outcome_unknown`，因为 Chrome 可能仍在处理原操作，重试前应先查看页面。只有滚轮阶段正常结束但没能到达目标时，才可使用原有的直接滚动回退；它另有 15 秒上限。

`read --filter` 按字面文本匹配，忽略 ASCII 大小写，不支持正则；优先返回匹配标题及其子章节，否则按正文内容筛选章节。可先用 `read --outline` 找标题。`snapshot --filter` 则支持正则。读取选项见 `read --help`。

`debugger_access_denied` 会尽可能列出浏览器范围内的候选扩展名称和 ID。先确认哪个扩展向被阻挡的标签页注入了框架，再禁用它；候选列表不能证明原因。

快照仍被阻挡时，`data.extensionFrameCleanup` 会说明本次是否清理、结果如何。保留当前表单，请用户关闭可见的扩展菜单，或只在这个网站隐藏填充提示，再在原会话执行 `snapshot -i`。报错还会写出还能怎么办：没加 `--clear-extension-frames` 时提示这个选项；清理缺少站点访问权限或清理后仍被阻挡时，提示不需要这个 profile 登录状态的步骤可以放到单独的隔离浏览器里做（`chrome-use --session <新会话名> --launch open <url>`，没有扩展也没有 cookie）。

动态表单的 ref 身份核验被拒绝时，返回 `code: "stale_ref"`、`retryable: false`，不会发送输入。重新执行 `snapshot -i`，使用当前弹窗中的 ref，或唯一且稳定的 CSS／语义定位器。保留身份核验，不要改用 DOM 点击绕过真实输入。遇到 `debugger_access_denied` 时，先关闭可见的自动填充菜单或保存登录信息提示条；隐藏标签页不一定能关闭提示条。候选扩展查询失败时仍保留原始访问拒绝错误。

## 设备模拟

`tab list --all --owner self` 在只读查询时也会列出已认领的标签页，前提是浏览器和目标 ID 均与本会话的认领记录匹配。若 daemon 要求审批，CLI 和 MCP 会先返回 `confirmation_id` 等审批信息，等待审批时不返回标签列表。

`set device "iPhone 13"` 使用 390 × 844 CSS 视口、3× 缩放和 iOS 15 用户代理。
`set device off`（别名 `reset`、`none`，也可写 `device off`）清除当前标签页的设备尺寸、
用户代理和触摸模拟覆盖，新标签页也不再继承模拟的用户代理。
用户代理恢复浏览器默认值，不恢复此前的 `--user-agent` 或 `set useragent` 值；显式无头启动会保留已有的用户代理兼容处理。
复位后会读取真实视口尺寸，不调整 Chrome 窗口大小；中途失败会说明已清除了哪些覆盖。
relay 需要扩展 0.5.98+，成功复位后会忘记旧尺寸覆盖，空闲重连时不会重新套用手机视口。
`viewport reset` 只清尺寸覆盖，保留用户代理设置。

## 上传与站点适配器

发布器来源与封面核对：`wechat-channels/publish` 仍由内置 OpenCLI 提供，没有被移除。OpenCLI 1.8.8 还提供小红书图文发布，但不是视频发布；其 TikTok 清单没有上传／发布命令。用 `site info` 查看当前命令及来源。内置视频号、抖音视频发布器现在默认经过 chrome-use 的 `--cover-mode review` 检查，未明确选择封面时不会调用适配器，返回 `code: "cover_selection_required"`、`retryable: false`。视频号可以用 `--manual true` 或 `--draft true` 准备表单而不自动发布；`--cover-mode keep` 明确接受上游平台选出的封面，不承诺保留之前表单里手选的封面。抖音原有的 `--cover <image>` 继续可用，`--cover-mode upload` 必须同时提供图片。不支持的封面参数、AI／指定帧模式会明确拒绝，不再静默忽略。额外添加的 OpenCLI 来源保留自己的参数定义。已声明接入的原生适配器支持本地截帧；修改已发布作品封面仍未实现。

适配器的 `file.setOn(element)` 现在与普通 `upload` 共用原生／relay 上传路径。Chrome 明确返回 `Not allowed` 时改走字节流，不添加输入框标记；目标不是文件输入框时先拒绝。其他原生错误返回 `action_outcome_unknown`，不会重放未确认的上传。结果报告实际文件数量，并保留输入框已清空／消费的警告；文件送达后仍须由适配器核对预览或业务状态。

文件对象通过 `elementRelayUpload: true` 声明元素目标可使用 relay 安全上传路径。适配器可在操作前检查该能力，不必猜测 CLI 版本。

声明 `coverFrame` 的原生适配器支持 `--cover-mode frame:1.5 --cover-video ./clip.mp4 --cover-output ./cover-1.5.png`。CLI 在浏览器操作前通过 FFmpeg 截取明确时间点，保留一个新的 PNG，再走适配器原有图片上传与预览核验；不会覆盖文件。找不到对应帧会失败；近黑、近纯色帧返回 `cover_frame_review_required`。先查看已保存图片，再选其他时间，或明确传 `--allow-dark-cover true` 并使用新的输出路径。这只是像素启发式检查，不是质量评价。抖音会用同一帧分别裁剪横、竖封面，上传后仍须核对两张预览及最终选择。本地截帧不触发平台 AI，也不操作平台时间轴。OpenCLI 发布器仍保留原有预检，不因此获得截帧能力；自定义适配器需明确声明接入，已有参数定义保持不变。已有作品改封面仍需单独接入和验收。
