#!/usr/bin/env bash
# Publicação de uma versão no GHCR (specs/009-imagens-e-distribuicao.md, RF-03).
#
# Uso: scripts/release.sh version           versão do Cargo.toml
#      scripts/release.sh check <vX.Y.Z>    o commit atual pode receber a tag?
#      scripts/release.sh tags <X.Y.Z>      tags das imagens da versão
#      scripts/release.sh notes <X.Y.Z>     texto da versão no CHANGELOG.md
#      scripts/release.sh publish <vX.Y.Z> <pasta>
#
# check    Exige a mesma versão no Cargo.toml e no Cargo.lock, a seção dela no
#          CHANGELOG.md, com data e texto, e um commit que já esteja em origin/main.
# publish  Usa as imagens que scripts/test-image.sh aprovou e guardou na pasta.
#          Nada é construído de novo. Só roda no CI, em uma tag de versão, ou em um
#          ensaio com registro local (ver scripts/release-common.sh).
#
# X.Y.Z e X.Y.Z-full nunca são sobrescritas. Se já existirem com o mesmo commit,
# são de uma publicação interrompida: ficam como estão, e o que falta é
# completado. Com outro commit, a publicação falha antes de escrever.
#
# X.Y, latest e full nunca voltam para uma versão anterior. Por isso, repetir o
# job de uma versão antiga não prejudica quem usa a mais nova.
#
# Sem atestações de proveniência: elas entram no índice como uma plataforma
# "unknown/unknown". O commit de origem está nos rótulos.
set -euo pipefail
cd "$(dirname "$0")/.."
. scripts/env.sh
. scripts/release-common.sh

usage() {
  sed -n 's/^# Uso: /uso: /p; s/^#      \(scripts\)/     \1/p' "$0" >&2
  exit 2
}

cargo_version() {
  awk -F '"' '/^\[/ { package = ($0 == "[package]") } package && /^version *=/ { print $2; exit }' Cargo.toml
}

# Versão do projeto no Cargo.lock. Se diferir, `--locked` reprova a construção.
lock_version() {
  awk -F '"' '/^name = / { name = $2 } /^version = / && name == "white-label-mcp" { print $2; exit }' Cargo.lock
}

