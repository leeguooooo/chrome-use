#!/bin/sh
# chrome-use installer — downloads the prebuilt binary from the
# GitHub Release (no npm, no auth for you or your users).
#
#   curl -fsSL https://raw.githubusercontent.com/leeguooooo/chrome-use/main/install.sh | sh
#
# Env overrides go on `sh`, not `curl`, so the script sees them:
#   curl -fsSL <this url> | AGENT_BROWSER_VERSION=v1.5.188 sh
#   AGENT_BROWSER_VERSION=v1.5.188      pin a specific release tag
#   AGENT_BROWSER_BIN_DIR=/usr/local/bin  install location (auto-detected otherwise)
#   AGENT_BROWSER_NO_APP_BUNDLE=1       macOS: install the bare binary, not ChromeUse.app
set -eu

REPO="leeguooooo/chrome-use"
BIN_NAME="chrome-use"

err() { printf '\033[31merror:\033[0m %s\n' "$1" >&2; exit 1; }
info() { printf '\033[36m==>\033[0m %s\n' "$1" >&2; }

# True only when /dev/tty can actually be opened for read+write. `[ -e /dev/tty ]`
# is not enough: in an agent/CI shell the device node exists but opening it fails
# with "Device not configured", which leaked raw `sh: line N: /dev/tty: Device not
# configured` errors during an otherwise-successful install/upgrade (issue #123).
# Probe the real open in a subshell so a failure is caught, not printed.
have_tty() { (exec 3<>/dev/tty) 2>/dev/null; }

command -v curl >/dev/null 2>&1 || err "curl is required"
command -v tar >/dev/null 2>&1 || err "tar is required"

# --- detect platform -> release asset name -------------------------------
os=$(uname -s)
arch=$(uname -m)
case "$os" in
  Darwin) plat="darwin" ;;
  Linux)  plat="linux" ;;
  *) err "unsupported OS: $os (on Windows, in PowerShell: irm https://raw.githubusercontent.com/${REPO}/main/install.ps1 | iex)" ;;
esac
case "$arch" in
  x86_64|amd64)   cpu="x64" ;;
  arm64|aarch64)  cpu="arm64" ;;
  *) err "unsupported architecture: $arch" ;;
esac

# musl (Alpine etc.) gets the statically-linked Linux build
libc=""
if [ "$plat" = "linux" ] && ! ldd /bin/sh 2>/dev/null | grep -qi 'gnu\|glibc'; then
  if [ -e /lib/ld-musl-x86_64.so.1 ] || [ -e /lib/ld-musl-aarch64.so.1 ]; then
    libc="-musl"
  fi
fi
asset="chrome-use-${plat}${libc}-${cpu}"

# --- resolve release tag --------------------------------------------------
tag="${AGENT_BROWSER_VERSION:-}"
if [ -z "$tag" ]; then
  info "resolving latest release..."
  # Resolve via the releases/latest redirect on the github.com web host, NOT the
  # api.github.com JSON API (which rate-limits unauthenticated callers to 60/hr).
  # github.com/<repo>/releases/latest -> 302 -> github.com/<repo>/releases/tag/<TAG>
  loc=$(curl -fsSLI -o /dev/null -w '%{url_effective}' \
    "https://github.com/${REPO}/releases/latest" 2>/dev/null || true)
  case "$loc" in
    */releases/tag/*) tag="${loc##*/releases/tag/}" ;;
    *) tag="" ;;
  esac
  [ -n "$tag" ] || err "could not resolve latest release (set AGENT_BROWSER_VERSION=vX.Y.Z)"
fi

base="https://github.com/${REPO}/releases/download/${tag}"
tgz_url="${base}/${asset}.tar.gz"
sha_url="${tgz_url}.sha256"

# --- download + verify ----------------------------------------------------
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
info "downloading ${asset} (${tag})..."
curl -fsSL "$tgz_url" -o "$tmp/pkg.tar.gz" \
  || err "download failed: $tgz_url (is asset '${asset}.tar.gz' attached to release ${tag}?)"

