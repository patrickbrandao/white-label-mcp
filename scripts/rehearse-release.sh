#!/usr/bin/env bash
# Ensaia a publicação completa em um registro local descartável
# (specs/009-imagens-e-distribuicao.md, RF-03). O CI roda a cada push no main.
#
# Uso: scripts/rehearse-release.sh <pasta com os .tar de scripts/test-image.sh>
#
# As imagens precisam ser do commit atual, e a versão é a do Cargo.toml. Não exige
# tag nem seção no CHANGELOG.md. Passos, com os próprios scripts da publicação:
# publicar, retomar uma publicação incompleta, copiar para o segundo registro e
# conferir. No fim, compara o que ficou no registro com os arquivos testados.
#
# Os dois "registros" são o mesmo container, com nomes de máquina diferentes; para
# o Buildx, são dois. O container é `wlm-test-<id>` e é removido no fim.
# Compatível com o bash 3.2 do macOS.
set -euo pipefail
cd "$(dirname "$0")/.."
. scripts/env.sh

[ "$#" -eq 1 ] || { echo "uso: $0 <pasta>" >&2; exit 2; }
IMAGES=$1
# A versão está ao lado do digest; os dois mudam juntos:
#   docker buildx imagetools inspect registry:<versão>
REGISTRY=docker.io/library/registry:3.1.5@sha256:b16f50434f3fc0f545c4b340b166b0d80f229c027859729bff1407396d006586
NAME="${WLM_TEST_PREFIX:-wlm-test}-$$-$RANDOM-registry"
# O relatório de um ensaio não pode parecer o de uma publicação no resumo do job.
unset GITHUB_STEP_SUMMARY

PULLED=""  # se a imagem do registro já estava aqui, não é nossa para remover
cleanup() {
  local status=$?
  trap - EXIT
  [ "$status" -eq 0 ] || docker logs --tail 30 "$NAME" >&2 || true
  docker rm --force --volumes "$NAME" > /dev/null 2>&1 || true
  [ -z "$PULLED" ] || docker image rm "$REGISTRY" > /dev/null || true
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

if ! docker image inspect "$REGISTRY" > /dev/null 2>&1; then
  PULLED=yes
  for attempt in 1 2 3 4; do
    if docker pull --quiet "$REGISTRY" > /dev/null; then break; fi
    [ "$attempt" -lt 4 ] || exit 1
    sleep $((attempt * 5))
  done
fi
docker run --detach --name "$NAME" --publish 127.0.0.1::5000 \
  --memory 256m --memory-swap 256m --cpus 2 --pids-limit 256 \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  --env OTEL_TRACES_EXPORTER=none --env REGISTRY_LOG_LEVEL=warn --env REGISTRY_STORAGE_DELETE_ENABLED=true \
  "$REGISTRY" > /dev/null
PORT=$(docker port "$NAME" 5000/tcp)
PORT=${PORT##*:}
curl --silent --show-error --fail --retry 20 --retry-delay 1 --retry-all-errors \
  --output /dev/null "http://127.0.0.1:$PORT/v2/" 2> /dev/null || {
  echo "ERRO: o registro local não respondeu" >&2
  exit 1
}

# Daqui em diante, todos os scripts só enxergam o registro local:
# release-common.sh recusa qualquer outro destino.
export WLM_TEST_GHCR=localhost:$PORT/ghcr WLM_TEST_HUB=127.0.0.1:$PORT/hub
. scripts/release-common.sh
[ "$REHEARSAL $GHCR $HUB" = "yes $WLM_TEST_GHCR $WLM_TEST_HUB" ] || fail "o ensaio não aponta para o registro local"

VERSION=$(./scripts/release.sh version)
FULL=$(fixed_tag "$VERSION" full)

echo "==> Publicar a versão $VERSION"
first=$(./scripts/release.sh publish "v$VERSION" "$IMAGES")
echo "$first"

# Sem uma das tags fixas, como em uma publicação interrompida. A que ficou é
# mantida, e a outra precisa voltar com o mesmo digest.
echo "==> Retomar sem a tag $FULL"
curl --silent --show-error --fail --request DELETE "http://127.0.0.1:$PORT/v2/ghcr/manifests/$FULL"
json=$(image "$GHCR:$FULL") || exit
[ -z "$json" ] || fail "a tag $FULL não foi removida do registro local"
second=$(./scripts/release.sh publish "v$VERSION" "$IMAGES")
echo "$second"
grep -q "^$VERSION já publicada deste commit; mantida$" <<< "$second" || fail "a retomada não manteve $VERSION"
[ "$(grep '^|' <<< "$first")" = "$(grep '^|' <<< "$second")" ] || fail "a retomada mudou o que estava publicado"

echo "==> Copiar para o segundo registro"
# shellcheck disable=SC2046 # uma tag por linha
./scripts/publish-hub.sh $(./scripts/release.sh tags "$VERSION")

echo "==> Conferir como um usuário"
# No Docker Desktop, o daemon roda em uma máquina virtual e não alcança as portas
# publicadas em 127.0.0.1. Baixar e rodar as imagens fica para o Linux, como no CI.
if [ "$(uname -s)" = Linux ]; then
  ./scripts/check-release.sh --native "$VERSION"
else
  echo "AVISO: fora do Linux, só as tags são conferidas; nenhuma imagem é baixada"
  ./scripts/check-release.sh --tags "$VERSION"
fi

echo "==> Comparar com os arquivos testados"
for variant in minimal full; do
  json=$(image "$HUB:$(fixed_tag "$VERSION" "$variant")") || exit
  for arch in amd64 arm64; do
    digest=$(jq -r --arg arch "$arch" '.manifest.manifests[] | select(.platform.architecture == $arch) | .digest' <<< "$json")
    published=$(docker buildx imagetools inspect --raw "$HUB@$digest" | jq -r '.config.digest, .layers[].digest')
    # A lista que o `docker save` grava para o `docker load`.
    tested=$(tar -xOf "$IMAGES/$variant-$arch.tar" manifest.json |
      jq -r '.[0] | .Config, .Layers[] | sub("^blobs/sha256/"; "sha256:")')
    [ -n "$tested" ] && [ "$published" = "$tested" ] ||
      fail "$variant, linux/$arch: a configuração ou as camadas publicadas não são as testadas"
    echo "ok $variant, linux/$arch: configuração e camadas iguais às testadas"
  done
done
echo "Ensaio da publicação aprovado"