# version_of <vX.Y.Z>: confere a tag do Git e imprime a versão.
version_of() {
  local version=${1#v}
  [ "$1" = "v$version" ] || fail "a tag do Git começa com v: \"$1\""
  require_version "$version"
  [ "$version" = "$(cargo_version)" ] ||
    fail "a tag é $1, mas a versão do Cargo.toml é $(cargo_version)"
  [ "$version" = "$(lock_version)" ] ||
    fail "a tag é $1, mas a versão no Cargo.lock é $(lock_version); rode cargo check"
  echo "$version"
}

# As que nunca mudam vêm primeiro.
print_tags() {
  local variant
  for variant in minimal full; do fixed_tag "$1" "$variant"; done
  for variant in minimal full; do moving_tags "$1" "$variant"; done
}

notes() {
  local text
  # O $(...) tira as linhas vazias do fim; o awk, as do começo e os links de
  # versão do rodapé.
  text=$(awk -v heading="## [$1]" '
    index($0, heading) == 1 { found = 1; next }
    /^## / || /^\[[^]]+\]: / { found = 0 }
    found && (started || NF) { started = 1; print }
  ' CHANGELOG.md)
  # Só subtítulos não contam como texto.
  grep -qv -e '^#' -e '^[[:space:]]*$' <<< "$text" ||
    fail "o CHANGELOG.md não tem texto na seção \"## [$1]\""
  echo "$text"
}

# require_dated_section <X.Y.Z>
require_dated_section() {
  local heading day='[0-9]{4}-(0[1-9]|1[0-2])-(0[1-9]|[12][0-9]|3[01])'
  heading=$(grep -F "## [$1]" CHANGELOG.md) || fail "o CHANGELOG.md não tem a seção \"## [$1] - AAAA-MM-DD\""
  # O título é conferido por inteiro; duas seções da mesma versão não passam.
  [[ ${heading#"## [$1]"} =~ ^\ -\ $day$ ]] ||
    fail "no CHANGELOG.md, a seção precisa ser uma só, \"## [$1] - AAAA-MM-DD\"; encontrado: $heading"
  notes "$1" > /dev/null
}

# Sem origin/main ou sem histórico, como em um checkout raso, também falha.
require_main() {
  git merge-base --is-ancestor HEAD origin/main ||
    fail "o commit $(git rev-parse --short HEAD) não está em origin/main; a tag de versão sai só do main"
}

# --- Publicação ---------------------------------------------------------------

# to_oci <pasta>: troca os tipos de mídia do Docker pelos equivalentes do OCI, os
# únicos que aceitam anotações no índice. O Docker 28, do runner, grava os do
# Docker; o 29, os do OCI. Só o manifesto muda, e com ele o digest da plataforma:
# a configuração e as camadas continuam as testadas, byte a byte.
to_oci() {
  local manifest digest
  manifest="$1/blobs/$(jq -r '.manifests[0].digest | sub(":"; "/")' "$1/index.json")"
  jq -e '.mediaType == "application/vnd.docker.distribution.manifest.v2+json"' "$manifest" > /dev/null || return 0
  jq -c '
    def oci: {
      "application/vnd.docker.distribution.manifest.v2+json": "application/vnd.oci.image.manifest.v1+json",
      "application/vnd.docker.container.image.v1+json": "application/vnd.oci.image.config.v1+json",
      "application/vnd.docker.image.rootfs.diff.tar.gzip": "application/vnd.oci.image.layer.v1.tar+gzip"
    }[.] // .;
    (.mediaType, .config.mediaType, .layers[].mediaType) |= oci' "$manifest" > "$1/manifest.oci"
  digest=$(shasum -a 256 "$1/manifest.oci" | cut -d ' ' -f 1)
  jq --arg digest "sha256:$digest" --argjson size "$(wc -c < "$1/manifest.oci")" '
    .manifests[0] += {mediaType: "application/vnd.oci.image.manifest.v1+json", digest: $digest, size: $size}' \
    "$1/index.json" > "$1/index.oci"
  mv "$1/manifest.oci" "$1/blobs/sha256/$digest"
  mv "$1/index.oci" "$1/index.json"
}

# unpack <arquivo> <pasta> <arch>: abre o que o `docker save` gravou, que é um
# diretório OCI, confere o conteúdo e imprime o digest do manifesto.
unpack() {
  local digest manifest config
  mkdir -p "$2"
  tar -xf "$1" -C "$2"
  jq -e '.manifests | length == 1' "$2/index.json" > /dev/null || fail "$1: era esperada uma só imagem"
  to_oci "$2" || fail "$1: não foi possível ler o manifesto"
  digest=$(jq -r '.manifests[0].digest' "$2/index.json")
  manifest="$2/blobs/${digest/://}"
  # O armazenamento antigo do Docker guarda as camadas sem compressão, e o
  # digest seria outro.
  jq -e '.config.mediaType == "application/vnd.oci.image.config.v1+json" and (.layers | length > 0 and
    all(.mediaType == "application/vnd.oci.image.layer.v1.tar+gzip"))' "$manifest" > /dev/null ||
    fail "$1: camadas sem compressão ou de tipo inesperado; o Docker precisa usar o armazenamento do containerd"
  config="$2/blobs/$(jq -r '.config.digest | sub(":"; "/")' "$manifest")"
  jq -e --arg arch "$3" --arg version "$VERSION" --arg revision "$REVISION" '
    .os == "linux" and .architecture == $arch and
    (.config.Labels | .["org.opencontainers.image.version"] == $version and
      .["org.opencontainers.image.revision"] == $revision)' "$config" > /dev/null ||
    fail "$1: não é a imagem linux/$3 da versão $VERSION no commit $REVISION"
  echo "$digest"
}

# assemble <variante>: junta as duas plataformas em um índice, em
# $WORK/<variante>. As anotações repetem os rótulos: é nelas que o GHCR lê a
# descrição de uma imagem com várias plataformas.
assemble() {
  local arch digest line sources=() annotations=() layout
  for arch in amd64 arm64; do
    layout="$WORK/$1-$arch"
    digest=$(unpack "$IMAGES/$1-$arch.tar" "$layout" "$arch") || exit
    sources+=("oci-layout://$layout@$digest")
  done
  while IFS= read -r line; do annotations+=(--annotation "index:$line"); done < <(
    jq -r '.config.Labels | to_entries[] | select(.key | startswith("org.opencontainers.image.")) | "\(.key)=\(.value)"' \
      "$layout/blobs/$(jq -r '.config.digest | sub(":"; "/")' "$layout/blobs/${digest/://}")"
  )
  docker buildx imagetools create --progress plain "${annotations[@]}" \
    --tag "oci-layout://$WORK/$1:$VERSION" "${sources[@]}" 2> "$WORK/log" || {
    cat "$WORK/log" >&2
    fail "não foi possível montar o índice da imagem $1"
  }
}

# push <origem> <tag>...
push() {
  local source=$1 tag tags=()
  shift
  for tag in "$@"; do tags+=(--tag "$GHCR:$tag"); done
  retry docker buildx imagetools create --progress plain "${tags[@]}" "$source" ||
    fail "não foi possível publicar $*; repita só os jobs que falharam"
}

publish() {
  local variant tag tags json current pending=""
  # Todas as conferências vêm antes da primeira escrita.
  for variant in minimal full; do
    tag=$(fixed_tag "$VERSION" "$variant")
    json=$(image "$GHCR:$tag") || exit
    if [ -z "$json" ]; then
      assemble "$variant"
      pending="$pending $variant"
    elif [ "$(image_label version <<< "$json") $(image_label revision <<< "$json")" = "$VERSION $REVISION" ]; then
      echo "$tag já publicada deste commit; mantida"
    else
      fail "$GHCR:$tag já existe, do commit \"$(image_label revision <<< "$json")\"; uma versão publicada nunca é sobrescrita"
    fi
  done
  for variant in $pending; do
    push "oci-layout://$WORK/$variant:$VERSION" "$(fixed_tag "$VERSION" "$variant")"
  done
  for variant in minimal full; do
    tags=()
    for tag in $(moving_tags "$VERSION" "$variant"); do
      json=$(image "$GHCR:$tag") || exit
      current=""
      [ -z "$json" ] || current=$(image_label version <<< "$json")
      if [ -n "$current" ] && newer "$current" "$VERSION"; then
        echo "$tag continua na versão $current, mais nova"
      else
        tags+=("$tag")
      fi
    done
    # A origem é a tag fixa, e não a pasta: é ela que vale em uma retomada.
    [ "${#tags[@]}" -eq 0 ] || push "$GHCR:$(fixed_tag "$VERSION" "$variant")" "${tags[@]}"
  done
}

# Lê de volta o que ficou no registro.
report() {
  local tag json
  echo "| Tag | Versão | Digest | Plataformas |"
  echo "|---|---|---|---|"
  for tag in $(print_tags "$VERSION"); do
    json=$(image "$GHCR:$tag") || exit
    [ -n "$json" ] || fail "$tag não está no registro depois da publicação"
    [ "$(image_platforms <<< "$json")" = "linux/amd64 linux/arm64" ] ||
      fail "$tag tem as plataformas: $(image_platforms <<< "$json")"
    echo "| \`$tag\` | $(image_label version <<< "$json") | \`$(image_digest <<< "$json")\` | $(image_platforms <<< "$json") |"
  done
}

# --- Execução -----------------------------------------------------------------

case "$#:${1:-}" in
  1:version) cargo_version ;;
  2:check)
    VERSION=$(version_of "$2")
    require_dated_section "$VERSION"
    require_main
    echo "versão $VERSION"
    ;;
  2:tags)
    require_version "$2"
    print_tags "$2"
    ;;
  2:notes)
    require_version "$2"
    notes "$2"
    ;;
  3:publish)
    [ -n "$REHEARSAL" ] || [ "${GITHUB_ACTIONS:-}" = true ] ||
      fail "publicar no GHCR é tarefa do CI; para ensaiar, defina WLM_TEST_GHCR e WLM_TEST_HUB com um registro local"
    VERSION=$(version_of "$2")
    REVISION=$(git rev-parse HEAD)
    IMAGES=$3
    WORK=$(mktemp -d)
    trap 'rm -rf "$WORK"' EXIT
    publish
    report > "$WORK/report.md"
    cat "$WORK/report.md"
    [ -z "${GITHUB_STEP_SUMMARY:-}" ] || cat "$WORK/report.md" >> "$GITHUB_STEP_SUMMARY"
    ;;
  *) usage ;;
esac
