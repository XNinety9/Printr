#!/usr/bin/env bash
# Laboratoire du jumelage, entièrement en local : deux instances, un ntfy local, aucune imprimante.
#
#   scripts/labo-jumelage.sh           les scénarios s'enchaînent et sont vérifiés
#   scripts/labo-jumelage.sh --garder  laisse tourner les deux instances, encore jumelées, pour l'appli
#
# « Maison » (http://127.0.0.1:8320, papier 512 points, en français) et « Chez Sophie »
# (http://127.0.0.1:8321, papier 576 points, en anglais) se jumellent par ntfy, puis :
#   1. jumelage : invitation, demande, même code de contrôle des deux côtés, acceptation
#   2. un ticket envoyé           → imprimé chez Sophie, en anglais, « printed » chez Maison
#   3. un gros ticket             → passe en pièce jointe, imprimé
#   4. validation demandée        → attend chez Sophie, imprimé une fois validé
#   5. heures calmes              → attend chez Sophie, imprimé quand elles finissent
#   6. Sophie éteinte             → le ticket est renvoyé, et sort à son retour
#   7. Maison mise en pause       → refusé, et l'historique de Maison le dit
#   8. aperçu pour Sophie         → à la largeur de son papier
#   9. réponse par un petit mot   → les deux historiques disent à quel ticket elle répond
#  10. planification vers Sophie  → construite à l'heure, imprimée chez elle
#  11. fin du jumelage            → les deux côtés l'oublient
# Les délais de renvoi passent des minutes aux secondes (PRINTR_PAIRING_LAB=1). Rien n'est
# imprimé : les tickets vont dans des fichiers. Aucun appel à Claude.
set -euo pipefail
cd "$(dirname "$0")/.."
unset INVOCATION_ID ANTHROPIC_API_KEY

KEEP=0
[ "${1:-}" = "--garder" ] && KEEP=1
LAB=$(mktemp -d)
NTFY_PORT=2587
NTFY="http://127.0.0.1:$NTFY_PORT"
declare -A PORT=([maison]=8320 [sophie]=8321)
declare -A ADMIN=([maison]=Pierre [sophie]=Sophie)
declare -A PIDS=()

if [ -t 1 ]; then
  B=$'\e[1m' D=$'\e[2m' R=$'\e[0m' GREEN=$'\e[32m' RED=$'\e[31m' ORANGE=$'\e[38;5;208m'
else
  B='' D='' R='' GREEN='' RED='' ORANGE=''
fi

cleanup() {
  for pid in "${PIDS[@]}"; do kill "$pid" 2>/dev/null || true; done
  [ -n "${NTFY_PID:-}" ] && kill "$NTFY_PID" 2>/dev/null
  pkill -P $$ 2>/dev/null || true
  rm -rf "$LAB"
}
trap cleanup EXIT

