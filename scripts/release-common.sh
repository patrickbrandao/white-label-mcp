# shellcheck shell=bash
# Regras de versão, de tags e de consulta aos registros, comuns aos scripts de
# publicação (specs/009-imagens-e-distribuicao.md). Uso: . scripts/release-common.sh
#
# Compatível com o bash 3.2 do macOS.

fail() {
  echo "ERRO: $*" >&2
  exit 1
}

# --- Destino ------------------------------------------------------------------

GHCR=ghcr.io/patrickbrandao/white-label-mcp
HUB=docker.io/tmsoftbrasil/white-label-mcp
# shellcheck disable=SC2034 # usada por quem carrega este arquivo
REHEARSAL=""

# WLM_TEST_GHCR e WLM_TEST_HUB trocam os dois registros por locais, para ensaiar.
# Só uma delas, um valor vazio ou um endereço de fora deixaria parte do ensaio
# nos registros reais.
if [ -n "${WLM_TEST_GHCR+x}${WLM_TEST_HUB+x}" ]; then
  for target in "${WLM_TEST_GHCR:-}" "${WLM_TEST_HUB:-}"; do
    [[ $target =~ ^(localhost|127\.0\.0\.1|\[::1\]):[0-9]+/[a-z0-9._/-]+$ ]] ||
      fail "ensaio: WLM_TEST_GHCR e WLM_TEST_HUB precisam das duas, com registro local e porta, como localhost:5000/ghcr; recebido \"$target\""
  done
  GHCR=$WLM_TEST_GHCR
  HUB=$WLM_TEST_HUB
  # shellcheck disable=SC2034 # idem
  REHEARSAL=yes
  echo "ENSAIO: $GHCR e $HUB" >&2
fi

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

# Imprime o JSON da imagem, ou nada se a tag não existir. Só a resposta de que a
# própria referência não foi encontrada conta como inexistente. Uma falha de rede
# ou de acesso, ou a falta de uma parte da imagem ("failed to copy: ... not
# found: not found"), não pode liberar a escrita por cima de uma versão.
inspect_or_absent() {
  local answer json
  if answer=$(docker buildx imagetools inspect "$1" --format '{{json .}}' 2>&1); then
    # Avisos do buildx podem vir antes do JSON.
    json=$(sed -n '/^{/,$p' <<< "$answer")
    if [ -n "$json" ]; then
      echo "$json"
      return
    fi
    answer="resposta sem o JSON da imagem: $answer"
  elif [ "${answer##*$'\n'}" = "ERROR: $1: not found" ]; then
    return
  fi
  echo "$answer" >&2
  return 1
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
