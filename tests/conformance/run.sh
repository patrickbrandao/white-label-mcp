#!/usr/bin/env bash
# Conformidade MCP: roda a suíte oficial, com versão fixada em package-lock.json,
# contra o servidor com a pasta content/ (specs/010, RF-05 a RF-07).
#
# Uso: tests/conformance/run.sh [--url <url>] [versão do MCP]...
#
# Sem versão, testa todas as que a suíte cobre, cada uma nos modos único e vários
# do servidor. As execuções rodam em paralelo, cada uma com seu servidor.
# `--url` testa um servidor que já está no ar, como o de uma imagem, em vez de
# compilar e iniciar um. O modo é o dele, e as versões rodam uma de cada vez,
# porque as tools da suíte alteram a pasta que elas dividem.
#
# Os cenários não aplicáveis ao produto ficam em exceptions.json. O detalhe de
# cada verificação e os logs vão para target/conformance/<versão>/<modo>/.
#
# Compatível com o bash 3.2 do macOS.
set -euo pipefail
cd "$(dirname "$0")/../.."
# shellcheck source=scripts/env.sh
. scripts/env.sh

HERE=tests/conformance
OUTPUT=target/conformance
ALL_VERSIONS="2025-03-26 2025-06-18 2025-11-25 2026-07-28"

die() {
  echo "ERRO: $*" >&2
  exit 1
}

URL=""
VERSIONS=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --url)
      [ "$#" -gt 1 ] || die "--url exige um valor"
      URL=$2
      shift
      ;;
    *)
      case " $VERSIONS " in *" $1 "*) die "versão repetida: $1" ;; esac
      case " $ALL_VERSIONS " in
        *" $1 "*) VERSIONS="$VERSIONS $1" ;;
        *) die "versão desconhecida: $1. Use: $ALL_VERSIONS" ;;
      esac
      ;;
  esac
  shift
done
[ -n "$VERSIONS" ] || VERSIONS=$ALL_VERSIONS

command -v npm >/dev/null 2>&1 || die "ferramenta ausente: Node.js 20 ou mais novo"

# --- Preparação --------------------------------------------------------------