if curl -fsSL "$sha_url" -o "$tmp/pkg.sha256" 2>/dev/null; then
  info "verifying checksum..."
  expected=$(awk '
    NR != 1 || length($1) != 64 || $1 ~ /[^0-9a-fA-F]/ {exit 1}
    {print tolower($1)}
    END {if (NR != 1) exit 1}
  ' "$tmp/pkg.sha256") || err "invalid SHA-256 checksum record"
  if command -v shasum >/dev/null 2>&1; then
    result=$(shasum -a 256 "$tmp/pkg.tar.gz") || err "SHA-256 verification failed"
  elif command -v sha256sum >/dev/null 2>&1; then
    result=$(sha256sum "$tmp/pkg.tar.gz") || err "SHA-256 verification failed"
  else
    err "a SHA-256 verifier is required"
  fi
  actual=${result%% *}
  [ -n "$actual" ] && [ "$expected" = "$actual" ] || err "checksum mismatch (expected $expected, got $actual)"
else
  err "cannot download the release checksum; nothing installed"
fi

tar -xzf "$tmp/pkg.tar.gz" -C "$tmp"
[ -f "$tmp/${BIN_NAME}" ] || err "archive did not contain ${BIN_NAME}"
chmod +x "$tmp/${BIN_NAME}"

# --- choose install dir ---------------------------------------------------
bindir="${AGENT_BROWSER_BIN_DIR:-}"
if [ -z "$bindir" ]; then
  if [ -w /usr/local/bin ] 2>/dev/null; then bindir="/usr/local/bin"; else bindir="$HOME/.local/bin"; fi
fi
mkdir -p "$bindir"

# --- install the binary ---------------------------------------------------
# macOS archives also carry ChromeUse.app, the same CLI as a signed app
# bundle. It goes to <prefix>/share/chrome-use and <prefix>/bin/chrome-use
# becomes a symlink into it, so every chrome-use process runs inside the
# bundle: macOS privacy settings (Files and Folders) then list one
# "ChromeUse" with its icon instead of an anonymous entry per binary path.
# Opt out with AGENT_BROWSER_NO_APP_BUNDLE=1.
app=""
appdir="$(dirname "$bindir")/share/chrome-use"
if [ "$plat" = "darwin" ] && [ -z "${AGENT_BROWSER_NO_APP_BUNDLE:-}" ] \
  && [ -x "$tmp/ChromeUse.app/Contents/MacOS/${BIN_NAME}" ] \
  && mkdir -p "$appdir" 2>/dev/null && [ -w "$appdir" ]; then
  app="$appdir/ChromeUse.app"
fi
if [ -n "$app" ]; then
  # Replaced as a whole directory, by renames: a running chrome-use keeps
  # executing the old image, as with the bare binary's `mv`.
  rm -rf "$app.new" "$app".old.* 2>/dev/null || true
  mv "$tmp/ChromeUse.app" "$app.new"
  [ ! -e "$app" ] || mv "$app" "$app.old.$$"
  mv "$app.new" "$app"
  rm -rf "$app.old.$$" 2>/dev/null || true
  ln -sfn "$app/Contents/MacOS/${BIN_NAME}" "$bindir/.${BIN_NAME}.link.$$"
  mv -f "$bindir/.${BIN_NAME}.link.$$" "$bindir/${BIN_NAME}"
  # So System Settings can show the bundle's name and icon.
  lsregister=${LSREGISTER:-/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister}
  [ ! -x "$lsregister" ] || "$lsregister" -f "$app" >/dev/null 2>&1 || true
  info "installed -> ${bindir}/${BIN_NAME} (in ${app})"
else
  mv "$tmp/${BIN_NAME}" "$bindir/${BIN_NAME}"
  # A bundle left by a newer install would otherwise outlive the binary
  # that replaced its symlink.
  [ "$plat" != "darwin" ] || rm -rf "$appdir/ChromeUse.app" 2>/dev/null || true
  info "installed -> ${bindir}/${BIN_NAME}"
fi

"$bindir/${BIN_NAME}" --version || err "the installed CLI could not run"

# --- guided setup: install the Chrome extension + banner preference -----------
# When a real terminal is available (works even under `curl … | sh`, whose stdin
# is the piped script — we borrow /dev/tty), run the guided native-host +
# extension install and ask once whether chrome-use may auto-restart Chrome to
# remove the "started debugging this browser" banner. A failed setup does not
# prevent skill installation, but does make completion
# fail. Skip with AGENT_BROWSER_NO_SETUP=1.
extension_setup_failed=0
if have_tty && [ -z "${AGENT_BROWSER_NO_SETUP:-}" ]; then
  info "setting up the Chrome extension + debugging-banner preference..."
  "$bindir/${BIN_NAME}" extension install < /dev/tty > /dev/tty 2>&1 || extension_setup_failed=1
else
  info "skipped extension setup (no terminal). Run \`${BIN_NAME} extension install\` later."
fi

# --- install and verify the bundled AI agent skill --------------------------
# Current binaries install offline without Node. Preserve the terminal for
# pinned older releases that use skills.sh, but never swallow an install error.
if [ -z "${AGENT_BROWSER_NO_SKILL:-}" ]; then
  if have_tty; then
    "$bindir/${BIN_NAME}" skill install < /dev/tty > /dev/tty 2>&1 || err "agent skill installation failed; rerun ${BIN_NAME} skill install"
  else
    "$bindir/${BIN_NAME}" skill install || err "agent skill installation failed; rerun ${BIN_NAME} skill install"
  fi
else
  info "agent skill installation skipped (AGENT_BROWSER_NO_SKILL is set)."
fi

# --- self-check + first prompt ----------------------------------------------
# One read-only pass so the user sees binary/extension/skill status at a glance,
# then a copy-paste prompt that exercises the whole chain in their agent.
info "self-check..."
info "Installed-file checks do not refresh running native hosts. If Chrome was open during this upgrade, reload the chrome-use extension at chrome://extensions when agent sessions are idle; reconnect alone does not replace the host."
"$bindir/${BIN_NAME}" doctor --quick --offline || err "self-check failed; resolve the doctor failures above"
[ "$extension_setup_failed" -eq 0 ] || err "extension setup failed; rerun ${BIN_NAME} extension install"
printf '\n\033[36m==>\033[0m %s\n\n    %s\n\n' \
  "CLI installation complete. Check the extension status above, then try this in your AI agent:" \
  "Use chrome-use to open https://news.ycombinator.com and tell me the top 3 titles"

case ":$PATH:" in
  *":$bindir:"*) : ;;
  *) printf '\033[33mnote:\033[0m %s is not on your PATH. Add:\n  export PATH="%s:$PATH"\n' "$bindir" "$bindir" >&2 ;;
esac
