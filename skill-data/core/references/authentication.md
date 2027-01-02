# Authentication Patterns

Login flows, session persistence, OAuth, 2FA, and authenticated browsing.

**Related**: [session-management.md](session-management.md) for state persistence details, [SKILL.md](../SKILL.md) for quick start.

## Contents

- [Import Auth from Your Browser](#import-auth-from-your-browser)
- [Credentials & Passkeys from Bitwarden](#credentials--passkeys-from-bitwarden)
- [Credentials from 1Password](#credentials-from-1password)
- [Accounts allowed in KeyTomo](#accounts-allowed-in-keytomo)
- [Persistent Profiles](#persistent-profiles)
- [Session Persistence](#session-persistence)
- [Basic Login Flow](#basic-login-flow)
- [Saving Authentication State](#saving-authentication-state)
- [Restoring Authentication](#restoring-authentication)
- [OAuth / SSO Flows](#oauth--sso-flows)
- [Two-Factor Authentication](#two-factor-authentication)
- [HTTP Basic Auth](#http-basic-auth)
- [Cookie-Based Auth](#cookie-based-auth)
- [Token Refresh Handling](#token-refresh-handling)
- [Security Best Practices](#security-best-practices)

## Ground rules

Reuse an authorized logged-in session first. Follow the user's authorization
and the host's safety rules.

On a login page, `auth login --bwu` uses a Bitwarden account; add `--item`
when several match. In a `--launch` browser, `--passkey` signs in with only
a vault passkey (bwu 0.9.0+); passkeys are unsupported on the extension relay.
`auth login --1password` does the same from 1Password (no passkeys); a
login-wall hint names whichever one the user configured.

Never print secrets or put passwords in shell arguments/history. Use an
authorized vault and stdin, and protect saved state files as credentials.
Do not ask for secrets to be pasted into chat. A successful login requires
reaching the requested authenticated destination, not merely clicking submit.

For a step that actually requires the human, use `session handoff`, explain
the step, and stop driving that session. Run `session resume` only after the
user says they are done. An idle-recovery warning means a launched browser may
have been replaced; inspect state instead of assuming the previous form/login
survived.

Relays without `ABExt.inspectTab` keep the renderer-based `get url` read only when Chrome reports that method unsupported; permission, protected-frame and other failures still fail. Explicit navigation of a missing encoded tab follows only existing Chrome-confirmed replacement/target recovery, rechecks tab grants and still refuses a closed tab.

When an autofill extension frame blocks debugger access, `get url` can still read
Chrome's live record for the exact pinned tab. This is an address-bar diagnostic,
not a renderer-liveness check or proof of sign-in; internal origin checks still read the document. Explicit `open <url>` uses the
browser tab API before attempting debugger recovery, so an old protected frame
or a failed attachment cannot permanently trap navigation. Tab grants still
apply; child-frame or referrer-bearing navigation still needs CDP. No input,
form submission or login is replayed. This restores an explicit exit path; it
does not guarantee that a third-party menu can be closed automatically under
stealth mode. These navigation changes require relay extension 0.5.98+.

## Import Auth from Your Browser

The fastest way to authenticate is to reuse cookies from a Chrome session you are already logged into.

**Step 1: Start Chrome with remote debugging**

```bash
# macOS
"/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" --remote-debugging-port=9222

# Linux
google-chrome --remote-debugging-port=9222

# Windows
"C:\Program Files\Google\Chrome\Application\chrome.exe" --remote-debugging-port=9222
```

Log in to your target site(s) in this Chrome window as you normally would.

> **Security note:** `--remote-debugging-port` exposes full browser control on localhost. Any local process can connect and read cookies, execute JS, etc. Only use on trusted machines and close Chrome when done.

**Step 2: Grab the auth state**

```bash
# Auto-discover the running Chrome and save its cookies + localStorage
chrome-use --auto-connect state save ./my-auth.json
```

**Step 3: Reuse in automation**

```bash
# Load auth at launch
chrome-use --state ./my-auth.json open https://app.example.com/dashboard

# Or load into an existing session
chrome-use state load ./my-auth.json
chrome-use open https://app.example.com/dashboard
```

This works for any site, including those with complex OAuth flows, SSO, or 2FA -- as long as Chrome already has valid session cookies.

> **Security note:** State files contain session tokens in plaintext. Add them to `.gitignore`, delete when no longer needed, and set `AGENT_BROWSER_ENCRYPTION_KEY` for encryption at rest. See [Security Best Practices](#security-best-practices).

**Tip:** Combine with `--session-name` so the imported auth auto-persists across restarts:

```bash
chrome-use --session-name myapp state load ./my-auth.json
# From now on, state is auto-saved/restored for "myapp"
```

## Credentials & Passkeys from Bitwarden

When you need an actual username/password (or passkey) rather than a reused
cookie, the sibling tool [`bitwarden-use`](https://github.com/leeguooooo/bitwarden-use)
(`bwu`) reads them out of a Bitwarden/Vaultwarden vault, so an agent can log in
with credentials, not just OAuth.

### One command: `auth login --bwu` (bwu 0.7.0+)

On a login page, this logs in with the vault account for that site:

```bash
chrome-use open https://github.com/login
chrome-use auth login --bwu                 # the only vault login for this site
chrome-use auth login --bwu --item <id>     # one of several; the error lists them
chrome-use auth login --bwu --no-submit     # fill only, press nothing
chrome-use auth login --bwu --check         # fill nothing: say origin, frame, item, name
chrome-use auth login --bwu --item <id> --origin <origin> [--frame <origin>]   # only where --check said
chrome-use auth login --bwu --passkey       # sign in with the vault passkey
chrome-use auth login --bwu --totp --item <id> # only the current authenticator challenge
```

- **Picking the account.** It asks `bwu login --domain <page> --list`, which
  sees masked entries only (names and folders, not URIs). One match is used.
  bwu matches by registrable domain, so `app.example.com` also lists every
  other `*.example.com` login. Among several it uses, in order: the item that
  signed in to this host last time (recorded only when the site was seen to
  take the login, by id only, in `~/.chrome-use/bwu-items.json`); the one item named exactly the
  page's host; the one item named exactly the host of the page's sign-in
  frame (App Store Connect signs in through an `idmsa.apple.com` iframe). It
  says which and why on stderr, even with `--json`. Otherwise all are listed,
  those named for the page, its sign-in frame or its site first, then most
  recently used, each with an `--item` to pass back (an id, or a name in any
  case). Ask the user when it is unclear which account they mean; an item it
  cannot tell apart is never picked.
- **Values never pass through you.** chrome-use runs itself again under
  `bwu run --stdin`, which logs the read and writes the values to that child's
  standard input only. An older bwu puts them in its environment instead, and a
  warning says so: tell the user to run `bwu upgrade`. Each phase may ask the user for Touch ID (not for items in a
  `reveal_folders` folder); a user who set `bwu config set require_touch_id
  false` has chosen unattended runs, and it does not ask at all. The response
  names which steps were filled, never the values.
- **The page.** It fills the tab it is on (a tab this session opened or
  adopted) and stops if the page moves to another origin. Default steps:
  username, password, Enter. A password field that appears only after the
  username was sent (one field per page) is waited for. A one-time-code field
  that appears after submitting gets the item's TOTP, and so does a page that
  asks only for the code (run it again there, e.g. after choosing "use your
  authenticator app"). A site that submits the code by itself is fine.
- **The password stays out of reach.** While the typed password is still in the login page, commands that could read it back fail with `login_guard: …`: page scripts (`eval`, `site`), `--reveal-values`, `expect value`, `pdf`, raw HTML, the `value` attribute (also in a selector such as `input[value^=a]`), `network request` details, HAR export and the CDP address. `screenshot` works while the field shows dots and is refused once the page shows the password in plain text; recordings and the live view skip those moments. `snapshot`, `click`, `fill` and `wait` keep working, with every field value masked. This ends by itself once the field is gone. When the site did not accept the login, empty the password field (`clear <ref>`) or `reload` first. Bodies of requests sent from the login page are not recorded until that page is replaced or reloaded. The guard belongs to this session's daemon: it does not stop another debugger attached to the browser, a trace started before the login, a script that was already in the page, or a page that keeps the password in its own script after the field is gone.

Default password login fetches TOTP only after a code field appears, then continues
once with the same vault item and origin. Each phase uses an audited `bwu run --stdin`;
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

- **Unusual logins.** Give the vault item a custom field `_autotype` with steps
  separated by `:`. Use `username`, `password`, `totp`, `tab`, `enter`,
  `delay` (1 s), or another custom field's name, which is typed into the
  focused field. Example: `username:enter:delay:password:enter`. It is the same
  syntax as rofi-rbw's.
- **Passkeys (bwu 0.9.0+).** When the vault item has a passkey for the site,
  a temporary virtual authenticator holds it while the page asks for one
  (Chrome's own WebAuthn, so the site's ceremony is real), and is removed when
  the command ends. In the default flow it is installed only after the
  password was submitted and the next page asks for a passkey or security
  key; the page's "Use passkey" / "Sign in with a passkey" button is pressed
  if needed (never one that adds or registers a passkey). While the
  authenticator exists, an ordinary `navigator.credentials.create` call on
  the page is refused, so a page cannot register a passkey with it by
  accident; this is a guard against mistakes, not isolation (a script that
  kept the original function can bypass it). An unexpected registration, or
  a cleanup that cannot be confirmed, is reported as an error. Where WebAuthn is unavailable it falls back to the
  one-time code. `auth login --bwu --passkey` signs in with the passkey alone
  (no password is read). Passkeys work in a `--launch` browser only: on your
  own Chrome (the extension relay) the page's request does not reach
  chrome-use's authenticator, so `--passkey` refuses there and the default flow
  reports `"passkey": "unsupported"` and uses the password and code as before.
  The site sees the vault's signature counter, 0 for a synced passkey, the
  same as the Bitwarden extension. A passkey that keeps a non-zero counter is
  refused (its new count would have to be written back to the vault). A site
  that refuses the passkey is reported with its message.
- `--no-submit` fills only: no passkey and no one-time code (sites submit a
  code on its last digit).
- Result: `{"item", "filled": [...], "submitted", "submittedWith", "signedIn", "evidence", "otp": "deferred" | "filled" | "not asked" | "unsupported" | "none", "passkey": "used" | "not asked" | "unsupported" | "unavailable" | "none", "url"}`.
- **Success means the site took it.** After submitting, it watches the page
  until the sign-in form is gone from a loaded page (read twice in a row) and
  reports `signedIn: true` with that `evidence` (e.g. "the sign-in form is gone
  and the tab left the sign-in page for …/my.html"). When the form is still
  there after about 12 s it fails with `the sign-in was not confirmed: …`,
  quoting the page's own message when it shows one; a page it cannot read is
  a failure too. A form that went away onto a verification page (a URL path
  with `verify`, `challenge`, `checkpoint`, `captcha`, `2fa` or `mfa`, such as
  a phone check) and still on it after those 12 s fails with `the sign-in was
  not confirmed`, naming that page: the code it wants comes from the user. A
  check that moves on by itself to the signed-in page within that time is a
  sign-in (`signedIn: true`). Pressing a key is never reported as a login.
- **The username guess stays beside the password.** When no field matches a
  username selector, the broad guess (`input[type=text]`) takes only a text
  box before the password field in that field's own form or dialog, and
  nothing when that holds none (a site that remembers the account). Outside a
  form or dialog it looks only a few containers up, never page-wide, so a site
  search box is never filled with the username.
- **The Enter is checked.** The page records whether the Enter arrived. On a
  background tab of your own Chrome (extension relay) the key can be accepted
  by Chrome and never reach the page; then nothing was submitted, and the
  form's sign-in button is clicked instead
  (`submittedWith: "button (the Enter key did not reach the page)"`). A tab
  that detached under the key (`Detached while handling command`) is judged
  by what the page shows afterwards, not reported as an unknown outcome.

### Login walls

When a command leaves the tab on a site's sign-in page instead of the page
asked for (an expired session bounced `open`, `reload`, `back` or a click to
`/login?redirect_uri=…`), chrome-use says so once per host per session: a
`login wall: <host> redirected to its sign-in page; …` line on stderr and
`loginWall: {url, returnTo, host, hint}` in the JSON data. Detection reads the URL first
(sign-in paths and hosts, a `redirect_uri` / `return_to` / `next` / `continue`
parameter pointing back, or a bounce from another page of the same site) and
checks the page for a visible password or username field when the URL alone
is not conclusive, so a page that only links to a login is not flagged.

**Whether to sign in is the user's decision, per site.** When nothing is
decided for the host yet, the wall carries a question:

```
login wall: zentao.example.com needs a sign-in. Ask the user: "zentao.example.com needs you to sign in. Should chrome-use sign in with your Bitwarden login for zentao.example.com? (1) yes, this time  (2) yes, and always … without asking  (3) no, and don't ask again …"
  once:   chrome-use --session s open https://zentao.example.com/login && chrome-use --session s auth login --bwu  (then run the command again)
  always: chrome-use auth autologin always zentao.example.com  (then run the command again)
  never:  chrome-use auth autologin never zentao.example.com
Ask the user which one; do not choose for them, and never choose "always" yourself.
```

and `loginWall.ask: {question, options: [{choice, label, command, then}],
instruction}` in JSON. **Relay `question` to the user as is, run the command
for their answer, and never pick an option yourself**, least of all `always`:
it signs in to that site from their vault from now on without asking. A
person running chrome-use in a terminal is prompted directly instead.

With `always` stored for the host, the wall runs the `auth login --bwu` flow
by itself with the vault login for the site, chosen as `auth login --bwu`
chooses without `--item` (several it cannot tell apart are reported, never
guessed), returns to `returnTo`, and reports `loginWall.autoLogin: {ok, item,
error, returnedTo}`; a signed-out site adapter is then run once more. With
`never` the wall is only reported. It handles a one-time code exactly as
`auth login --bwu` does and nothing more.

```bash
chrome-use auth autologin status              # decisions, and anything overriding them
chrome-use auth autologin always <host>       # sign in to <host> without asking
chrome-use auth autologin always --all        # every site
chrome-use auth autologin never <host>        # don't sign in, don't ask
chrome-use auth autologin off <host>|--all    # forget: ask again next time
```

Decisions live in `~/.chrome-use/autologin.json`, per host so that agreeing
for one site does not sign in to every site. `AGENT_BROWSER_AUTO_LOGIN`
overrides them all (`bwu`/`1password`/`keytomo`/`always`, `ask`, or anything else for
never), and the older `"auth": {"autoLogin": "bwu"}` in
`~/.chrome-use/config.json` still counts as `always --all` for hosts without a
decision of their own. Which password manager a wall signs in with, and which
flag its hint and `ask` commands name: `AGENT_BROWSER_PASSWORD_MANAGER=bwu|1password|keytomo`,
else an `AGENT_BROWSER_AUTO_LOGIN` that names one, else `"auth":
{"passwordManager": "1password"}` in `config.json`, else an `auth.autoLogin`
that names one, else Bitwarden.

A site adapter that finds the site signed out (`chrome-use site …`) reports
the same kind of wall: `login wall: <host> is not signed in (site …)` and
`loginWall` with `source: "site"` and the `loginUrl` to open before `auth
login --bwu`. With `always` for the host it opens that page, signs in and runs
the adapter once more. See `core/site-adapters`.

### QR sign-in waiting on a security verification

Some QR sign-ins ask for a second scan after the phone confirmed the first.
On Xiaohongshu (www.xiaohongshu.com) the QR status poll
(`/api/sns/web/v1/login/qrcode/status`) answers HTTP 471 and a "Security
Verification" (安全验证) dialog with a new QR code, valid for about a minute,
appears over the page. The sign-in box under it (`.login-container`) still
says 「扫码成功 / 请在手机上确认」, so reading only that box makes it look as if
the phone's confirmation never arrived. It did; the site is waiting for the
second scan.

chrome-use reports it on every command while it is pending, reads included:
`login verification: <host> is waiting for a second QR scan …` as the
command's warning, and `loginVerification: {host, evidence, title, text,
qrSrc, hint}` in the JSON data (`evidence` is `dialog`, or `http471` when only
the status poll showed it). Then:

1. Show the user that QR code: `chrome-use screenshot` of the page, or the
   image in `loginVerification.qrSrc` (a data URL or an image URL). Ask them to
   scan it with the site's app on a phone that is already signed in.
2. Until they say they have, do not `reload`, `open` another page, run `auth
   login`, or retry the sign-in: each throws the verification away and the
   sign-in starts over. Auto-login and `site` login walls are held back while
   it is pending (a `site` command fails with the same `login verification:`
   line and opens nothing).
3. After the scan, check that the sign-in went through (for example the
   `site xiaohongshu/me` adapter, or a `snapshot`). A code that expired needs
   a new sign-in from the start.

### Single fields

```bash
# install once
curl -fsSL https://raw.githubusercontent.com/leeguooooo/bitwarden-use/main/install.sh | sh

# username and password for an item, straight from the vault into the fields.
# `bwu run` logs every read and hands the values only to the child process:
# they are never arguments, never printed, and never in the transcript. It
# asks for Touch ID first unless the item is in a reveal folder or the user
# turned confirmation off (`require_touch_id false`).
bwu run --env CU_USER='github.com#username' -- chrome-use fill @e2 --from-env CU_USER
bwu run --env CU_PW='github.com#password' -- chrome-use fill @e3 --from-env CU_PW

# a one-time code
bwu run --env CU_OTP='github.com#totp' -- chrome-use fill @e4 --from-env CU_OTP

# passkey private key for sites that take a FIDO2/WebAuthn passkey
bwu fido2 get
```

A value from `--from-env` is treated as a secret whatever the field looks like:
results and errors show `<filled N chars>`, never the value. Prefer it over
`bwu get … | chrome-use fill … --stdin`, which skips the confirmation step and
leaves the value one stray `echo` away from the transcript.

Bitwarden's own inline menu (the dropdown next to a focused login field) is an
extension frame chrome-use cannot click; while it is open Chrome blocks the tab
for debugger commands. chrome-use closes it and carries on by itself: for a
tab in front, and for a background tab in your own window (where agent tabs
open), by activating a blank tab in its agent window, which leaves your window,
the tab you are on and the focus alone. That window is kept minimized for the
session: the first time it appears for about a second while it minimizes,
later times nothing shows (an agent window that already holds other agent
tabs, `--window dedicated`, is used as it is). Only a tab you are looking at in
your own window is left to you (press Escape there). `auth login` also takes
the cursor out of each field it filled, so the menu usually closes before it
gets in the way. Filling through `bwu run` does not need that menu at all.

This pairs with the local auth vault (`chrome-use auth`) above: keep credentials
in Bitwarden, pull them at login time, and never put a password in shell history.

## Credentials from 1Password

`auth login --1password` is `auth login --bwu` with the values coming from
1Password: the same account choice (`--item`, the item remembered per host in
`~/.chrome-use/1password-items.json`, the one named for the host), `--totp`,
`--no-submit`, deferred TOTP and the same `signedIn` check (no `_autotype`:
the item is not read before the login). No `--passkey`: 1Password cannot hand a passkey out,
so passkey sign-ins stay with `--bwu`.

```bash
chrome-use auth login --1password                 # the only 1Password login for this site
chrome-use auth login --1password --item <id>     # one of several; the error lists them
chrome-use auth login --1password --totp --item <id>
```

It uses the official `op` CLI on PATH: `op item list --categories Login`
(no values; chrome-use keeps the items with a website on the page's site),
then `op inject`, which resolves `op://<vault>/<item>/username`, `…/password`
and `…/one-time password?attribute=otp` over a pipe to the child that fills
the page. Unless `op` runs with `OP_SERVICE_ACCOUNT_TOKEN`, an
approval in the 1Password app may appear on the user's Mac; wait for it rather
than retrying, and tell the user if it times out. An item without a one-time
password field stops at the code step.

## Accounts allowed in KeyTomo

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

On 20, 21, 22, 23 or 27 run `keytomo grant request` and carry on with other work
until the owner answers; do not retry on 26.
Never look for the password another way.

What it cannot stop: another program that debugs the same browser, a browser
profile folder that was prepared for it, code a script left in the site's
own storage that the site then runs, and whatever a session does on the site
once it is signed in. With `--totp` the code goes into the tab as it is.

## Persistent Profiles

Use `--profile` to point chrome-use at a Chrome user data directory. This persists everything (cookies, IndexedDB, service workers, cache) across browser restarts without explicit save/load:

```bash
# First run: login once
chrome-use --profile ~/.myapp-profile open https://app.example.com/login
# ... complete login flow ...

# All subsequent runs: already authenticated
chrome-use --profile ~/.myapp-profile open https://app.example.com/dashboard
```

Use different paths for different projects or test users:

```bash
chrome-use --profile ~/.profiles/admin open https://app.example.com
chrome-use --profile ~/.profiles/viewer open https://app.example.com
```

Or set via environment variable:

```bash
export AGENT_BROWSER_PROFILE=~/.myapp-profile
chrome-use open https://app.example.com/dashboard
```

## Session Persistence

Use `--session-name` to auto-save and restore cookies + localStorage by name, without managing files:

```bash
# Auto-saves state on close, auto-restores on next launch
chrome-use --session-name twitter open https://twitter.com
# ... login flow ...
chrome-use close  # state saved to ~/.chrome-use/sessions/

# Next time: state is automatically restored
chrome-use --session-name twitter open https://twitter.com
```

Encrypt state at rest:

```bash
export AGENT_BROWSER_ENCRYPTION_KEY=$(openssl rand -hex 32)
chrome-use --session-name secure open https://app.example.com
```

## Basic Login Flow

```bash
# Navigate to login page
chrome-use open https://app.example.com/login
chrome-use wait --load networkidle

# Get form elements
chrome-use snapshot -i
# Output: @e1 [input type="email"], @e2 [input type="password"], @e3 [button] "Sign In"

# Fill credentials
chrome-use fill @e1 "user@example.com"
chrome-use fill @e2 "password123"

# Submit
chrome-use click @e3
chrome-use wait --load networkidle

# Verify login succeeded
chrome-use get url  # Should be dashboard, not login
```

## Saving Authentication State

After logging in, save state for reuse:

```bash
# Login first (see above)
chrome-use open https://app.example.com/login
chrome-use snapshot -i
chrome-use fill @e1 "user@example.com"
chrome-use fill @e2 "password123"
chrome-use click @e3
chrome-use wait --url "**/dashboard"

# Save authenticated state
chrome-use state save ./auth-state.json
```

## Restoring Authentication

Skip login by loading saved state:

```bash
# Load saved auth state
chrome-use state load ./auth-state.json

# Navigate directly to protected page
chrome-use open https://app.example.com/dashboard

# Verify authenticated
chrome-use snapshot -i
```

## OAuth / SSO Flows

For OAuth redirects:

```bash
# Start OAuth flow
chrome-use open https://app.example.com/auth/google

# Handle redirects automatically
chrome-use wait --url "**/accounts.google.com**"
chrome-use snapshot -i

# Fill Google credentials
chrome-use fill @e1 "user@gmail.com"
chrome-use click @e2  # Next button
chrome-use wait 2000
chrome-use snapshot -i
chrome-use fill @e3 "password"
chrome-use click @e4  # Sign in

# Wait for redirect back
chrome-use wait --url "**/app.example.com**"
chrome-use state save ./oauth-state.json
```

## Two-Factor Authentication

Handle 2FA with manual intervention:

```bash
# Login with credentials
chrome-use open https://app.example.com/login --headed  # Show browser
chrome-use snapshot -i
chrome-use fill @e1 "user@example.com"
chrome-use fill @e2 "password123"
chrome-use click @e3

# Wait for user to complete 2FA manually
echo "Complete 2FA in the browser window..."
chrome-use wait --url "**/dashboard" --timeout 120000

# Save state after 2FA
chrome-use state save ./2fa-state.json
```

## HTTP Basic Auth

For sites using HTTP Basic Authentication:

```bash
# Set credentials before navigation
chrome-use set credentials username password

# Navigate to protected resource
chrome-use open https://protected.example.com/api
```

## Cookie-Based Auth

Manually set authentication cookies:

```bash
# Set auth cookie
chrome-use cookies set session_token "abc123xyz"

# Navigate to protected page
chrome-use open https://app.example.com/dashboard
```

## Token Refresh Handling

For sessions with expiring tokens:

```bash
#!/bin/bash
# Wrapper that handles token refresh

STATE_FILE="./auth-state.json"

# Try loading existing state
if [[ -f "$STATE_FILE" ]]; then
    chrome-use state load "$STATE_FILE"
    chrome-use open https://app.example.com/dashboard

    # Check if session is still valid
    URL=$(chrome-use get url)
    if [[ "$URL" == *"/login"* ]]; then
        echo "Session expired, re-authenticating..."
        # Perform fresh login
        chrome-use snapshot -i
        chrome-use fill @e1 "$USERNAME"
        chrome-use fill @e2 "$PASSWORD"
        chrome-use click @e3
        chrome-use wait --url "**/dashboard"
        chrome-use state save "$STATE_FILE"
    fi
else
    # First-time login
    chrome-use open https://app.example.com/login
    # ... login flow ...
fi
```

## Security Best Practices

1. **Never commit state files** - They contain session tokens
   ```bash
   echo "*.auth-state.json" >> .gitignore
   ```

2. **Use environment variables for credentials**
   ```bash
   chrome-use fill @e1 "$APP_USERNAME"
   chrome-use fill @e2 "$APP_PASSWORD"
   ```

3. **Clean up after automation**
   ```bash
   chrome-use cookies clear --domain <site>   # only that site; --all --yes clears the whole browser
   rm -f ./auth-state.json
   ```

4. **Use short-lived sessions for CI/CD**
   ```bash
   # Don't persist state in CI
   chrome-use open https://app.example.com/login
   # ... login and perform actions ...
   chrome-use close  # Session ends, nothing persisted
   ```

## Auth vault

Credentials in shell history are a leak. For anything sensitive, use the
auth vault (see the security guidance above):

```bash
chrome-use auth save my-app --url https://app.example.com/login \
  --username user@example.com --password-stdin
# (type password, Ctrl+D)

chrome-use auth login my-app    # fills + clicks, waits for form
chrome-use auth login my-app --no-navigate  # fill the login page already open (same origin only)
```

`auth login` fills only a form on the site of the saved URL. When that URL leads to
another site, it stops with nothing filled: tell the user where it led. Save the
credential for the other site only if the user says they sign in there.

**Log in autonomously first — this is the default and the goal.** chrome-use is
built to log in *by itself*: pull credentials from the auth vault or Bitwarden
(`bwu get … | chrome-use fill … --stdin`), read TOTP/2FA codes, drive OAuth, and
persist the session (`state save` / `--session-name`) so later runs start already
logged in. Do NOT hand a login to the human just because it has a password or a
2FA step — solve it. See the login patterns above and [session-management.md](session-management.md).

For a CAPTCHA, load `core/captcha`: inspect its current type, try an ordinary
slider solver or screenshot-guided ordered clicks, verify, and continue the
authorized login. A loaded vendor script is not proof that a person is needed.

**`session handoff` is a rare escape hatch, NOT how you log in.** Reach for it
*only* when a step is genuinely impossible for the agent — an image/behavioral
captcha you can't solve, an SMS/authenticator code you have no access to, a
hardware-key tap, a bank's "approve on your phone" prompt. Try autonomously
first; hand off only as a last resort:

```bash
# last resort: tell the user exactly what to do, then hand off AND wait —
# run this in the background (Claude Code: run_in_background) so you are woken
# the moment it returns; don't end your turn waiting for the user to type.
chrome-use session handoff --until-url "**/dashboard" --timeout 15m
```

`--until-url <pat>` / `--until-text <t>` / `--until-gone <sel>` is you
declaring up front what "done" looks like; when it holds, the command takes the
session back (exit 0) and prints URL/title before → after plus a fresh
snapshot, so you continue from the new page instead of stale refs. Pick a
condition that only the *finished* state meets — not an intermediate OAuth hop
or the 2FA page that follows the password page. When you can't name one, use a
bare `--wait`: it ends when the user clicks **Done** in the chrome-use side
panel on that tab or runs `chrome-use session done` (tell them so). Add
`--note "<what to do>"` and the side panel shows it on the handoff card next to
the Done button. `--until-change` returns as soon as the page moved and settled but leaves
the session with the user (exit 2) — look, then wait again or `session resume`
once they confirm. A timeout also exits 2 with the session still theirs; re-run
`session handoff --wait` to keep waiting (the before/after baseline is kept).

While handed off, **any browser-driving command on that session is refused**
(loud error with the exact `session resume` line), so the agent can't fight the
user for the tab. It's **zero-impact until you call `handoff`** — the agent owns
and drives every session by default, autonomous login included. Check state with
`chrome-use session status`; `chrome-use session list` shows every session's owner.
Never call `session resume` on your own to grab control back — wait for the user
(`handoff --wait` resumes for you once its condition holds or they run `session done`).
A handed-off session is also **never reaped by the idle timer** — the window the
human is working in stays open however long they take.
