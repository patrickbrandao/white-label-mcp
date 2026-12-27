#!/usr/bin/env bash
# Constrói as imagens e confere que sobem com o compose de referência
# (specs/009-imagens-e-distribuicao.md). Chamado por scripts/verify.sh full.
#
# Uso: scripts/test-image.sh [amd64|arm64]...   sem argumentos, as duas
#
# A plataforma diferente da máquina precisa de emulação para rodar. O Docker
# Desktop já a tem; no Linux, instale o QEMU (no GitHub Actions,
# docker/setup-qemu-action).
#
# Containers, rede e imagens usam um nome exclusivo, `wlm-test-<id>`, e são
# removidos no fim, mesmo após uma falha. Fica só o cache de construção.
# Compatível com o bash 3.2 do macOS.
set -euo pipefail
cd "$(dirname "$0")/.."
. scripts/env.sh

VARIANTS="minimal"
SERVICE=white-label-mcp
ID="wlm-test-$$-$RANDOM"
WORK=$(mktemp -d "${TMPDIR:-/tmp}/$ID.XXXXXX")
IMAGES=()

# Um .env ou variável de quem roda não pode mudar o que é testado.
for name in "${!WLM_@}" "${!COMPOSE_@}" TRUSTED_PROXIES; do unset "$name"; done
: > "$WORK/empty.env"

compose() { docker compose -p "$ID" --env-file "$WORK/test.env" -f docker-compose.yml "$@"; }

cleanup() {
  local status=$?
  trap - EXIT
  set +e
  if [ -f "$WORK/test.env" ]; then
    if [ "$status" -ne 0 ]; then
      compose ps --all >&2
      compose logs --no-color --tail 50 >&2
    fi
    compose down --volumes --timeout 5 >/dev/null 2>&1
  fi
  docker rm --force "$ID-alone" >/dev/null 2>&1
  if [ "${#IMAGES[@]}" -gt 0 ]; then docker image rm "${IMAGES[@]}" >/dev/null 2>&1; fi
  rm -rf "$WORK"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

fail() {
  echo "ERRO: $*" >&2
  exit 1
}

# equal <o que é> <obtido> <esperado>
equal() { [ "$2" = "$3" ] || fail "$1: obtido \"$2\", esperado \"$3\""; }

native_arch() {
  case "$(docker version --format '{{.Server.Arch}}')" in
    amd64 | x86_64) echo amd64 ;;
    arm64 | aarch64) echo arm64 ;;
    *) fail "arquitetura do Docker não atendida" ;;
  esac
}

# build <pasta> <arquitetura> <alvo> [opções]
build() {
  local context=$1 arch=$2 target=$3
  shift 3
  docker buildx build --progress=plain --provenance=false --platform "linux/$arch" \
    --target "$target" "$@" "$context" > "$WORK/build.log" 2>&1 && return
  tail -n 40 "$WORK/build.log" >&2
  if grep -q 'exec format error' "$WORK/build.log"; then
    fail "falta emulação para linux/$arch; veja o início de scripts/test-image.sh"
  fi
  fail "a construção de $target para linux/$arch falhou"
}

# --- Compose de exemplo --------------------------------------------------------

test_compose_file() {
  local reference
  docker compose -p "$ID" --env-file "$WORK/empty.env" -f docker-compose.yml config > "$WORK/default.yml"
  docker compose -p "$ID" --env-file .env.example -f docker-compose.yml config > "$WORK/example.yml"
  diff "$WORK/default.yml" "$WORK/example.yml" >&2 ||
    fail "os padrões do docker-compose.yml e do .env.example são diferentes"
  reference='image: ghcr.io/patrickbrandao/white-label-mcp:latest'
  grep -q "^ *$reference\$" "$WORK/default.yml" || fail "o padrão do compose não é a imagem publicada"
  if grep -q '^ *init: true' "$WORK/default.yml"; then
    fail "o compose usa init, que deixaria os tokens legíveis pelas tools"
  fi
  echo "compose de exemplo: ok"
}

