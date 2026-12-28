#!/usr/bin/env bash
# Testa as proteções da publicação (specs/009-imagens-e-distribuicao.md, RF-03).
# Leva segundos e não acessa rede, Docker nem registro.
#
# Uso: scripts/test-release.sh
#
# Os scripts rodam em um projeto temporário, com `docker`, `grype` e `cargo`
# simulados na frente do PATH. O `docker` simulado guarda as tags em uma pasta,
# anota cada chamada e responde com os textos do Buildx 0.39, conferidos no GHCR,
# no Docker Hub e em um registro local.
#
# Compatível com o bash 3.2 do macOS.
set -euo pipefail
cd "$(dirname "$0")/.."

# Não pode se chamar WORK: os scripts testados mudam essa variável, e os comandos
# simulados herdariam a mudança.
FAKE=$(mktemp -d)
trap 'rm -rf "$FAKE"' EXIT
export FAKE
SCRIPTS=$PWD/scripts
PROJECT=$FAKE/project
mkdir -p "$FAKE/bin" "$FAKE/tags" "$FAKE/sent" "$PROJECT/scripts"
cp "$SCRIPTS"/*.sh "$PROJECT/scripts/"

# --- Comandos simulados -------------------------------------------------------

cat > "$FAKE/bin/docker" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> "$FAKE/calls"
file_of() { echo "$FAKE/tags/${1//[:\/]/_}"; }
case "$1 $2 $3" in
  "buildx imagetools inspect")
    file=$(file_of "$4")
    if [ -f "$file.error" ]; then
      cat "$file.error" >&2
      exit 1
    elif [ -f "$file" ]; then
      cat "$file"
    else
      echo "ERROR: $4: not found" >&2
      exit 1
    fi
    ;;
  "buildx imagetools create")
    # A mesma recusa do Buildx a anotações em imagens com os tipos do Docker. O
    # manifesto que chega aqui fica em $FAKE/sent, para conferência.
    for argument in "$@"; do
      case "$argument" in oci-layout://*@sha256:*) ;; *) continue ;; esac
      layout=${argument#oci-layout://}
      manifest=${layout%@*}/blobs/sha256/${layout##*:}
      if grep -q vnd.docker "$manifest"; then
        echo 'ERROR: annotations are not supported for Docker manifest lists; use "oci-mediatypes=true" when building the source images' >&2
        exit 1
      fi
      name=${layout%@*}
      cp "$manifest" "$FAKE/sent/${name##*/}"
    done
    while [ "$#" -gt 0 ]; do
      case "$1:${2:-}" in
        --tag:oci-layout://*) ;;
        --tag:*) cp "$FAKE/image.json" "$(file_of "$2")" ;;
      esac
      shift
    done
    ;;
  *) exit 1 ;;
esac
STUB
cat > "$FAKE/bin/grype" <<'STUB'
#!/usr/bin/env bash
echo "grype $*" >> "$FAKE/calls"
case "$*" in *amd64*) arch=amd64 ;; *) arch=arm64 ;; esac
sed "s/ARCH/$arch/" "$FAKE/scan.json"
STUB
printf '#!/bin/sh\n' > "$FAKE/bin/cargo"
chmod +x "$FAKE/bin/"*
export PATH="$FAKE/bin:$PATH"

# --- Apoio --------------------------------------------------------------------

TESTS=0
OUTPUT=""

broken() {
  printf 'FALHOU: %s\n%s\n' "$1" "$OUTPUT" >&2
  exit 1
}

# run <comando>...: guarda a saída, e em $FAKE/calls só as chamadas dele.
run() {
  : > "$FAKE/calls"
  OUTPUT=$("$@" 2>&1)
}

# accepts <caso> <comando>...
accepts() {
  local name=$1
  shift
  run "$@" || broken "$name"
  TESTS=$((TESTS + 1))
  echo "ok $name"
}

# refuses <caso> <trecho da mensagem> <comando>...
refuses() {
  local name=$1 message=$2
  shift 2
  if run "$@"; then broken "$name: deveria ser recusado"; fi
  case "$OUTPUT" in *"$message"*) ;; *) broken "$name: mensagem diferente de \"$message\"" ;; esac
  # Nenhuma recusa pode ter escrito em um registro; "o" é de oci-layout://.
  if grep -q -- '--tag [^o]' "$FAKE/calls"; then broken "$name: escreveu antes de recusar"; fi
  TESTS=$((TESTS + 1))
  echo "ok $name"
}

no_calls() { [ ! -s "$FAKE/calls" ] || broken "$1: consultou o registro: $(cat "$FAKE/calls")"; }
wrote() { grep -q -- "--tag $1" "$FAKE/calls" || broken "não escreveu $1"; }
wrote_nothing() { if grep -q -- '--tag' "$FAKE/calls"; then broken "escreveu sem precisar"; fi; }

