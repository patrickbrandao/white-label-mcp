#!/usr/bin/env bash
# Copia tags já publicadas no GHCR para o Docker Hub e confere os digests
# (specs/009-imagens-e-distribuicao.md, RF-03).
#
# Uso: scripts/publish-hub.sh <tag> [<tag>...]
#      scripts/publish-hub.sh $(scripts/release.sh tags 0.1.0)   a versão inteira
#
# Pode ser repetido após uma falha: a tag que já está igual é só conferida. Uma
# tag de versão (X.Y.Z, X.Y.Z-full ou pré-lançamento) que já exista com outro
# digest nunca é sobrescrita; X.Y, latest e full acompanham o GHCR.
set -euo pipefail
cd "$(dirname "$0")/.."
. scripts/env.sh
. scripts/release-common.sh

[ "$#" -gt 0 ] || { echo "uso: $0 <tag> [<tag>...]" >&2; exit 2; }

digest_of() {
  local json
  json=$(image "$1") || exit
  [ -z "$json" ] || image_digest <<< "$json"
}

# As conferências vêm antes da primeira cópia.
sources=()
targets=()
for tag in "$@"; do
  from=$(digest_of "$GHCR:$tag")
  to=$(digest_of "$HUB:$tag")
  [ -n "$from" ] || fail "$GHCR:$tag não existe; o CI da versão já terminou?"
  if [[ $tag =~ ^[0-9]+\.[0-9]+\.[0-9]+ ]] && [ -n "$to" ] && [ "$to" != "$from" ]; then
    fail "$HUB:$tag já existe com outro conteúdo ($to; no GHCR, $from); uma versão publicada nunca é sobrescrita"
  fi
  sources+=("$from")
  targets+=("$to")
done

index=0
for tag in "$@"; do
  from=${sources[index]}
  if [ "${targets[index]}" = "$from" ]; then
    echo "ok $tag $from (já estava igual)"
  else
    # Pelo digest: a tag de origem pode mudar no meio da cópia.
    retry docker buildx imagetools create --progress plain --tag "$HUB:$tag" "$GHCR@$from" ||
      fail "não foi possível copiar $tag; repita o mesmo comando para continuar"
    to=$(digest_of "$HUB:$tag")
    [ "$to" = "$from" ] || fail "$tag com digests diferentes: $from no GHCR e ${to:-nenhum} no Docker Hub"
    echo "ok $tag $from"
  fi
  index=$((index + 1))
done
