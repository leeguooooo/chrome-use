#!/bin/sh
set -eu
repo=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/bin"
cat > "$work/bin/curl" <<'CURL'
#!/bin/sh
case "$2" in
  *.sha256)
    case "$MODE" in
      missing) exit 22 ;;
      wrong) echo bad > "$4" ;;
      good) shasum -a 256 "${4%/*}/pkg.tar.gz" > "$4" ;;
    esac ;;
  *) echo fixture > "$4" ;;
esac
CURL
cat > "$work/bin/tar" <<'TAR'
#!/bin/sh
touch "$MARKER"
exit 1
TAR
chmod +x "$work/bin/"*
export MARKER="$work/reached-tar" AGENT_BROWSER_VERSION=v0.0.0 PATH="$work/bin:$PATH"
for MODE in wrong missing good; do
  export MODE
  sh "$repo/install.sh" >"$work/log" 2>&1 && exit 1
  if [ "$MODE" = good ]; then test -e "$MARKER"; else test ! -e "$MARKER"; fi
  echo "pass: $MODE"
done