# image_json <versão> <commit> <digest>: o que o `docker` simulado tem na tag.
image_json() {
  jq -n --arg version "$1" --arg revision "$2" --arg digest "$3" '
    {"org.opencontainers.image.version": $version, "org.opencontainers.image.revision": $revision} as $labels |
    {manifest: {digest: $digest, manifests: [{platform: {os: "linux", architecture: "amd64"}}, {platform: {os: "linux", architecture: "arm64"}}]},
     image: {"linux/amd64": {config: {Labels: $labels}}, "linux/arm64": {config: {Labels: $labels}}}}'
}

# blob <arquivo> <pasta>: guarda no formato OCI e imprime um nome com a forma
# de um sha256, que ninguém confere aqui.
blob() {
  local sum
  sum=$(git hash-object --no-filters "$1")$(printf '%024d' 0)
  mkdir -p "$2/blobs/sha256"
  cp "$1" "$2/blobs/sha256/$sum"
  echo "$sum"
}

# save_images <versão> <commit> [docker|plain]: os quatro arquivos que
# scripts/test-image.sh guardaria, só com o que release.sh lê. Sem o terceiro
# argumento, com os tipos do OCI, do Docker 29; "docker", com os do Docker, da
# versão 28, que está no runner; "plain", com camadas sem compressão.
save_images() {
  local variant arch layout config manifest
  local types=(oci.image.manifest.v1+json oci.image.config.v1+json oci.image.layer.v1.tar+gzip)
  case "${3:-}" in
    docker) types=(docker.distribution.manifest.v2+json docker.container.image.v1+json docker.image.rootfs.diff.tar.gzip) ;;
    plain) types[2]=oci.image.layer.v1.tar ;;
  esac
  mkdir -p "$FAKE/images"
  for variant in minimal full; do
    for arch in amd64 arm64; do
      layout=$FAKE/layout-$variant-$arch
      rm -rf "$layout"
      image_json "$1" "$2" - | jq --arg arch "$arch" '.image["linux/" + $arch] + {os: "linux", architecture: $arch}' > "$FAKE/blob"
      config=$(blob "$FAKE/blob" "$layout")
      printf '{"mediaType":"application/vnd.%s","config":{"mediaType":"application/vnd.%s","digest":"sha256:%s"},"layers":[{"mediaType":"application/vnd.%s","digest":"sha256:%s"}]}' \
        "${types[0]}" "${types[1]}" "$config" "${types[2]}" "$variant-$arch" > "$FAKE/blob"
      manifest=$(blob "$FAKE/blob" "$layout")
      printf '{"manifests":[{"mediaType":"application/vnd.%s","digest":"sha256:%s"}]}' "${types[0]}" "$manifest" > "$layout/index.json"
      tar -cf "$FAKE/images/$variant-$arch.tar" -C "$layout" .
    done
  done
}

# Um commit novo, com as imagens dele.
commit() {
  git add --all
  git -c user.name=teste -c user.email=teste@localhost -c commit.gpgsign=false commit --quiet --allow-empty --message teste
  REVISION=$(git rev-parse HEAD)
  save_images 1.2.3 "$REVISION"
  image_json 1.2.3 "$REVISION" sha256:aaa > "$FAKE/image.json"
}

# --- Projeto temporário -------------------------------------------------------

# O CI define estas variáveis, e um ensaio local, as outras.
unset GITHUB_ACTIONS GITHUB_STEP_SUMMARY WLM_TEST_GHCR WLM_TEST_HUB
export WLM_TEST_RETRY_DELAY=0
cd "$PROJECT"
git init --quiet
printf '[package]\nname = "white-label-mcp"\nversion = "1.2.3"\n' > Cargo.toml
printf '[[package]]\nname = "white-label-mcp"\nversion = "1.2.3"\n' > Cargo.lock
changelog() { printf '# Changelog\n\n%s\n\n## [1.2.2] - 2026-01-01\n- Anterior.\n' "$1" > CHANGELOG.md; }
changelog $'## [1.2.3] - 2026-01-31\n### Adicionado\n- Item.'
commit
git update-ref refs/remotes/origin/main HEAD

RELEASE=./scripts/release.sh
LOCAL=(env WLM_TEST_GHCR=localhost:5000/ghcr WLM_TEST_HUB=127.0.0.1:5000/hub)
PUBLISH=("$RELEASE" publish v1.2.3 "$FAKE/images")
COPY=(./scripts/publish-hub.sh 1.2.3)

# --- Destino ------------------------------------------------------------------

