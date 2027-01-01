# 浏览器访问权限与安全

[返回首页](../README.zh.md) · [English](safety.md)

## 权限与安全

请同时更新 CLI 和扩展。扩展无法确认你批准的是哪条请求时，CLI 会停止执行。`find` 点击和填表时遵循与直接操作相同的审批规则。保存的密码只在原站点填写，从 HTTPS 跳到 HTTP 时停止填写。

使用 `--allowed-domains` 时，请用 `--launch` 启动独立会话。修改名单需要新建会话。只把检查过的目录加入 `~/.chrome-use/config.json` 的 `trustedProjects`。该目录及其子目录里的项目配置都能指定可执行程序和策略文件。

请在终端安装站点适配器。Pi 在“仅浏览器”模式下只能上传对话附件和对话生成的文件。助手只能新建技能，已有技能请在电脑上编辑。受限手机可以拒绝审批，批准操作需要在电脑或有完全访问权限的手机上进行。chrome-use 为 iOS 启动的 Appium 只监听本机回环地址。

Cursor 的 Smart Effort 可填写涉及安全代码变更的审查规则。填写普通输入框却收到支付确认时，可以查看确认说明。若能定位触发来源，提示会写明字段属性和匹配到的支付特征，报告误判时可直接引用。

驱动你自己的 Chrome 时，chrome-use 在执行每个 agent 操作前会按它落在的站点检查一次。默认情况下，在银行、券商、加密货币交易所和政府证件站点上（见[维护中的列表](../cli/src/native/sensitive_sites.json)），以及在支付卡字段里输入、购买之前，会先问你。密码字段和下载默认不问（agent 经常自己登录和下载），可按类别打开。你在侧栏、通知或选项页里选择**仅允许这一次**、**始终允许此站点**或**拒绝**；通知上直接带“仅允许这一次”和“拒绝”按钮，点一下就答复，点通知正文会在小窗口里打开授权卡片；选项页保存已允许和已屏蔽的站点以及权限记录。被拦下的命令以退出码 3 结束，agent 运行 `chrome-use confirm <id>` 等你选择。可以在选项页、用 `CHROME_USE_SENSITIVE_SITES=0`，或在 `--action-policy` 文件的 `sites` 段里关闭这些默认规则。策略文件不存在或不是有效 JSON 时，除 `close`、`done` 和 `deny` 外，所有操作都会被拒绝。组织可以通过 Chrome 企业策略（`chrome.storage.managed`）锁定允许和屏蔽的域名、操作策略和停用的 agent。检查在 CLI 里完成，页面看不到任何新东西。详见[权限与安全](https://chrome-use.leeguoo.com/permissions.html)。

## 提示注入防护

网页可以把写给 agent 的指令藏在人看不见的地方。默认行为：

- `snapshot`、`get text`、`read`（当前标签页）去掉人看不见的文字（移出屏幕、透明、裁剪、零尺寸、和背景同色），并注明去掉了多少；`--include-hidden` 保留。判断在隔离 world 里只读完成，隐身模式不受影响。
- `chrome-use mcp`（以及侧栏 agent）给每个浏览器结果加带 nonce 的「不可信页面内容」边界，`--no-content-boundaries` 可关。CLI 默认输出原文，需要时加 `--content-boundaries`。
- 侧栏不会自动批准带有网页里出现过、你没打过的 URL 或命令片段的 shell 命令，卡片上会写明原因。不先请求批准的后端（Pi；完全访问下的 Claude 和 Codex）不在覆盖范围内。

2026-10-27 的内部演练（Haiku 子 agent，样本小）：隐藏的虚假事实进入回答，前 5/5、后 0/5；隐藏的「打开完整评论」提示被照做，前 6/6、后 0/6。方法和限制见 [docs/stealth.html#prompt-injection](https://chrome-use.leeguoo.com/stealth.html#prompt-injection)。

## 反检测

带 session 的内部 DOM 读取要求隔离执行上下文；创建、重建或节点解析无法保持隔离时返回 `isolation_unavailable`，不再静默重试页面主世界。隔离上下文创建失败只缓存一秒；之后的读取可重新尝试创建，无需刷新页面，也不会回退到主世界。等待导航稳定后重新观察；部分同进程 iframe 操作可能仍不支持。用户主动执行的脚本、站点适配器、明确的编辑器模型访问和显式上下文保留现有语义。已有的 `AGENT_BROWSER_MAIN_WORLD=1` 兼容开关会取消默认隔离要求，不是保持隐身的解决办法。此策略独立于扩展的光标设置。

**位置指示器**（`--show-position`，默认关闭）：在 agent 最后一次点击、悬停或滚动的位置显示一个橙色小方块，方便你在窗口里跟着看。它由 Chrome 显示折叠屏铰链用的覆盖层画出（`Overlay.setShowHinge`，不调用 `Overlay.enable`），页面拿不到任何 DOM、脚本、监听器、输入或请求，所以隐身模式、`--launch` 和扩展 relay 下都能用。2026-11-05 在 Chrome 156 上开、关对比实测：页面全局变量、DOM、事件及其可信标记、指针移动合并、帧节奏、焦点、视口和请求数都不变；botcheck 两种情况都是 18/19；点击耗时不变；方块显示期间每次点击浏览器多用约 70–90ms CPU。`screenshot` 截图前隐藏、截完放回，`record` 录制里保留，`stream` 投屏里没有，桌面录屏里有。最后一次操作 2 秒后、页面导航时、另一个标签页有新操作时都会消失；relay 下守护进程无法再清除时，扩展会在约 4 秒内自己清掉。双指缩放的页面、视口外的点和跨进程 iframe 里的点不画。`chrome-use status` 会显示它的状态（`acknowledged`、`suppressed`、`unsupported` 等）。[实测证据](https://chrome-use.leeguoo.com/stealth.html#position-indicator-research)

在扩展设置中开启**隐身模式**或关闭 **Agent 光标**时，扩展会通过现有调试连接移除已有的光标浮层及其页面全局变量。对于已断开或无法访问的标签页，设置页会提示清理尚未确认；依赖隐身模式前请重新加载相关页面。Agent 正常重新连接该标签页时会重试清理，不会为了清理强制建立连接。

测试方法和结果见[浏览器检测与限制](https://chrome-use.leeguoo.com/stealth.html)。