# --- Cache de construção -------------------------------------------------------

# Muda só o código, em uma cópia, e confere que apenas o projeto é recompilado.
test_build_cache() {
  local context="$WORK/context" compiled
  mkdir "$context"
  cp -R Dockerfile .dockerignore Cargo.toml Cargo.lock rust-toolchain.toml src "$context/"
  echo "// $ID" >> "$context/src/lib.rs"
  build "$context" "$NATIVE" build
  compiled=$(sed -n 's/^#[0-9]* [0-9.]* *Compiling \([^ ]*\) .*/\1/p' "$WORK/build.log" | sort -u)
  equal "pacotes recompilados ao mudar só o código" "$compiled" white-label-mcp
  echo "cache das dependências: ok"
}

# --- Container -------------------------------------------------------------------

# Roda dentro do container, com o usuário da imagem.
# shellcheck disable=SC2016 # expande no container
CHECKS='
fail() { echo "ERRO: $*" >&2; exit 1; }
status() { awk -v key="$1:" "\$1 == key { print \$2 }" /proc/1/status; }
options() { awk -v path="$1" "\$2 == path { print \$4 }" /proc/mounts | tail -n 1; }

[ "$(status Uid)" = 10001 ] || fail "UID do servidor: $(status Uid)"
[ "$(status Gid)" = 10001 ] || fail "GID do servidor: $(status Gid)"
for set in CapInh CapPrm CapEff CapBnd CapAmb; do
  [ "$(status $set)" = 0000000000000000 ] || fail "$set: $(status $set)"
done
[ "$(status NoNewPrivs)" = 1 ] || fail "no-new-privileges desligado"
tr "\0" " " < /proc/1/cmdline | grep -q "/usr/local/bin/white-label-mcp *$" ||
  fail "o PID 1 não é o servidor: $(tr "\0" " " < /proc/1/cmdline)"

for path in / /data; do
  case ",$(options $path)," in *,ro,*) ;; *) fail "$path aceita escrita" ;; esac
done
for path in /tmp /run; do
  echo ok > $path/wlm-test && rm $path/wlm-test || fail "$path não aceita escrita"
done
[ -r /data/INSTRUCTIONS.md ] || fail "o conteúdo montado não é legível"

for command in sh bash curl jq; do
  command -v $command > /dev/null || fail "falta $command"
done
bash -c "echo {} | jq -e . > /dev/null" && curl --version > /dev/null || fail "bash, curl ou jq não roda"
# O ldd do musl lista cada biblioteca com "=>"; /bin/busybox prova que a busca funciona.
ldd /bin/busybox | grep -q "=>" || fail "ldd não listou as bibliotecas do busybox"
if ldd /usr/local/bin/white-label-mcp 2>&1 | grep -q "=>"; then fail "o binário não é estático"; fi
'

# Abre conexões com 400 KB de cabeçalho incompleto cada uma e as mantém
# (specs/001-arquitetura.md, RF-01). Depois, o servidor precisa atender.
# shellcheck disable=SC2016 # expande no container
FLOOD='
trap "" PIPE
printf -v filler "%*s" 409600 ""
for _ in $(seq 100); do
  exec {connection}<> /dev/tcp/127.0.0.1/8080 || exit 1
  printf "GET / HTTP/1.1\r\nA: %s" "$filler" >&"$connection"
done 2> /dev/null
white-label-mcp healthcheck
'

wait_healthy() {
  local deadline=$((SECONDS + 60))
  until [ "$(docker inspect -f '{{.State.Health.Status}}' "$1")" = healthy ]; do
    if [ "$SECONDS" -ge "$deadline" ] || [ "$(docker inspect -f '{{.State.Running}}' "$1")" != true ]; then
      docker logs --tail 50 "$1" >&2
      fail "o container não ficou saudável sem pasta montada"
    fi
    sleep 0.5
  done
}