refuses "publicar fora do CI" "tarefa do CI" "${PUBLISH[@]}"
no_calls "publicar fora do CI"

# Cada par é o valor das duas variáveis; "-" deixa a variável sem definir.
for pair in "localhost:5000/ghcr -" "- localhost:5000/hub" \
  "localhost:5000/ghcr docker.io/tmsoftbrasil/white-label-mcp" \
  "ghcr.io/patrickbrandao/white-label-mcp localhost:5000/hub" \
  "localhost/ghcr localhost/hub" "localhost.example.com:5000/ghcr localhost:5000/hub" \
  "localhost:5000@example.com/ghcr localhost:5000/hub"; do
  target=(env GITHUB_ACTIONS=true)
  [ "${pair% *}" = - ] || target+=("WLM_TEST_GHCR=${pair% *}")
  [ "${pair#* }" = - ] || target+=("WLM_TEST_HUB=${pair#* }")
  for script in PUBLISH COPY; do
    if [ "$script" = PUBLISH ]; then command=("${PUBLISH[@]}"); else command=("${COPY[@]}"); fi
    refuses "ensaio com $pair ($script)" "ensaio:" "${target[@]}" "${command[@]}"
    no_calls "ensaio com $pair"
  done
done
refuses "ensaio com valores vazios" "ensaio:" env WLM_TEST_GHCR= WLM_TEST_HUB= "${COPY[@]}"
no_calls "ensaio com valores vazios"

# --- Escrita no registro ------------------------------------------------------

accepts "publicar uma versão nova" "${LOCAL[@]}" "${PUBLISH[@]}"
for tag in 1.2.3 1.2.3-full 1.2 latest 1.2-full full; do wrote "localhost:5000/ghcr:$tag"; done
accepts "copiar para o segundo registro" "${LOCAL[@]}" "${COPY[@]}"
wrote 127.0.0.1:5000/hub:1.2.3
accepts "repetir a cópia" "${LOCAL[@]}" "${COPY[@]}"
wrote_nothing

rm "$FAKE/tags/localhost_5000_ghcr_1.2.3-full"
accepts "retomar a publicação do mesmo commit" "${LOCAL[@]}" "${PUBLISH[@]}"
wrote "localhost:5000/ghcr:1.2.3-full"
if grep -q -- '--tag localhost:5000/ghcr:1.2.3 ' "$FAKE/calls"; then broken "a retomada reescreveu 1.2.3"; fi

# As imagens do runner: só os tipos de mídia mudam, e o resto do manifesto é igual.
rm -f "$FAKE/tags/localhost_5000_ghcr_"* "$FAKE/sent/"*
save_images 1.2.3 "$REVISION" docker
accepts "publicar imagens com os tipos do Docker" "${LOCAL[@]}" "${PUBLISH[@]}"
for name in minimal-amd64 minimal-arm64 full-amd64 full-arm64; do
  original=$FAKE/layout-$name/blobs/$(jq -r '.manifests[0].digest | sub(":"; "/")' "$FAKE/layout-$name/index.json")
  OUTPUT=$(jq -c . "$original" "$FAKE/sent/$name")
  jq -es '(.[0] | [.. | .digest? // empty]) == (.[1] | [.. | .digest? // empty]) and
    (.[1] | [.. | .mediaType? // empty] == ["application/vnd.oci.image.manifest.v1+json",
      "application/vnd.oci.image.config.v1+json", "application/vnd.oci.image.layer.v1.tar+gzip"])' \
    "$original" "$FAKE/sent/$name" > /dev/null || broken "conversão de $name para o OCI"
done
rm -f "$FAKE/tags/localhost_5000_ghcr_"*
save_images 1.2.3 "$REVISION" plain
refuses "publicar camadas sem compressão" "camadas sem compressão" "${LOCAL[@]}" "${PUBLISH[@]}"
save_images 1.2.3 outro-commit
refuses "publicar imagens de outro commit" "não é a imagem linux/amd64 da versão 1.2.3" "${LOCAL[@]}" "${PUBLISH[@]}"
save_images 1.2.3 "$REVISION"
rm "$FAKE/images/minimal-arm64.tar"
refuses "publicar sem uma das imagens" "minimal-arm64.tar" "${LOCAL[@]}" "${PUBLISH[@]}"
save_images 1.2.3 "$REVISION"
accepts "publicar imagens com os tipos do OCI" "${LOCAL[@]}" "${PUBLISH[@]}"

commit
refuses "publicar de outro commit" "nunca é sobrescrita" "${LOCAL[@]}" "${PUBLISH[@]}"