step() { printf '\n%s▸ %s%s\n' "$B$ORANGE" "$1" "$R"; }
ok() { printf '  %s✓%s %s\n' "$GREEN" "$R" "$1"; }
fail() {
  printf '  %s✗ %s%s\n' "$RED" "$1" "$R"
  printf '  %sjournaux : %s/*.log%s\n' "$D" "$LAB" "$R"
  for f in "$LAB"/*.log; do printf '\n%s── %s%s\n' "$D" "$(basename "$f")" "$R"; tail -n 15 "$f"; done
  KEEP=0
  exit 1
}

printf '%s▸%s Compilation…' "$B$ORANGE" "$R"
cargo build -q
printf ' %s✓%s\n' "$GREEN" "$R"
BIN=$PWD/target/debug/printr

(exec 3<>"/dev/tcp/127.0.0.1/$NTFY_PORT") 2>/dev/null && fail "le port $NTFY_PORT est déjà pris (un ntfy resté ouvert ?)"
scripts/ntfy-local.sh --port "$NTFY_PORT" --cache 20s --attachments 20s --keepalive 5s >"$LAB/ntfy.log" 2>&1 &
NTFY_PID=$!
curl -s -o /dev/null --retry 30 --retry-connrefused --retry-delay 1 "$NTFY/v1/health" || fail "ntfy ne démarre pas"

# start <instance> : lance (ou relance) une instance, avec ses propres données et son « papier ».
start() {
  local name=$1 lang=fr width=512
  [ "$name" = sophie ] && lang=en width=576
  (
    export PRINTR_DATA_DIR="$LAB/$name" PRINTR_CACHE_DIR="$LAB/$name-cache" PRINTR_LANG=$lang
    export PRINTR_PAPER_WIDTH=$width PRINTR_UPDATE_CHECK=off PRINTR_GLITCH=0 PRINTR_WEB_DIR="$PWD/web"
    export PRINTR_PAIRING_SERVER=$NTFY PRINTR_PAIRING_LAB=1
    exec "$BIN" --dump "$LAB/$name.papier" serve --listen "127.0.0.1:${PORT[$name]}"
  ) >>"$LAB/$name.log" 2>&1 &
  PIDS[$name]=$!
  until curl -s -o /dev/null "http://127.0.0.1:${PORT[$name]}/"; do sleep 0.2; done
}

# api <instance> <méthode> <chemin> [corps] : appel en tant qu'administrateur, réponse JSON.
api() {
  local name=$1 jar="$LAB/$1.jar" base="http://127.0.0.1:${PORT[$1]}"
  if [ ! -s "$jar" ]; then
    local id
    id=$(curl -s "$base/api/users" | python3 -c "import json,sys; print([u['id'] for u in json.load(sys.stdin) if u['name']=='${ADMIN[$name]}'][0])")
    curl -s -c "$jar" -X POST "$base/api/login" -H 'Content-Type: application/json' \
      -d "{\"user_id\":\"$id\",\"password\":\"labo1234\"}" >/dev/null
  fi
  curl -s -b "$jar" -X "$2" "$base$3" -H 'Content-Type: application/json' ${4:+-d "$4"}
}

# jq-like : json <expression python sur d> (lit stdin)
json() { python3 -c "import json,sys; d=json.load(sys.stdin); print($1)"; }

# wait_for <description> <secondes> <commande…> : attend que la commande réussisse.
wait_for() {
  local what=$1 seconds=$2
  shift 2
  local end=$((SECONDS + seconds))
  until "$@" >/dev/null 2>&1; do
    [ $SECONDS -ge $end ] && fail "$what (au bout de $seconds s)"
    sleep 1
  done
}

# État du dernier ticket envoyé par Maison à Sophie, d'après l'historique de Maison.
sent_status() {
  api maison GET /api/history | json "next((e['pairing'].get('status') or '-') for e in d if e.get('pairing',{}).get('sent')) if any(e.get('pairing',{}).get('sent') for e in d) else '-'"
}
sent_status_is() { [ "$(sent_status)" = "$1" ]; }
paper_has() { grep -qa -- "$2" "$LAB/$1.papier" 2>/dev/null; }

for name in maison sophie; do
  mkdir -p "$LAB/$name"
  echo labo1234 | PRINTR_DATA_DIR="$LAB/$name" "$BIN" -q user add "${ADMIN[$name]}"
  start "$name"
done

step "1. Jumelage"
api maison PUT /api/pairing/name '{"name":"Maison"}' | json "d['ok']" >/dev/null || fail "nom de Maison"
api sophie PUT /api/pairing/name '{"name":"Chez Sophie"}' | json "d['ok']" >/dev/null || fail "nom de Sophie"
CODE=$(api maison POST /api/pairing/invitations | json "d['code']") || fail "invitation"
ok "invitation de Maison : ${CODE:0:24}…"
CHECK_B=$(api sophie POST /api/pairing/join "{\"code\":\"$CODE\"}" | json "d['check']") || fail "Sophie n'accepte pas le code"
ok "Sophie utilise l'invitation, code de contrôle $CHECK_B"
has_request() { [ "$(api maison GET /api/pairing | json "len(d['requests'])")" -gt 0 ]; }
wait_for "la demande de Sophie n'arrive pas chez Maison" 30 has_request
REQ=$(api maison GET /api/pairing | json "d['requests'][0]")
CHECK_A=$(echo "$REQ" | python3 -c "import ast,sys; print(ast.literal_eval(sys.stdin.read())['check'])")
INV=$(echo "$REQ" | python3 -c "import ast,sys; print(ast.literal_eval(sys.stdin.read())['invitation'])")
FP=$(echo "$REQ" | python3 -c "import ast,sys; print(ast.literal_eval(sys.stdin.read())['fingerprint'])")
[ "$CHECK_A" = "$CHECK_B" ] || fail "codes de contrôle différents : $CHECK_A / $CHECK_B"
ok "demande reçue chez Maison, même code ($CHECK_A)"
api maison POST "/api/pairing/requests/$INV/$FP/accept" | json "d['ok']" >/dev/null || fail "acceptation"
paired() { [ "$(api sophie GET /api/pairing | json "len(d['peers'])")" = 1 ]; }
wait_for "Sophie ne reçoit pas l'acceptation" 30 paired
SOPHIE=$(api maison GET /api/pairing | json "d['peers'][0]['id']")
MAISON=$(api sophie GET /api/pairing | json "d['peers'][0]['id']")
[ "$(api maison GET /api/pairing | json "d['peers'][0]['caps']['paper_dots']")" = 576 ] || fail "Maison ne connaît pas la largeur de Sophie"
ok "jumelés : Maison connaît le papier de Sophie (576 points, $(api maison GET /api/pairing | json "d['peers'][0]['caps']['lang']"))"

send() { # send <libellé> <blocs JSON>
  api maison POST "/api/pairing/peers/$SOPHIE/print" "{\"label\":\"$1\",\"ticket\":{\"blocks\":$2}}"
}

step "2. Un ticket"
send "Coucou" '[{"type":"title","text":"Coucou Sophie"},{"type":"text","text":"Un petit mot de la maison."}]' | json "d['ok']" >/dev/null || fail "envoi"
wait_for "le ticket ne sort pas chez Sophie" 30 paper_has sophie "Un petit mot de la maison."
ok "imprimé chez Sophie"
wait_for "Maison n'apprend pas qu'il est imprimé" 30 sent_status_is printed
ok "Maison le voit imprimé"
BY=$(api sophie GET /api/history | json "d[0]['by']")
[ "$BY" = "Pierre (Maison)" ] || fail "historique de Sophie : « $BY »"
ok "historique de Sophie : « $BY »"

step "3. Un gros ticket, en pièce jointe"
BIG=$(python3 -c "import random,string; random.seed(4); print(''.join(random.choice(string.ascii_letters) for _ in range(6000)))")
send "Gros" "[{\"type\":\"text\",\"text\":\"debut-gros $BIG fin-gros\"}]" | json "d['ok']" >/dev/null || fail "envoi du gros ticket"
wait_for "le gros ticket ne sort pas" 40 paper_has sophie "fin-gros"
ok "imprimé (enveloppe de plus de 3 900 octets)"

step "4. Validation demandée"
api sophie PUT "/api/pairing/peers/$MAISON" '{"rules":{"approval":true}}' | json "d['ok']" >/dev/null || fail "règle de validation"
send "À valider" '[{"type":"text","text":"ticket-a-valider"}]' >/dev/null
waiting() { [ "$(api sophie GET /api/pairing | json "len(d['inbox'])")" = 1 ]; }
wait_for "le ticket n'attend pas chez Sophie" 30 waiting
wait_for "Maison ne le voit pas en attente" 30 sent_status_is awaiting_approval
paper_has sophie "ticket-a-valider" && fail "imprimé sans validation"
ok "en attente chez Sophie, et Maison le sait"
HELD=$(api sophie GET /api/pairing | json "d['inbox'][0]['id']")
api sophie POST "/api/pairing/inbox/$HELD/approve" | json "d['ok']" >/dev/null || fail "validation"
wait_for "le ticket validé ne sort pas" 20 paper_has sophie "ticket-a-valider"
wait_for "Maison ne le voit pas imprimé" 30 sent_status_is printed
ok "validé, imprimé"
api sophie PUT "/api/pairing/peers/$MAISON" '{"rules":{}}' >/dev/null

step "5. Heures calmes"
# De la minute précédente à la suivante : au moins 15 s pour que le ticket arrive pendant, et elles
# finissent avant une minute.
[ "$(date +%-S)" -gt 45 ] && sleep $((61 - $(date +%-S)))
QUIET_TO=$(date -d '+1 min' +%H:%M)
api sophie PUT "/api/pairing/peers/$MAISON" "{\"rules\":{\"quiet_from\":\"$(date -d '-1 min' +%H:%M)\",\"quiet_to\":\"$QUIET_TO\"}}" \
  | json "d['ok']" >/dev/null || fail "heures calmes"
send "La nuit" '[{"type":"text","text":"ticket-heures-calmes"}]' >/dev/null
wait_for "le ticket n'attend pas chez Sophie" 15 waiting
wait_for "Maison ne le voit pas en attente" 30 sent_status_is held
paper_has sophie "ticket-heures-calmes" && fail "imprimé pendant les heures calmes"
ok "en attente jusqu'à $QUIET_TO, et Maison le sait"
wait_for "le ticket ne sort pas à la fin des heures calmes" 90 paper_has sophie "ticket-heures-calmes"
wait_for "Maison ne le voit pas imprimé" 30 sent_status_is printed
ok "imprimé à la fin des heures calmes"
api sophie PUT "/api/pairing/peers/$MAISON" '{"rules":{}}' >/dev/null

step "6. Sophie éteinte"
kill "${PIDS[sophie]}"
wait "${PIDS[sophie]}" 2>/dev/null || true
send "Pendant l'absence" '[{"type":"text","text":"ticket-pendant-absence"}]' >/dev/null
ok "Sophie éteinte, ticket envoyé ; ntfy ne le garde que 20 s"
sleep 35
start sophie
ok "Sophie rallumée au bout de 35 s"
wait_for "le ticket n'arrive pas après le retour de Sophie" 120 paper_has sophie "ticket-pendant-absence"
wait_for "Maison ne le voit pas imprimé" 30 sent_status_is printed
ok "renvoyé par Maison, imprimé au retour de Sophie"

step "7. Maison en pause"
api sophie PUT "/api/pairing/peers/$MAISON" '{"rules":{"paused":true}}' | json "d['ok']" >/dev/null || fail "pause"
send "Refusé" '[{"type":"text","text":"ticket-refuse"}]' >/dev/null
wait_for "Maison ne voit pas le refus" 30 sent_status_is refused
paper_has sophie "ticket-refuse" && fail "imprimé malgré la pause"
ERR=$(api maison GET /api/history | json "next(e['errors'][0] for e in d if e.get('pairing',{}).get('sent'))")
ok "refusé : « $ERR »"
api sophie PUT "/api/pairing/peers/$MAISON" '{"rules":{}}' >/dev/null

step "8. Aperçu pour Sophie"
TICKET='{"blocks":[{"type":"text","text":"apercu"}]}'
DOTS=$(api maison POST /api/preview "{\"ticket\":$TICKET}" | json "d['paper_dots']")
[ "$DOTS" = 512 ] || fail "aperçu d'ici : $DOTS points"
DOTS=$(api maison POST /api/preview "{\"ticket\":$TICKET,\"peer\":\"$SOPHIE\"}" | json "d['paper_dots']")
[ "$DOTS" = 576 ] || fail "aperçu pour Sophie : $DOTS points"
ok "512 points ici, 576 pour Sophie"

step "9. Réponse par un petit mot"
COUCOU=$(api sophie GET /api/history | json "next(e['pairing']['message'] for e in d if e.get('pairing') and not e['pairing']['sent'] and e['label']=='Coucou')") \
  || fail "Sophie ne retrouve pas le ticket « Coucou »"
api sophie POST "/api/pairing/peers/$MAISON/print" \
  "{\"label\":\"Merci\",\"reply_to\":\"$COUCOU\",\"ticket\":{\"blocks\":[{\"type\":\"text\",\"text\":\"merci-pour-le-coucou\"}]}}" \
  | json "d['ok']" >/dev/null || fail "réponse de Sophie"
wait_for "la réponse ne sort pas chez Maison" 30 paper_has maison "merci-pour-le-coucou"
REPLY=$(api maison GET /api/history | json "next(e['pairing'].get('reply_to') for e in d if e['label']=='Merci')")
[ "$REPLY" = Coucou ] || fail "Maison ne sait pas à quoi elle répond : « $REPLY »"
REPLY=$(api sophie GET /api/history | json "next(e['pairing'].get('reply_to') for e in d if e['label']=='Merci')")
[ "$REPLY" = Coucou ] || fail "Sophie ne sait pas à quoi elle a répondu : « $REPLY »"
ok "imprimée chez Maison, « en réponse à Coucou » des deux côtés"

step "10. Planification vers Sophie"
api maison POST /api/presets "{\"name\":\"Bonjour planifié\",\"ticket\":{\"blocks\":[{\"type\":\"text\",\"text\":\"ticket-planifie\"}]},\"schedules\":[{\"days\":[$(date +%u)],\"time\":\"$(date +%H:%M)\",\"peer\":\"$SOPHIE\"}]}" \
  | json "d['id']" >/dev/null || fail "planification"
ok "planifié à $(date +%H:%M) vers Sophie"
wait_for "le ticket planifié ne sort pas chez Sophie" 60 paper_has sophie "ticket-planifie"
paper_has maison "ticket-planifie" && fail "imprimé aussi chez Maison"
wait_for "Maison ne le voit pas imprimé" 30 sent_status_is printed
BY=$(api sophie GET /api/history | json "next(e['by'] for e in d if e['label']=='Bonjour planifié')")
[ "$BY" = "Pierre (Maison)" ] || fail "historique de Sophie : « $BY »"
ok "imprimé chez Sophie, au nom de « $BY », et Maison le voit"

if [ $KEEP = 1 ]; then
  printf '\n%s▸ 11. Fin du jumelage%s %s%s%s\n' "$B$ORANGE" "$R" "$D" "(sautée : les deux instances restent jumelées pour l'appli)" "$R"
else
  step "11. Fin du jumelage"
  api maison DELETE "/api/pairing/peers/$SOPHIE" | json "d['ok']" >/dev/null || fail "révocation"
  unpaired() { [ "$(api sophie GET /api/pairing | json "len(d['peers'])")" = 0 ]; }
  wait_for "Sophie n'apprend pas la fin du jumelage" 30 unpaired
  [ "$(api maison GET /api/pairing | json "len(d['peers'])")" = 0 ] || fail "Maison n'a pas oublié Sophie"
  ok "oublié des deux côtés"
fi

printf '\n%s✓ Tous les scénarios sont passés.%s\n' "$B$GREEN" "$R"
if [ $KEEP = 1 ]; then
  cat <<EOF

  ${B}Maison${R}       http://127.0.0.1:${PORT[maison]}   (Pierre, mot de passe labo1234)
  ${B}Chez Sophie${R}  http://127.0.0.1:${PORT[sophie]}   (Sophie, mot de passe labo1234)
  ${D}ntfy${R}         $NTFY
  Ctrl+C pour arrêter (tout est effacé).
EOF
  wait
fi