test_container() {
  local variant=$1 arch=$2 image="$ID:$1-$2" container address code
  echo "imagem $variant, linux/$arch: construindo"
  IMAGES+=("$image")
  build . "$arch" "$variant" --load -t "$image"
  equal "arquitetura da imagem" "$(docker image inspect -f '{{.Architecture}}' "$image")" "$arch"
  equal "usuário da imagem" "$(docker image inspect -f '{{.Config.User}}' "$image")" 10001:10001

  # Sem servidor no container, a checagem de saúde precisa falhar.
  if docker run --rm --pull never --platform "linux/$arch" --name "$ID-probe" "$image" healthcheck 2> /dev/null; then
    fail "healthcheck aprovado sem servidor"
  fi

  # Sem compose nem pasta montada, sobe com a /data vazia da própria imagem. A
  # memória é a da meta de carga; sem swap, passar dela mata o servidor.
  docker run --detach --pull never --platform "linux/$arch" --read-only --name "$ID-alone" \
    --memory 32m --memory-swap 32m "$image" > /dev/null
  wait_healthy "$ID-alone"
  if [ "$arch" = "$NATIVE" ]; then
    docker exec "$ID-alone" bash -c "$FLOOD" || fail "o servidor não resistiu a cabeçalhos sem fim em 32 MB"
    equal "container após cabeçalhos sem fim" "$(docker inspect -f '{{.State.Running}} {{.State.OOMKilled}}' "$ID-alone")" "true false"
  fi
  docker rm --force "$ID-alone" > /dev/null

  # A porta 0 deixa o Docker escolher uma livre.
  cat > "$WORK/test.env" <<END
WLM_IMAGE=$image
WLM_PORT=0
WLM_DATA_DIR=$WORK/data
END
  export DOCKER_DEFAULT_PLATFORM="linux/$arch"
  compose up --detach --pull never --wait --wait-timeout 60 > "$WORK/up.log" 2>&1 || {
    cat "$WORK/up.log" >&2
    fail "o container não ficou saudável"
  }
  container=$(compose ps --quiet "$SERVICE")
  equal "HEALTHCHECK" "$(docker inspect -f '{{.State.Health.Status}}' "$container")" healthy
  compose exec -T "$SERVICE" sh -c "$CHECKS"
  address=$(compose port "$SERVICE" 8080)
  equal "/healthz" "$(curl --silent --show-error --fail --max-time 5 "http://$address/healthz")" ok

  report "$variant" "$arch" "$container"

  compose stop > /dev/null 2>&1
  code=$(docker inspect -f '{{.State.ExitCode}}' "$container")
  equal "código de saída após SIGTERM" "$code" 0
  compose down --volumes > /dev/null 2>&1
  rm "$WORK/test.env"
  unset DOCKER_DEFAULT_PLATFORM
}

report() {
  local size memory="não medida sob emulação"
  size=$(docker export "$3" | wc -c)
  if [ "$2" = "$NATIVE" ]; then
    # shellcheck disable=SC2016 # os campos são do awk
    memory=$(compose exec -T "$SERVICE" awk '/^(VmRSS|RssAnon):/ { printf "%s %s kB  ", $1, $2 }' /proc/1/status)
  fi
  echo "imagem $1, linux/$2: ok; $((size / 1000000)) MB descompactada; memória ociosa: $memory"
}

# --- Execução --------------------------------------------------------------------

NATIVE=$(native_arch)
ARCHS=("$@")
[ "$#" -gt 0 ] || ARCHS=(amd64 arm64)
for arch in "${ARCHS[@]}"; do
  case "$arch" in amd64 | arm64) ;; *) fail "uso: scripts/test-image.sh [amd64|arm64]..." ;; esac
done

# O usuário do container não é o dono da pasta temporária.
mkdir "$WORK/data"
echo "Servidor de teste." > "$WORK/data/INSTRUCTIONS.md"
chmod 755 "$WORK" "$WORK/data"
chmod 644 "$WORK/data/INSTRUCTIONS.md"

test_compose_file
for variant in $VARIANTS; do
  for arch in "${ARCHS[@]}"; do test_container "$variant" "$arch"; done
done
test_build_cache