# Só "ERROR: <referência>: not found" libera a escrita.
fixed=$FAKE/tags/localhost_5000_ghcr_1.2.3
missing="content at http://localhost:5000/v2/ghcr/manifests/sha256:bbb not found: not found"
for answer in "ERROR: failed to copy: httpReadSeeker: failed open: $missing" \
  "ERROR: localhost:5000/ghcr:1.2.3@sha256:bbb: not found" \
  "ERROR: localhost:5000/ghcr:1.2: not found" \
  "ERROR: failed to do request: connection refused" ""; do
  echo "$answer" > "$fixed.error"
  refuses "resposta do registro: ${answer:-vazia}" "não foi possível consultar" "${LOCAL[@]}" "${PUBLISH[@]}"
done
rm "$fixed.error"
: > "$fixed"
refuses "resposta de sucesso sem conteúdo" "não foi possível consultar" "${LOCAL[@]}" "${PUBLISH[@]}"

image_json 1.2.3 "$REVISION" sha256:ccc > "$fixed"
refuses "copiar por cima de outro digest" "nunca é sobrescrita" "${LOCAL[@]}" "${COPY[@]}"

# --- Tag do Git ---------------------------------------------------------------

CHECK=("$RELEASE" check v1.2.3)
refuses "tag em commit fora do main" "não está em origin/main" "${CHECK[@]}"
git update-ref refs/remotes/origin/main HEAD
accepts "tag no último commit do main" "${CHECK[@]}"
git update-ref -d refs/remotes/origin/main
refuses "tag sem origin/main para comparar" "não está em origin/main" "${CHECK[@]}"
commit
git update-ref refs/remotes/origin/main HEAD
git checkout --quiet --detach HEAD~1
accepts "tag em commit anterior do main" "${CHECK[@]}"

refuses "tag diferente do Cargo.toml" "a versão do Cargo.toml" "$RELEASE" check v1.2.4
for section in "## [Não lançado]" "## [1.2.3]" "## [1.2.3] - em breve" "## [1.2.3] - 2026-13-01" "## 1.2.3 - 2026-01-31"; do
  changelog "$section"$'\n- Item.'
  refuses "CHANGELOG.md com \"$section\"" "CHANGELOG.md" "${CHECK[@]}"
done
changelog $'## [1.2.3] - 2026-01-31\n### Adicionado'
refuses "CHANGELOG.md sem texto na seção" "não tem texto" "${CHECK[@]}"

# --- Verificação --------------------------------------------------------------

TARGET='"target":{"architecture":"ARCH"}'
matches() { printf '{"source":{"type":"image",%s},"matches":[%s]}' "$TARGET" "$1" > "$FAKE/scan.json"; }
# vulnerability <gravidade>
vulnerability() {
  matches '{"artifact":{"name":"a","version":"1"},"vulnerability":{"id":"CVE-1","severity":"'"$1"'","fix":{"versions":["2"]}}}'
}
for source in "$FAKE/images" --published; do
  SCAN=(./scripts/scan-images.sh "$source")
  matches ""
  accepts "imagens sem vulnerabilidades ($source)" "${SCAN[@]}"
  vulnerability High
  accepts "vulnerabilidade alta ($source)" "${SCAN[@]}"
  case "$OUTPUT" in *"| full, linux/arm64 | 0 | 1 | a 1: CVE-1 (corrigida em 2) |"*) ;; *) broken "a alta não está no resumo" ;; esac
  vulnerability Critical
  refuses "vulnerabilidade crítica ($source)" "críticas com correção disponível: 4" "${SCAN[@]}"
  for result in "" "{" "{}" "null" "{\"source\":{\"type\":\"image\",$TARGET},\"matches\":null}" \
    "{\"source\":{\"type\":\"directory\",$TARGET},\"matches\":[]}" \
    '{"source":{"type":"image","target":{"architecture":"outra"}},"matches":[]}'; do
    printf '%s' "$result" > "$FAKE/scan.json"
    refuses "resultado do Grype: ${result:-vazio} ($source)" "resultado ilegível" "${SCAN[@]}"
  done
  rm "$FAKE/scan.json"
  refuses "Grype em falha ($source)" "não conseguiu ler" "${SCAN[@]}"
done
matches ""
accepts "imagens publicadas" "${SCAN[@]}"
for tag in latest full; do
  for arch in amd64 arm64; do
    grep -q "^grype registry:ghcr.io/patrickbrandao/white-label-mcp:$tag --platform linux/$arch " "$FAKE/calls" ||
      broken "não examinou $tag, linux/$arch"
  done
done

# O projeto temporário não tem tests/.
for name in conformance load; do
  refuses "verify.sh full sem a etapa $name" "Resultado: REPROVADA" ./scripts/verify.sh full --only "$name"
done

echo "$TESTS casos aprovados"
