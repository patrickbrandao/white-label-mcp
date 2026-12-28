#!/usr/bin/env bash
# Confere uma versão publicada nos dois registros
# (specs/009-imagens-e-distribuicao.md).
#
# Uso: scripts/check-release.sh [--native|--tags] <X.Y.Z>
#
# Tags: todas existem, com o mesmo digest nos dois registros, e só com
# linux/amd64 e linux/arm64.
# Imagens: baixa de cada registro as duas variantes nas duas plataformas e roda o
# roteiro curto de scripts/test-image.sh, com os limites do compose.
#
# --native baixa só a plataforma da máquina, sem emulação, e --tags não baixa
# nenhuma. São para o ensaio (scripts/rehearse-release.sh); uma versão publicada é
# conferida sem opções.
#
# Só as imagens que ele mesmo baixou são removidas do Docker local. A plataforma
# diferente da máquina precisa de emulação.
set -euo pipefail
cd "$(dirname "$0")/.."
. scripts/env.sh
. scripts/release-common.sh

ARCHS="amd64 arm64"
case "${1:-}" in
  --native)
    ARCHS=$(docker version --format '{{.Server.Arch}}')
    shift
    ;;
  --tags)
    ARCHS=""
    shift
    ;;
esac
[ "$#" -eq 1 ] || { echo "uso: $0 [--native|--tags] <X.Y.Z>" >&2; exit 2; }
VERSION=$1
require_version "$VERSION"

PULLED=""  # imagem baixada e ainda não removida
cleanup() {
  [ -z "$PULLED" ] || docker image rm "$PULLED" > /dev/null || true
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# --- Tags ---------------------------------------------------------------------

# check_tag <tag>: imprime o digest, igual nos dois registros.
check_tag() {
  local ghcr hub
  ghcr=$(image "$GHCR:$1") || exit
  hub=$(image "$HUB:$1") || exit
  [ -n "$ghcr" ] || fail "$GHCR:$1 não existe"
  [ -n "$hub" ] || fail "$HUB:$1 não existe; rode scripts/publish-hub.sh $1"
  [ "$(image_digest <<< "$ghcr")" = "$(image_digest <<< "$hub")" ] ||
    fail "$1 com digests diferentes: $(image_digest <<< "$ghcr") no GHCR e $(image_digest <<< "$hub") no Docker Hub"
  [ "$(image_platforms <<< "$ghcr")" = "linux/amd64 linux/arm64" ] ||
    fail "$1 com plataformas inesperadas: $(image_platforms <<< "$ghcr")"
  echo "$ghcr"
}

check_tags() {
  local variant tag json fixed current
  for variant in minimal full; do
    tag=$(fixed_tag "$VERSION" "$variant")
    json=$(check_tag "$tag") || exit
    echo "$json" > "$WORK/$variant.json"
    [ "$(image_label version <<< "$json")" = "$VERSION" ] ||
      fail "$tag contém a versão $(image_label version <<< "$json")"
    fixed=$(image_digest <<< "$json")
    echo "ok $tag $fixed, commit $(image_label revision <<< "$json")"
    for tag in $(moving_tags "$VERSION" "$variant"); do
      json=$(check_tag "$tag") || exit
      current=$(image_label version <<< "$json")
      if [ "$(image_digest <<< "$json")" = "$fixed" ]; then
        echo "ok $tag $fixed"
      elif newer "$current" "$VERSION"; then
        echo "ok $tag já está na versão $current, mais nova"
      else
        fail "$tag deveria estar na versão $VERSION, mas está na $current"
      fi
    done
  done
}

# --- Imagens --------------------------------------------------------------------

# check_image <registro> <variante> <arch>
check_image() {
  local digest reference
  digest=$(jq -r --arg arch "$3" \
    '.manifest.manifests[] | select(.platform.architecture == $arch) | .digest' "$WORK/$2.json")
  reference="$1@$digest"
  echo "==> $1, $2, linux/$3"
  # Se já estava aqui, não é nossa para remover.
  if ! docker image inspect "$reference" > /dev/null 2>&1; then
    PULLED=$reference
    retry docker pull --quiet --platform "linux/$3" "$reference" > /dev/null ||
      fail "não foi possível baixar $reference"
  fi
  ./scripts/test-image.sh --published "$reference" "$2" "$3" "$VERSION"
  if [ -n "$PULLED" ]; then
    docker image rm "$PULLED" > /dev/null
    PULLED=""
  fi
}

WORK=$(mktemp -d)
trap 'cleanup; rm -rf "$WORK"' EXIT
check_tags
# Os digests são iguais, mas cada registro precisa entregar todas as camadas.
for registry in "$GHCR" "$HUB"; do
  for variant in minimal full; do
    for arch in $ARCHS; do check_image "$registry" "$variant" "$arch"; done
  done
done
echo "Versão $VERSION conferida nos dois registros; imagens baixadas: ${ARCHS:-nenhuma}"
