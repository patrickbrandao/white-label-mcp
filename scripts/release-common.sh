# shellcheck shell=bash
# Regras de versão, de tags e de consulta aos registros, comuns aos scripts de
# publicação (specs/009-imagens-e-distribuicao.md). Uso: . scripts/release-common.sh
#
# Compatível com o bash 3.2 do macOS.

# As variáveis existem só para ensaiar com um registro local.
GHCR=${WLM_TEST_GHCR:-ghcr.io/patrickbrandao/white-label-mcp}
# shellcheck disable=SC2034 # usada por quem carrega este arquivo
HUB=${WLM_TEST_HUB:-docker.io/tmsoftbrasil/white-label-mcp}
[ -z "${WLM_TEST_GHCR:-}${WLM_TEST_HUB:-}" ] || echo "ENSAIO: $GHCR e $HUB" >&2

fail() {
  echo "ERRO: $*" >&2
  exit 1
}

# --- Versões e tags -----------------------------------------------------------

# Falha se não for X.Y.Z ou X.Y.Z-<pré>.
require_version() {
  local number='(0|[1-9][0-9]*)'
  [[ $1 =~ ^$number\.$number\.$number(-[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?$ ]] ||
    fail "versão inválida: \"$1\"; use X.Y.Z ou X.Y.Z-<pré-lançamento>, sem o \"v\""
  # 1.0.0-full seria a imagem completa da 1.0.0.
  case "$1" in *-full) fail "o pré-lançamento não pode terminar em -full, que é a imagem completa" ;; esac
}

# fixed_tag <versão> <variante>: a tag que nunca muda.
fixed_tag() {
  case "$2" in minimal) echo "$1" ;; full) echo "$1-full" ;; esac
}

# moving_tags <versão> <variante>: as que acompanham a versão mais nova. Um
# pré-lançamento não tem nenhuma.
moving_tags() {
  case "$1:$2" in
    *-*:*) ;;
    *:minimal) printf '%s\n' "${1%.*}" latest ;;
    *:full) printf '%s\n' "${1%.*}-full" full ;;
  esac
}

# newer <versão> <outra>: a primeira é mais nova. Só para X.Y.Z.
newer() {
  [ "$1" != "$2" ] && [ "$(printf '%s\n' "$1" "$2" | sort -t . -k 1,1n -k 2,2n -k 3,3n | tail -n 1)" = "$1" ]
}

# --- Registros ----------------------------------------------------------------

# retry <comando>...: tenta até 4 vezes. A saída de erro só aparece se todas
# falharem.
retry() {
  local attempt errors
  errors=$(mktemp)
  for attempt in 1 2 3 4; do
    if "$@" 2> "$errors"; then
      rm "$errors"
      return
    fi
    [ "$attempt" -eq 4 ] || sleep $((attempt * ${WLM_TEST_RETRY_DELAY:-5}))
  done
  cat "$errors" >&2
  rm "$errors"
  return 1
}

# Imprime o JSON da imagem, ou nada se a tag não existir. Só a resposta "não
# encontrada" conta como inexistente: uma falha de rede ou de acesso não pode
# liberar a escrita por cima de uma versão.
inspect_or_absent() {
  local answer
  if answer=$(docker buildx imagetools inspect "$1" --format '{{json .}}' 2>&1); then
    # Avisos do buildx podem vir antes do JSON.
    sed -n '/^{/,$p' <<< "$answer"
    return
  fi
  case "$answer" in
    *": not found") ;;
    *)
      echo "$answer" >&2
      return 1
      ;;
  esac
}

# image <referência>: o JSON da imagem ou nada. Encerra se o registro falhar;
# por isso, chame como `json=$(image ...) || exit`.
image() {
  retry inspect_or_absent "$1" || fail "não foi possível consultar $1"
}

# Leem o JSON de `image` na entrada.
image_digest() { jq -r '.manifest.digest'; }
# Todas as entradas do índice. Uma atestação apareceria como unknown/unknown.
image_platforms() {
  jq -r '[.manifest.manifests[]? | "\(.platform.os)/\(.platform.architecture)"] | sort | join(" ")'
}
# image_label <nome>: um valor só se todas as plataformas concordarem.
image_label() {
  jq -r --arg name "org.opencontainers.image.$1" \
    '[.image | if has("config") then . else .[] end | .config.Labels[$name] // ""] | unique | join(" e ")'
}
