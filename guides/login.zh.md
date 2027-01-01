# 登录与凭据

[返回首页](../README.zh.md) · [English](login.md)

保存和使用登录凭据请看[登录指南](https://chrome-use.leeguoo.com/login-auth.html)。

## 用 Bitwarden 登录

建议使用 bitwarden-use 0.13.0 或更新版本，避免通过环境变量传递密码库内容。

打开网站登录页后运行 `chrome-use auth login --bwu`。多个账号匹配时，先用上次在这个主机上登录成功的那个，
其次用名字正好是站点主机名、或是它登录 iframe 主机名的那个（App Store Connect 的登录框是 `idmsa.apple.com`
的 iframe）；都没有时用 `--item <id|name>` 选一个。在 `--launch` 浏览器中加 `--passkey` 只用 passkey
登录（需 bitwarden-use 0.9.0+），不读取密码、TOTP 或自定义字段。扩展 relay
暂不支持 passkey：passkey-only 登录立即报错，普通登录继续走密码/TOTP。仅支持签名计数器为 0 的同步型 passkey；非零计数器需要写回密码库，当前会拒绝。
临时 WebAuthn 验证器在尝试结束后移除。页面拦截会拒绝普通 passkey 注册调用，
但预先保存的原始函数引用可绕过它。检测到意外注册或无法确认清理时，命令报错。
环境不支持 WebAuthn 时，普通登录继续走密码流程；passkey-only 登录报错。

只有网站真的接受了才算登录成功：提交后 `auth login --bwu` 会等登录表单从页面上消失，返回
`signedIn: true` 和 `evidence`（看到了什么）；等不到就报 `the sign-in was not confirmed: …`，
并说明页面现在是什么样。表单消失后落到验证页（地址路径里有 `verify`、`challenge`、`checkpoint`、
`captcha`、`2fa` 或 `mfa`，比如手机验证）也算没确认，会写出落到的地址。认不出用户名框时，只在密码框旁边找文本框，不会填进站内搜索框。它会确认回车键确实到了页面上，没到就改点表单的登录按钮。

密码还留在登录页上时，可能把它读回来的命令会报 `login_guard: …`：页面脚本（`eval`、`site`）、`--reveal-values`、`expect value`、`pdf`、原始 HTML、`value` 属性（包括 `input[value^=a]` 这样的选择器）、`network request` 详情、导出 HAR 和 CDP 地址。密码框显示圆点时 `screenshot` 照常能用，页面把密码显示成明文时才拒绝；录屏和实时画面会跳过登录这一段。`snapshot`、`click`、`fill`、`wait` 照常能用，但所有输入框的值都会遮住。密码框消失后自动解除。网站没接受登录时，先清空密码框（`clear <ref>`）或 `reload`。从登录页发出的请求正文不会被记录，直到这个页面被替换或重新载入。这层保护只在当前会话的守护进程里有效，拦不住另外连到浏览器的调试器、登录前就开始的 trace、登录前就在页面里的脚本，也拦不住密码框消失后仍把密码留在自己脚本里的页面。

默认密码登录会等验证码框出现后再取 TOTP，使用同一个密码库条目和来源继续一次。
每一步都通过 `bwu run --stdin` 读取并记录审计，因此取动态码时可能再次要求授权。值不进环境变量；旧版 bwu 不支持 `--stdin`，仍走环境变量并给出警告，运行 `bwu upgrade` 即可。
已经停在身份验证器验证页时，用 `chrome-use auth login --bwu --totp --item <id|name>`
只取动态码，不重填账号密码，也不执行条目的 `_autotype`。
验证码框可能自动提交，所以 `--totp` 不能与 `--passkey` 或 `--no-submit` 同用。
验证码被拒绝后不会自动重试。

Bitwarden 登录条目的身份验证器字段必须存有 TOTP 设置密钥或 `otpauth://` URI。
只存密码、或保存当前验证码的截图，都不能生成后续验证码。请通过密码库界面迁移设置密钥，
不要把它发进聊天或放进命令参数。短信、邮件和推送确认需要各自的来源。
验证尚未完成时返回 `needs` 和 `next`，不标记 `signedIn`，自动登录也会留在验证页。
只能识别为验证步骤、或最多接收不足六个字符的输入框会保持待验证（`otp: unsupported`），不会自动取码或提交。五字符 Steam 验证也会停在这里，先查看页面再使用显式 `--totp`。
自定义 `_autotype` 保留原有时序，仍在执行前读取全部字段；动态码过期时，先查看页面，
再在身份验证器验证页使用 `--totp`。

| 登录选项 | 作用 |
|---|---|
| `--bwu` | 使用当前网站的密码库账号（bwu 0.7.0+） |
| `--item <id\|name>` | 选择一个匹配的账号 |
| `--totp` | 只填写并提交当前 TOTP 验证，不读取密码 |
| `--passkey` | 在 `--launch` 浏览器中用密码库 passkey 登录 |
| `--no-submit` | 只填不提交，跳过 TOTP 和 passkey 验证器；不能与 `--passkey` 或 `--totp` 同用 |
| `--check` | 什么都不填：说出登录框在哪（`origin`、`frame`）、会用哪条登录（`item`、`name`），有几条时列出 `candidates` |
| `--origin <origin>` | 标签页还在这个来源、登录框不在别的来源的框架里，才继续 |
| `--frame <origin>` | 和 `--origin` 一起用：登录框在这个来源的框架里，照 `--check` 说的填 |

```bash
chrome-use open https://github.com/login
chrome-use auth login --bwu --item github.com
chrome-use --session passkey-demo --launch open https://github.com/login
chrome-use --session passkey-demo --launch auth login --bwu --item github.com --passkey
chrome-use --session passkey-demo --launch snapshot -i
```

## 用 1Password 登录

`chrome-use auth login --1password` 用 1Password 做同样的事：选账号的规则、`--item`、`--totp`、`--no-submit`、登录后再取动态码、确认登录成功，都和 `--bwu` 一样。它直接调用 PATH 里的官方 1Password 命令行 `op`：

- `op item list --categories Login --format json` 列出登录条目（不含值），chrome-use 留下网址属于当前网站的那些。
- `op inject` 经管道取出 `op://<库>/<条目>/username`、`…/password`，要验证码时再取 `…/one-time password?attribute=otp`。负责填写的子进程从标准输入拿到值。值不进参数，也不进环境变量（同一用户的其他程序能读到环境变量）。

`op` 照常登录：经 1Password App（可能弹窗确认），或用 `OP_SERVICE_ACCOUNT_TOKEN`。登录前不读取条目，所以 `_autotype` 只有 Bitwarden 支持；条目没有一次性密码字段时，会停在验证码那一步。1Password 不能交出 passkey，`--passkey` 只能配 `--bwu`。每个主机上次登录成功的条目记在 `~/.chrome-use/1password-items.json`，和 Bitwarden 的分开。

登录墙和错误提示里用哪个密码管理器：先看 `AGENT_BROWSER_PASSWORD_MANAGER=bwu|1password`，再看写了管理器名的 `AGENT_BROWSER_AUTO_LOGIN`，再看 `~/.chrome-use/config.json` 里的 `"auth": {"passwordManager": "1password"}` 和写了管理器名的 `auth.autoLogin`，都没有就用 Bitwarden。写了 `--bwu` 或 `--1password` 时总是用写明的那个。

命令落到登录页，或者 `site` 适配器发现站点没登录（返回 `loginRequired: true`，或运行失败且请求拿到过 HTTP 401）时，会输出 `login wall: …`，`--json` 里带 `loginWall`。
某个站点第一次遇到登录墙时，chrome-use 会问要不要用密码库登录：这次登录、以后这个站点都自动登录、不登录也不再问（终端里直接提问；agent 调用时 `loginWall.ask` 里给出问题和每个选项对应的命令，由 agent 转问你）。选了「以后都自动登录」后会自己登录，并把没登录的适配器命令重跑一次。`chrome-use auth autologin status` 查看，`auth autologin off <host>` 撤销。
扫码登录在手机确认后又要求一次「安全验证」扫码时（小红书会在登录框上叠一个 Security Verification / 安全验证弹窗和新二维码，底下的登录框仍显示「请在手机上确认」），每条命令都会提示 `login verification: …`（`--json` 里是 `loginVerification`，二维码在 `qrSrc`）：把这个二维码交给用户扫，扫完之前不要 reload 或打开别的页面。这期间自动登录和 `site` 的登录墙也不会跳转。

登录后检查是否到达已认证的目标页面。passkey assertion 只说明 Chrome 签了请求，
不能证明网站接受了它。详见[登录与凭证](https://chrome-use.leeguoo.com/login-auth.html)。
