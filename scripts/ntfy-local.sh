#!/usr/bin/env bash
# Lance un serveur ntfy local pour essayer le jumelage sans dépenser le quota de ntfy.sh, et pour
# simuler ses limites : messages et pièces jointes gardés quelques minutes seulement.
#   scripts/ntfy-local.sh [--port N] [--cache DURÉE] [--attachments DURÉE] [--keepalive DURÉE]
# Par défaut http://127.0.0.1:2586, messages gardés 12 h et pièces jointes 3 h, comme ntfy.sh.
# Le binaire (version figée, empreinte vérifiée) est gardé dans ~/.cache/printr/.
set -euo pipefail

VERSION=2.37.2
declare -A SHA256=(
  [amd64]=e67f53d7fbed529b83faf3993b584110921ef3567b0ac0b033c6910879a4ffd1
  [arm64]=d440e696755f2032592ba6456995f7a9f04b8c47d288d2e3d2cffbc3d53831f6
)

PORT=2586
CACHE=12h
ATTACHMENTS=3h
KEEPALIVE=45s
while [ $# -gt 0 ]; do
  case "$1" in
    --port) PORT=$2; shift ;;
    --cache) CACHE=$2; shift ;;
    --attachments) ATTACHMENTS=$2; shift ;;
    --keepalive) KEEPALIVE=$2; shift ;;
    -h | --help) sed -n '2,5s/^# \{0,1\}//p' "$0"; exit 0 ;;
    *) echo "option inconnue : $1 (voir --help)" >&2; exit 1 ;;
  esac
  shift
done

if [ -t 1 ]; then
  B=$'\e[1m' D=$'\e[2m' R=$'\e[0m' GREEN=$'\e[32m' ORANGE=$'\e[38;5;208m'
else
  B='' D='' R='' GREEN='' ORANGE=''
fi

case "$(uname -m)" in
  x86_64) ARCH=amd64 ;;
  aarch64 | arm64) ARCH=arm64 ;;
  *) echo "architecture non prise en charge : $(uname -m)" >&2; exit 1 ;;
esac

DIR="${XDG_CACHE_HOME:-$HOME/.cache}/printr/ntfy-$VERSION"
BIN="$DIR/ntfy"
if [ ! -x "$BIN" ]; then
  printf '%s▸%s Téléchargement de ntfy %s…' "$B$ORANGE" "$R" "$VERSION"
  mkdir -p "$DIR"
  ARCHIVE="ntfy_${VERSION}_linux_${ARCH}"
  TMP=$(mktemp -d)
  trap 'rm -rf "$TMP"' EXIT
  curl -fsSL -o "$TMP/ntfy.tar.gz" \
    "https://github.com/binwiederhier/ntfy/releases/download/v$VERSION/$ARCHIVE.tar.gz"
  echo "${SHA256[$ARCH]}  $TMP/ntfy.tar.gz" | sha256sum -c --quiet -
  tar -xzf "$TMP/ntfy.tar.gz" -C "$TMP"
  install -m 755 "$TMP/$ARCHIVE/ntfy" "$BIN"
  rm -rf "$TMP"
  trap - EXIT
  printf ' %s✓%s\n' "$GREEN" "$R"
fi

DATA=$(mktemp -d)
# ntfy tourne derrière un tube : arrêter ce script ne l'arrête pas, donc on l'arrête ici, sinon il
# garderait le port sans plus avoir de dossier de données.
NTFY_PID=
trap '[ -n "$NTFY_PID" ] && kill "$NTFY_PID" 2>/dev/null; rm -rf "$DATA"' EXIT
trap 'exit 130' INT TERM
if (exec 3<>"/dev/tcp/127.0.0.1/$PORT") 2>/dev/null; then
  echo "le port $PORT est déjà pris (un ntfy resté ouvert ?)" >&2
  exit 1
fi
cat >"$DATA/server.yml" <<EOF
base-url: "http://127.0.0.1:$PORT"
listen-http: "127.0.0.1:$PORT"
cache-file: "$DATA/cache.db"
cache-duration: "$CACHE"
attachment-cache-dir: "$DATA/attachments"
attachment-expiry-duration: "$ATTACHMENTS"
attachment-file-size-limit: "2M"
keepalive-interval: "$KEEPALIVE"
manager-interval: "10s"
EOF

printf '%s▸%s ntfy sur %shttp://127.0.0.1:%s%s %s(messages %s, pièces jointes %s ; Ctrl-C pour arrêter)%s\n' \
  "$B$ORANGE" "$R" "$B" "$PORT" "$R" "$D" "$CACHE" "$ATTACHMENTS" "$R"
"$BIN" serve --config "$DATA/server.yml" > >(sed -u "s/^/  ${D}ntfy${R} /") 2>&1 &
NTFY_PID=$!
wait "$NTFY_PID"
