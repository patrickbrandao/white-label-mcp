#!/usr/bin/env bash
# Conformidade MCP: roda a suíte oficial, com versão fixada em package-lock.json,
# contra o servidor com a pasta content/ (specs/010, RF-05 a RF-07).
#
# Uso: tests/conformance/run.sh [--url <url>] [versão do MCP]...
#
# Sem versão, testa todas as que a suíte cobre. `--url` testa um servidor que já
# está no ar, como o de uma imagem, em vez de compilar e iniciar um.
#
# Os cenários não aplicáveis ao produto ficam em exceptions.json. O detalhe de
# cada verificação e os logs vão para target/conformance/<versão>/.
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

SERVER_PID=""
WORK=$(mktemp -d)
cleanup() {
  if [ -n "$SERVER_PID" ]; then
    kill -KILL "$SERVER_PID" 2>/dev/null || true
    wait "$SERVER_PID" 2>/dev/null || true
  fi
  rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# Reinstala só quando o lockfile muda. Nenhum pacote roda scripts de instalação.
if ! cmp -s "$HERE/package-lock.json" "$HERE/node_modules/.wlm-lock.json"; then
  npm ci --prefix "$HERE" --ignore-scripts --no-audit --no-fund --loglevel=error
  cp "$HERE/package-lock.json" "$HERE/node_modules/.wlm-lock.json"
fi
suite() { node "$HERE/node_modules/@modelcontextprotocol/conformance/dist/index.js" "$@"; }

if [ -z "$URL" ]; then
  cargo build --locked --quiet
  SERVER=${CARGO_TARGET_DIR:-target}/debug/white-label-mcp
fi

# --- Execução ----------------------------------------------------------------

# O ambiente de quem chama não configura o servidor.
unset "${!WLM_@}" TRUSTED_PROXIES

# Inicia o servidor em porta livre, com uma cópia da pasta: as tools da suíte a
# alteram. O intervalo curto faz o aviso de mudança chegar no prazo dela.
start_server() {
  local log=$1 address attempt
  rm -rf "$WORK/content"
  cp -R "$HERE/content" "$WORK/content"
  env WLM_ROOT="$WORK/content" WLM_LISTEN=127.0.0.1:0 WLM_MODE=single \
    WLM_REFRESH_INTERVAL=200ms "$SERVER" >"$log" 2>&1 &
  SERVER_PID=$!
  for ((attempt = 0; attempt < 100; attempt++)); do
    address=$(sed -n '/"event":"listening"/s/.*"address":"\([^"]*\)".*/\1/p' "$log")
    if [ -n "$address" ]; then
      TARGET=http://$address/mcp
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
  local status=0
  kill -TERM "$SERVER_PID" 2>/dev/null || true
  wait "$SERVER_PID" || status=$?
  SERVER_PID=""
  [ "$status" -eq 0 ] || die "o servidor terminou com código $status; veja $1"
}

mkdir -p "$OUTPUT"
suite list --server >"$OUTPUT/scenarios.txt"

for version in $VERSIONS; do
  results=$OUTPUT/$version
  rm -rf "$results"
  mkdir -p "$results"
  TARGET=$URL
  [ -n "$URL" ] || start_server "$results/server.log"

  # `all` inclui os cenários que a suíte ainda considera pendentes, como os de
  # cabeçalhos e de skills. A versão mais recente é a padrão da suíte, e só sem
  # `--spec-version` ela inclui as extensões.
  arguments=(server --url "$TARGET" --suite all --output-dir "$results/checks")
  [ "$version" = 2026-07-28 ] || arguments+=(--spec-version "$version")
  # O código de saída da suíte não conhece as exceções; quem decide é report.mjs.
  suite "${arguments[@]}" >"$results/suite.log" 2>&1 || true

  [ -n "$URL" ] || stop_server "$results/server.log"
done

# shellcheck disable=SC2086 # a lista é separada por espaços
node "$HERE/report.mjs" "$OUTPUT" $VERSIONS
