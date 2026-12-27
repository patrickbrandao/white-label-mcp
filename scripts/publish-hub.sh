#!/usr/bin/env bash
# Copia uma versão já publicada no GHCR para o Docker Hub e confere os digests.
# Uso: scripts/publish-hub.sh <tag> [<tag>...]
set -euo pipefail
cd "$(dirname "$0")/.."
. scripts/env.sh

src=ghcr.io/patrickbrandao/white-label-mcp
dst=docker.io/tmsoftbrasil/white-label-mcp
[ "$#" -gt 0 ] || { echo "uso: $0 <tag> [<tag>...]" >&2; exit 2; }

digest() { docker buildx imagetools inspect "$1" --format '{{.Manifest.Digest}}'; }

for tag in "$@"; do
  docker buildx imagetools create -t "$dst:$tag" "$src:$tag"
  a=$(digest "$src:$tag")
  b=$(digest "$dst:$tag")
  if [ "$a" != "$b" ]; then
    echo "ERRO: $tag com digests diferentes: $a e $b" >&2
    exit 1
  fi
  echo "ok $tag $a"
done
