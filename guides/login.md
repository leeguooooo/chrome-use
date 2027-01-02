# Login and credentials

[Project home](../README.md) · [简体中文](login.zh.md)

For saved credentials, see [Login & Credentials](https://chrome-use.leeguoo.com/en/login-auth.html).

## Bitwarden login

Use bitwarden-use 0.13.0 or later to keep vault values out of environment variables.

Open the site's login page, then run `chrome-use auth login --bwu`. Among
several matching accounts it uses the one that signed in to that host last time,
else the one named exactly the site's host or its sign-in frame's host (App
Store Connect signs in through an `idmsa.apple.com` iframe); otherwise select
one with `--item <id|name>`. Add `--passkey` to use only a
vault passkey in a `--launch` browser (bitwarden-use 0.9.0+); passwords, TOTP
and custom fields are not read in that mode. On the extension relay, passkeys
are unsupported: passkey-only login fails immediately, while ordinary login
keeps the password/TOTP flow.
Only synced passkeys with signature counter 0 are supported; nonzero counters
need vault write-back and are refused. The temporary WebAuthn authenticator is
removed after the attempt. A temporary page guard blocks ordinary passkey
registration calls; retained native references can bypass it. Unexpected
credential creation or unconfirmed cleanup aborts the command. If WebAuthn
is unavailable, ordinary login keeps the password flow; passkey-only login fails.

A login is reported only when the site took it: after submitting, `auth login
--bwu` waits until the sign-in form is gone from the page and returns
`signedIn: true` with the `evidence`, or fails with `the sign-in was not
confirmed: …` and what the page shows instead. A form that went away onto a
verification page (a URL path with `verify`, `challenge`, `checkpoint`,
`captcha`, `2fa` or `mfa`, such as a phone check) fails the same way, naming
the page. When no field matches a username selector, the broad text-box guess
takes only the one beside the password field, never a site search box. It
checks that its Enter reached
the page; one that did not is replaced by a click on the form's sign-in button.

While the typed password is still in the login page, commands that could read it back fail with `login_guard: …`: page scripts (`eval`, `site`), `--reveal-values`, `expect value`, `pdf`, raw HTML, the `value` attribute (also in a selector such as `input[value^=a]`), `network request` details, HAR export and the CDP address. `screenshot` works while the field shows dots and is refused once the page shows the password in plain text; recordings and the live view skip those moments. `snapshot`, `click`, `fill` and `wait` keep working, with every field value masked. This ends by itself once the field is gone. When the site did not accept the login, empty the password field (`clear <ref>`) or `reload` first. Bodies of requests sent from the login page are not recorded until that page is replaced or reloaded. The guard belongs to this session's daemon: it does not stop another debugger attached to the browser, a trace started before the login, a script that was already in the page, or a page that keeps the password in its own script after the field is gone.

Default password login fetches TOTP only after a code field appears, then continues
once with the same vault item and origin. Each phase uses an audited `bwu run --stdin`,
which keeps the values out of the environment (a bwu without it still uses the
environment and prints a warning: run `bwu upgrade`);
authorization may be requested again for the code. On an existing authenticator
challenge, use `chrome-use auth login --bwu --totp --item <id|name>` to read only
TOTP, without replaying username/password or the item's `_autotype` sequence.
`--totp` cannot be combined with `--passkey` or `--no-submit` because code fields
may submit automatically. Rejected codes are not retried automatically.

The login's authenticator field in Bitwarden must contain the TOTP setup key or
`otpauth://` URI. A saved password or a screenshot of a current code cannot
generate future codes. Migrate the setup key through the vault UI; never paste
it into chat or shell arguments. SMS, email and push approval require their own
source. Pending verification is shown as `needs` + `next`, never `signedIn`;
auto-login leaves that page in place.
Fields that only indicate verification, including inputs limited to fewer than six characters, stay pending
(`otp: unsupported`); no TOTP is fetched or submitted automatically. This also
applies to five-character Steam fields; inspect those before using explicit `--totp`.
Custom `_autotype` sequences retain their
original timing and fetch all fields before the sequence starts. If their code
expires, inspect the page and use `--totp` on its authenticator challenge.

| Login option | Effect |
|---|---|
| `--bwu` | Use the vault account for the current page (bwu 0.7.0+) |
| `--item <id\|name>` | Select one matching account |
| `--totp` | Fill and submit only the current TOTP challenge; read no password |
| `--passkey` | Sign in with a vault passkey in `--launch` mode |
| `--no-submit` | Fill only; skips TOTP and passkey authenticators; incompatible with `--passkey` and `--totp` |
| `--check` | Fill nothing: print where the login form is (`origin`, `frame`) and which login would be used (`item`, `name`), or the `candidates` |
| `--origin <origin>` | Go on only if the tab is still on this origin, and the form is in no frame of another origin |
| `--frame <origin>` | With `--origin`: the form is in a frame of this origin, as `--check` said |

```bash
chrome-use open https://github.com/login
chrome-use auth login --bwu --item github.com
chrome-use --session passkey-demo --launch open https://github.com/login
chrome-use --session passkey-demo --launch auth login --bwu --item github.com --passkey
chrome-use --session passkey-demo --launch snapshot -i
```

Check the authenticated destination after login. A passkey assertion means
Chrome signed the request; it does not establish that the site accepted it.

## 1Password login

`chrome-use auth login --1password` does the same with 1Password: the same
account choice, `--item`, `--totp`, `--no-submit`, deferred TOTP and sign-in
confirmation. It uses the official 1Password CLI, `op`, on PATH:

- `op item list --categories Login --format json` lists the Login items (no
  values); chrome-use keeps those with a website on the page's site.
- `op inject` resolves `op://<vault>/<item>/username`, `…/password` and, for a
  code, `…/one-time password?attribute=otp` over a pipe, and the child that fills
  the page gets the values on its standard input. They are never in arguments or
  in an environment, which other programs of the same user can read.

`op` signs in as usual: through the 1Password app (which may ask for approval),
or with `OP_SERVICE_ACCOUNT_TOKEN`. The item is not read before the login, so
`_autotype` is Bitwarden-only, and an item without a one-time password field
stops at the code step. 1Password cannot hand out passkeys:
`--passkey` needs `--bwu`. The item that signed in to each host is remembered in
`~/.chrome-use/1password-items.json`, apart from Bitwarden's.

## KeyTomo login

Experimental: nobody independent has reviewed it, so
do not use it with real passwords yet.

`chrome-use auth login --keytomo` signs in with what the owner allowed in
KeyTomo, without anyone at the keyboard. The owner allows one item on one
site once, on the Mac or on a paired phone: for this time, for today or from now
on. Until that ends or is taken back, chrome-use may use it there. macOS only,
and only with the app bundle that `install.sh` and Homebrew install: KeyTomo
refuses the bare binary (`AGENT_BROWSER_NO_APP_BUNDLE=1`).

- The daemon asks KeyTomo's local agent itself. The password is never in an
  argument, an environment variable, a child process or a reply. In normal use
  it does not pass through the AI. That is not a promise against a session that
  sets out to steal it: see the limits below.
- The site and the sign-in frame are read from the browser. Only https pages
  count, and `--item <id|name>` picks one of several permissions.
- The password goes only into a new tab that the command opens itself at the
  same address, so no script that ran earlier can reach it. A login box that
  only appears after a click does not work: open an address that shows it. A
  session that used `route`, an init script (`--init-script` and `--enable`
  included) or a debugging address (`get cdp-url`, `inspect`) gets nothing:
  start a new one. So does a browser with its own proxy or executable, ignored
  certificate errors, extra extensions or any `--args` not known to be
  harmless, and one attached over a debugging address. `--bwu` and
  `--1password` do none of this.
- Pages that ask a signed-in user for the password again, or change it, are
  refused. They are recognised by their address, which can miss some.
- A sign-in is tried once. If the site refuses the password, the permission is
  withdrawn until the owner confirms again. After a sign-in that was not
  confirmed, KeyTomo holds the site (`held`): request it again and the owner can say to retry, else it ends after an hour. `--no-submit` counts
  as not confirmed.

`--no-submit` and `--totp` work; `--passkey`, `--check`, `--origin` and `--frame`
do not. `KEYTOMO_TASK` (a UUID)
names the task a sign-in belongs to, `KEYTOMO_PROJECT` the project a permission
was asked for, and `KEYTOMO_CALLER` the name shown in KeyTomo's log. KeyTomo
cannot verify the last two. A refusal reads `keytomo <code>: …` and exits with `keytomo`'s
own status: 10 not set up, 12 not running, 20 no permission, 21 expired,
22 taken back, 23 needs confirming again, 24 another site, 26 used up, 27 held,
40 not possible here.

What it cannot stop: another program that debugs the same browser, a browser
profile folder that was prepared for it, code a script left in the site's
own storage that the site then runs, and whatever a session does on the site
once it is signed in. With `--totp` the code goes into the tab as it is.

Login walls and the hints in errors use one password manager:
`AGENT_BROWSER_PASSWORD_MANAGER=bwu|1password|keytomo`, else an
`AGENT_BROWSER_AUTO_LOGIN` that names one, else `"auth": {"passwordManager":
"1password"}` in `~/.chrome-use/config.json`, else an `auth.autoLogin` that
names one, else Bitwarden. `--bwu`, `--1password` and `--keytomo`
always pick their own.

A command that lands on a sign-in page, or a `site` adapter that finds the site
signed out (`loginRequired: true`, or a failed run after HTTP 401), prints
`login wall: …` and returns `loginWall` in `--json`. The first time for a site
it asks whether to sign in from the vault: this time, always for that site, or
never (a prompt in a terminal; `loginWall.ask` with one command per answer for
an agent, which relays the question to you). `chrome-use auth autologin status`
shows the decisions and `auth autologin off <host>` forgets one.
A QR sign-in that stops at a second, security-verification scan (Xiaohongshu
shows a "Security Verification" dialog with a new QR code over the sign-in box,
which still says to confirm on the phone) is reported on every command as
`login verification: …` (`loginVerification` in `--json`, with the QR code as
`qrSrc`): give that code to the user and do not reload or navigate until they
have scanned it. Auto-login and `site` login walls wait for it too.
See [Login & Credentials](https://chrome-use.leeguoo.com/en/login-auth.html).