RUN_PIDS=() # execuções em andamento; vazio nas que já terminaram
WORK=$(mktemp -d)
cleanup() {
  local pid
  for pid in ${RUN_PIDS[@]+"${RUN_PIDS[@]}"}; do
    [ -n "$pid" ] || continue
    # Cada execução encerra o próprio servidor.
    kill -TERM "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  done
  rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' HUP INT TERM

# Reinstala só quando o lockfile muda. Nenhum pacote roda scripts de instalação.
if ! cmp -s "$HERE/package-lock.json" "$HERE/node_modules/.wlm-lock.json"; then
  npm ci --prefix "$HERE" --ignore-scripts --no-audit --no-fund --loglevel=error
  cp "$HERE/package-lock.json" "$HERE/node_modules/.wlm-lock.json"
fi
SUITE=$HERE/node_modules/@modelcontextprotocol/conformance/dist/index.js

if [ -z "$URL" ]; then
  cargo build --locked --quiet
  SERVER=${CARGO_TARGET_DIR:-target}/debug/white-label-mcp
fi

# --- Uma execução ------------------------------------------------------------

# O ambiente de quem chama não configura o servidor.
unset "${!WLM_@}" TRUSTED_PROXIES

# Pasta do servidor MCP no modo vários.
FOLDER=demo

# As funções abaixo rodam em um subshell por execução, com estas variáveis.
SERVER_PID=""
SUITE_PID=""

stop_run() {
  local pid
  for pid in $SUITE_PID $SERVER_PID; do
    kill -KILL "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  done
}

# start_server <modo> <pasta temporária> <log>
# Inicia o servidor em porta livre, com uma cópia da pasta: as tools da suíte a
# alteram. O intervalo curto faz o aviso de mudança chegar no prazo dela.
start_server() {
  local mode=$1 root=$2 log=$3 content=$2 prefix="" address attempt
  if [ "$mode" = multi ]; then
    content=$root/$FOLDER
    prefix=/$FOLDER
  fi
  mkdir -p "$root"
  cp -R "$HERE/content/." "$content"
  # O laço abaixo pode ler o log antes de o processo em segundo plano criá-lo.
  : >"$log"
  env WLM_ROOT="$root" WLM_LISTEN=127.0.0.1:0 WLM_MODE="$mode" \
    WLM_REFRESH_INTERVAL=200ms "$SERVER" >"$log" 2>&1 &
  SERVER_PID=$!
  for ((attempt = 0; attempt < 100; attempt++)); do
    address=$(sed -n '/"event":"listening"/s/.*"address":"\([^"]*\)".*/\1/p' "$log")
    if [ -n "$address" ]; then
      TARGET=http://$address$prefix/mcp
      return
    fi
    kill -0 "$SERVER_PID" 2>/dev/null || break
    sleep 0.1
  done
  cat "$log" >&2
  die "o servidor não iniciou"
}

# Uma queda durante a suíte aparece aqui, mesmo que nenhum cenário a perceba.
stop_server() {
  local status=0 pid=$SERVER_PID
  kill -TERM "$pid" 2>/dev/null || true
  wait "$pid" || status=$?
  SERVER_PID=""
  [ "$status" -eq 0 ] || die "o servidor terminou com código $status; veja $1"
}

# run_suite <versão>/<modo>
run_suite() {
  local version=${1%/*} mode=${1#*/} results=$OUTPUT/$1 arguments
  trap stop_run EXIT
  trap 'exit 143' TERM
  TARGET=$URL
  [ -n "$URL" ] || start_server "$mode" "$WORK/$1" "$results/server.log"

  # `all` inclui os cenários que a suíte ainda considera pendentes, como os de
  # cabeçalhos e de skills. A versão mais recente é a padrão da suíte, e só sem
  # `--spec-version` ela inclui as extensões.
  arguments=(server --url "$TARGET" --suite all --output-dir "$results/checks")
  [ "$version" = 2026-07-28 ] || arguments+=(--spec-version "$version")
  # Em segundo plano porque só `wait` deixa um sinal interromper a espera. O
  # código de saída da suíte não conhece as exceções; quem decide é report.mjs.
  node "$SUITE" "${arguments[@]}" >"$results/suite.log" 2>&1 &
  SUITE_PID=$!
  wait "$SUITE_PID" || true
  SUITE_PID=""

  [ -n "$URL" ] || stop_server "$results/server.log"
}

# --- Execução ----------------------------------------------------------------

# Como em scripts/verify.sh: metade das CPUs, no máximo 4.
LIMIT=$(($(getconf _NPROCESSORS_ONLN) / 2))
[ "$LIMIT" -ge 1 ] || LIMIT=1
[ "$LIMIT" -le 4 ] || LIMIT=4
MODES="single multi"
if [ -n "$URL" ]; then
  LIMIT=1
  MODES=url
fi

mkdir -p "$OUTPUT"
node "$SUITE" list --server >"$OUTPUT/scenarios.txt"

RUNS=()
for version in $VERSIONS; do
  rm -rf "${OUTPUT:?}/$version"
  for mode in $MODES; do
    mkdir -p "$OUTPUT/$version/$mode"
    RUNS+=("$version/$mode")
  done
done

next=0
running=0
while [ "$next" -lt "${#RUNS[@]}" ] || [ "$running" -gt 0 ]; do
  while [ "$running" -lt "$LIMIT" ] && [ "$next" -lt "${#RUNS[@]}" ]; do
    # error.log só fica na pasta se a execução falhar, e report.mjs a reprova.
    (run_suite "${RUNS[next]}") >"$OUTPUT/${RUNS[next]}/error.log" 2>&1 </dev/null &
    RUN_PIDS[next]=$!
    running=$((running + 1))
    next=$((next + 1))
  done
  sleep 0.1
  for ((index = 0; index < next; index++)); do
    pid=${RUN_PIDS[index]}
    if [ -z "$pid" ] || kill -0 "$pid" 2>/dev/null; then continue; fi
    status=0
    wait "$pid" || status=$?
    RUN_PIDS[index]=""
    running=$((running - 1))
    error=$OUTPUT/${RUNS[index]}/error.log
    if [ "$status" -eq 0 ]; then
      rm -f "$error"
    else
      echo "a execução terminou com código $status" >>"$error"
    fi
  done
done

node "$HERE/report.mjs" "$OUTPUT" "${RUNS[@]}"
