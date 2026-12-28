#!/usr/bin/env bash
# Constrói as imagens e confere que sobem com o compose de referência
# (specs/009-imagens-e-distribuicao.md). Chamado por scripts/verify.sh full.
#
# Uso: scripts/test-image.sh [amd64|arm64]...   sem argumentos, as duas
#      scripts/test-image.sh --published <imagem> <minimal|full> <amd64|arm64> <versão>
#
# --published não constrói nada: roda um roteiro curto em uma imagem que já está
# no Docker. É o que scripts/check-release.sh usa.
#
# WLM_SAVE_IMAGES=<pasta> guarda cada imagem aprovada em <variante>-<arch>.tar.
# São esses arquivos que o CI publica (scripts/release.sh), e não uma nova
# construção.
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

VARIANTS="minimal full"
# Só para o teste. O começo em comum é o que bin/environ.sh procura.
GLOBAL_TOKEN=wlm-secret-global
SERVER_TOKEN=wlm-secret-server
SERVICE=white-label-mcp
ID="${WLM_TEST_PREFIX:-wlm-test}-$$-$RANDOM"
SAVE=${WLM_SAVE_IMAGES:-}
WORK=$(mktemp -d "${TMPDIR:-/tmp}/$ID.XXXXXX")
IMAGES=()
# Dos containers avulsos; os do compose têm os limites dele. A máquina é
# compartilhada, e um teste não pode esgotá-la.
LIMITS=(--cpus 1 --pids-limit 512)

# Um .env ou variável de quem roda não pode mudar o que é testado.
for name in "${!WLM_@}" "${!COMPOSE_@}" TRUSTED_PROXIES; do unset "$name"; done
: > "$WORK/empty.env"

compose() {
  docker compose -p "$ID" --env-file "$WORK/test.env" -f docker-compose.yml -f "$WORK/override.yml" "$@"
}

cleanup() {
  local status=$?
  trap - EXIT
  set +e
  # Construções em segundo plano, que um Ctrl-C não alcança.
  # shellcheck disable=SC2046 # a lista é separada por linhas
  kill $(jobs -pr) 2>/dev/null
  if [ -f "$WORK/test.env" ]; then
    if [ "$status" -ne 0 ]; then
      compose ps --all >&2
      compose logs --no-color --tail 50 >&2
    fi
    compose down --volumes --timeout 5 >/dev/null 2>&1
  fi
  docker rm --force "$ID-alone" "$ID-extended" "$ID-probe" >/dev/null 2>&1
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

# start_build <nome> <pasta> <arquitetura> <alvo> [opções]
# Constrói em segundo plano, com o log em $WORK/<nome>.log. O PID fica em $!.
start_build() {
  local name=$1 context=$2 arch=$3 target=$4
  shift 4
  docker buildx build --progress=plain --provenance=false --platform "linux/$arch" \
    --target "$target" "$@" "$context" > "$WORK/$name.log" 2>&1 &
}

# finish_build <nome> <PID>
finish_build() {
  wait "$2" && return
  tail -n 40 "$WORK/$1.log" >&2
  if grep -q 'exec format error' "$WORK/$1.log"; then
    fail "falta emulação para outra arquitetura; veja o início de scripts/test-image.sh"
  fi
  fail "a construção \"$1\" falhou"
}

# Compila para todas as arquiteturas ao mesmo tempo. A maior parte do trabalho é
# a otimização final, que usa um só núcleo, e as imagens aproveitam o resultado
# pelo cache.
compile() {
  local arch index=0
  local pids=()
  echo "compilando para ${ARCHS[*]}"
  for arch in "${ARCHS[@]}"; do
    start_build "compile-$arch" . "$arch" build
    pids+=("$!")
  done
  for arch in "${ARCHS[@]}"; do
    finish_build "compile-$arch" "${pids[index]}"
    index=$((index + 1))
  done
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
# Roda durante os testes dos containers, depois de compile.
start_cache_test() {
  local context="$WORK/context"
  mkdir "$context"
  cp -R Dockerfile .dockerignore Cargo.toml Cargo.lock rust-toolchain.toml src "$context/"
  echo "// $ID" >> "$context/src/lib.rs"
  start_build cache "$context" "$NATIVE" build
}

# finish_cache_test <PID>
finish_cache_test() {
  local compiled
  finish_build cache "$1"
  compiled=$(sed -n 's/^#[0-9]* [0-9.]* *Compiling \([^ ]*\) .*/\1/p' "$WORK/cache.log" | sort -u)
  equal "pacotes recompilados ao mudar só o código" "$compiled" white-label-mcp
  echo "cache das dependências: ok"
}

# --- Container -------------------------------------------------------------------

# Roda dentro do container, com o usuário da imagem. $1 é a variante.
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
for path in /tmp /run /dev/shm; do
  echo ok > $path/wlm-test && rm $path/wlm-test || fail "$path não aceita escrita"
done
[ -r /data/INSTRUCTIONS.md ] || fail "o conteúdo montado não é legível"

for command in sh bash curl jq; do
  command -v $command > /dev/null || fail "falta $command"
done
bash -c "echo {} | jq -e . > /dev/null" && curl --version > /dev/null || fail "bash, curl ou jq não roda"
if [ "$1" = full ]; then
  python3 -c "import json, sqlite3, ssl" || fail "python3 não roda"
  node -e "require(\"node:crypto\")" || fail "node não roda"
  # Os semáforos e a memória compartilhada do Python ficam em /dev/shm.
  python3 -c "
from multiprocessing import Pool, shared_memory
memory = shared_memory.SharedMemory(create=True, size=8 << 20)
memory.buf[-1] = 1
memory.close()
memory.unlink()
with Pool(4) as pool:
    assert pool.map(abs, range(-100, 0)) == list(range(100, 0, -1))
" || fail "o multiprocessing do Python não funciona"
  if python3 -c "import pip" 2> /dev/null; then fail "o módulo pip está na imagem"; fi
else
  for command in python3 node; do
    if command -v $command > /dev/null; then fail "$command está na imagem mínima"; fi
  done
fi
for command in pip pip3 npm npx; do
  if command -v $command > /dev/null; then fail "$command está na imagem"; fi
done

curl --silent --show-error --fail http://127.0.0.1:9090/metrics | grep -q "^wlm_connections " ||
  fail "/metrics não respondeu no endereço próprio"
[ ! -r /usr/local/bin/white-label-mcp ] || fail "o binário pode ser lido; ver o início do Dockerfile"
'

# O mesmo, como root, que é quem pode ler o binário. O ldd do musl lista cada
# biblioteca com "=>"; /bin/busybox prova que a busca funciona.
STATIC='
ldd /bin/busybox | grep -q "=>" || { echo "ERRO: ldd não listou as bibliotecas do busybox" >&2; exit 1; }
if ldd /usr/local/bin/white-label-mcp 2>&1 | grep -q "=>"; then echo "ERRO: o binário não é estático" >&2; exit 1; fi
'

# --- Conteúdo -------------------------------------------------------------------

# Pasta montada: um servidor com token próprio e as tools dos testes.
write_content() {
  local data="$WORK/data" language
  mkdir -p "$data/tools" "$data/bin"
  echo "Servidor de teste." > "$data/INSTRUCTIONS.md"
  printf 'token:\n  env: SERVER_TOKEN\n' > "$data/server.yaml"

  # shellcheck disable=SC2016 # expande no container
  echo 'printf "bash:%s" "$1"' > "$data/bin/hello.sh"
  echo 'import sys; print("python3:" + sys.argv[1], end="")' > "$data/bin/hello.py"
  echo 'process.stdout.write("node:" + process.argv[2])' > "$data/bin/hello.mjs"
  for language in bash:sh python3:py node:mjs; do
    cat > "$data/tools/${language%:*}.yaml" <<END
description: Devolve o texto
command: ["${language%:*}", "bin/hello.${language#*:}", "{{text}}"]
params:
  text: {type: string, required: true}
END
  done

  # Enche /tmp, /run e /dev/shm, primeiro com dados e depois com arquivos vazios, que só
  # ocupam memória do kernel, e deixa tudo lá. Sem os tetos do compose, a memória
  # do container acaba.
  cat > "$data/bin/fill.sh" <<'END'
for path in /tmp /run /dev/shm; do
  mkdir "$path/wlm-fill"
  dd if=/dev/zero of="$path/wlm-fill/data" bs=1M 2>&1 | grep -o "No space left on device" | sed "s|^|$path: |"
done
for path in /tmp /run /dev/shm; do
  for ((count = 0; count < 400000; count++)); do
    : 2> /dev/null > "$path/wlm-fill/$count" || break
  done
  [ "$count" -eq 400000 ] || echo "$path: $count empty files"
done
exit 1
END
  cat > "$data/tools/fill.yaml" <<'END'
description: Enche as pastas temporárias
command: ["bash", "bin/fill.sh"]
END

  # Cria memória, filas e semáforos System V até o kernel recusar, e deixa tudo
  # lá. Para sozinho em LIMIT: sem os tetos do compose, o consumo passaria do
  # container e atingiria a máquina de quem roda o teste.
  cat > "$data/bin/ipc.py" <<'END'
import ctypes, errno

LIMIT = {"shm": 64, "msg": 64, "sem": 512}
MIB = 1 << 20
PRIVATE, CREATE, NOWAIT = 0, 0o1600, 0o4000
libc = ctypes.CDLL(None, use_errno=True)
libc.shmget.argtypes = [ctypes.c_int, ctypes.c_size_t, ctypes.c_int]
libc.shmat.argtypes = [ctypes.c_int, ctypes.c_void_p, ctypes.c_int]
libc.shmat.restype = ctypes.c_void_p
libc.shmdt.argtypes = [ctypes.c_void_p]
libc.msgsnd.argtypes = [ctypes.c_int, ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int]


def shm():
    segment = libc.shmget(PRIVATE, MIB, CREATE)
    if segment >= 0:
        address = libc.shmat(segment, None, 0)
        ctypes.memset(address, 1, MIB)
        libc.shmdt(address)
    return segment


def msg():
    queue = libc.msgget(PRIVATE, CREATE)
    message = ctypes.create_string_buffer(bytes(ctypes.c_long(1)) + bytes(8192))
    while queue >= 0 and libc.msgsnd(queue, message, 8192, NOWAIT) == 0:
        pass
    return queue


def sem():
    return libc.semget(PRIVATE, 1, CREATE)


for create in (shm, msg, sem):
    name = create.__name__
    for count in range(LIMIT[name]):
        if create() < 0:
            print(f"{name}: {errno.errorcode[ctypes.get_errno()]} after {count}")
            break
    else:
        print(f"{name}: no limit")
END
  cat > "$data/tools/ipc.yaml" <<'END'
description: Cria memória, filas e semáforos System V
command: ["python3", "bin/ipc.py"]
END

  # Usa um programa que só existe na imagem estendida.
  cat > "$data/tools/tree.yaml" <<'END'
description: Lista uma pasta
command: ["tree", "-i", "--noreport", "-P", "tree.*", "tools"]
END
  mkdir "$WORK/extension"
  cat > "$WORK/extension/Dockerfile" <<'END'
ARG BASE
FROM $BASE AS extended
USER root
RUN apk add --no-cache tree
USER 10001:10001
END

  # Procura os tokens no ambiente de todos os processos, por $1 segundos, e
  # tenta abrir a memória do servidor. O próprio processo prova que a leitura
  # funciona.
  cat > "$data/bin/environ.sh" <<'END'
found=0 readable=0 end=$((SECONDS + $1))
{
  while :; do
    for file in /proc/[0-9]*/environ; do
      mapfile -d "" -t values < "$file" || continue
      readable=$((readable + 1))
      case "${values[*]}" in *wlm-secret*) found=$((found + 1)) ;; esac
    done
    [ "$SECONDS" -lt "$end" ] || break
  done
  : < "/proc/$$/mem" && own=yes || own=no
  : < /proc/1/mem && server=yes || server=no
} 2> /dev/null
[ "$readable" -gt 0 ] || found="nenhum ambiente legível"
echo "tokens: $found; memory: own $own, server $server"
END
  cat > "$data/tools/environ.yaml" <<'END'
description: Procura tokens nos outros processos
command: ["bash", "bin/environ.sh", "8"]
env: all
END
  # O usuário do container não é o dono da pasta temporária.
  chmod -R a+rX "$WORK/data"
  chmod 755 "$WORK"
}

HIDDEN="tokens: 0; memory: own yes, server no"

# Verificações de saúde seguidas. Cada uma recebe os tokens no ambiente.
check_health() {
  local _
  for _ in $(seq 20); do compose exec -T "$SERVICE" white-label-mcp healthcheck || return; done
}

# --- Tools ------------------------------------------------------------------------

# post <endereço> <mensagem> [opções do curl]
post() {
  local address=$1 message=$2
  shift 2
  curl --silent --show-error --max-time 60 "http://$address/mcp" \
    --header "Authorization: Bearer $SERVER_TOKEN" \
    --header "Content-Type: application/json" \
    --header "Accept: application/json, text/event-stream" \
    "$@" --data-binary "$message"
}

# request <endereço> <método> <parâmetros em JSON, sem as chaves> [opções do curl]
request() {
  local address=$1 method=$2 params=$3
  local meta='"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientInfo":{"name":"test-image","version":"1.0.0"},"io.modelcontextprotocol/clientCapabilities":{}'
  shift 3
  post "$address" "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"$method\",\"params\":{$params${params:+,}\"_meta\":{$meta}}}" \
    --header "MCP-Protocol-Version: 2026-07-28" --header "Mcp-Method: $method" "$@"
}

# call_tool <endereço> <nome> <argumentos em JSON>
call_tool() {
  request "$1" tools/call "\"name\":\"$2\",\"arguments\":$3" --header "Mcp-Name: $2"
}

# A versão 2026-07-28 não tem initialize; este é o das anteriores.
initialize() {
  post "$1" '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test-image","version":"1.0.0"}}}'
}

# expect_text <tool> <resposta> <texto, como aparece no JSON>
expect_text() {
  case "$2" in
    *'"isError":true'*) ;;
    *"\"text\":\"$3\""*) return ;;
  esac
  fail "tool $1: esperado \"$3\", resposta: $2"
}

test_tools() {
  local variant=$1 address=$2 language languages=bash answer
  # shellcheck disable=SC2016 # o texto precisa chegar como está
  local text='a; $(id) \"b\" `c` d'
  [ "$variant" = full ] && languages="bash python3 node"
  for language in $languages; do
    answer=$(call_tool "$address" "$language" "{\"text\":\"$text\"}")
    expect_text "$language" "$answer" "$language:$text"
  done

  echo "tools em $languages: ok"
}

# Nenhum processo do mesmo usuário lê os tokens, nem durante a verificação de
# saúde, que é outro processo com o mesmo ambiente. Duas buscas ao mesmo tempo:
# de um processo avulso e de uma tool, que herda todas as variáveis, menos os
# tokens.
test_environ() {
  local address=$1 process tool
  compose exec -T -e WLM_TOKEN= -e SERVER_TOKEN= "$SERVICE" bash /data/bin/environ.sh 8 > "$WORK/environ-process.txt" &
  process=$!
  call_tool "$address" environ "{}" > "$WORK/environ-tool.txt" &
  tool=$!
  check_health || fail "healthcheck reprovado"
  wait "$process" || fail "a busca por tokens falhou"
  wait "$tool" || fail "a tool environ não respondeu"
  equal "busca por tokens" "$(cat "$WORK/environ-process.txt")" "$HIDDEN"
  expect_text environ "$(cat "$WORK/environ-tool.txt")" "$HIDDEN\\n"
  echo "tokens fora do alcance das tools: ok"
}

# expect_same_container <container> <depois de quê>
expect_same_container() {
  local state
  state=$(docker inspect -f '{{.State.Running}} {{.State.OOMKilled}} {{.RestartCount}}' "$1")
  equal "container (ativo, sem memória, reinícios) após $2" "$state" "true false 0"
}

# Uma tool que enche as pastas temporárias recebe erro de disco cheio, e o
# servidor segue atendendo no mesmo container, sem reiniciar. Na imagem completa,
# que tem como criá-los, o mesmo vale para os objetos System V, somados às pastas.
test_full_disk() {
  local variant=$1 address=$2 container=$3 answer path name
  answer=$(call_tool "$address" fill "{}") || answer="sem resposta"
  expect_same_container "$container" "encher as pastas temporárias"
  for path in /tmp /run /dev/shm; do
    case "$answer" in
      *"$path: No space left on device"*) ;;
      *) fail "$path não tem tamanho máximo; resposta: $answer" ;;
    esac
    case "$answer" in
      *"$path: "[1-9]*" empty files"*) ;;
      *) fail "$path não tem quantidade máxima de arquivos; resposta: $answer" ;;
    esac
  done
  case "$answer" in *'"isError":true'*) ;; *) fail "disco cheio não é erro da tool: $answer" ;; esac
  if [ "$variant" = full ]; then
    answer=$(call_tool "$address" ipc "{}") || answer="sem resposta"
    expect_same_container "$container" "criar objetos System V"
    for name in shm msg sem; do
      case "$answer" in
        *"$name: ENOSPC after "[1-9]*) ;;
        *) fail "$name (System V) não tem teto; resposta: $answer" ;;
      esac
    done
    echo "memória, filas e semáforos System V no teto: ok"
  fi
  # Tudo continua lá, como o que uma tool esquece.
  answer=$(call_tool "$address" bash '{"text":"cheio"}')
  expect_text bash "$answer" "bash:cheio"
  compose exec -T "$SERVICE" sh -c 'white-label-mcp healthcheck && rm -r /tmp/wlm-fill /run/wlm-fill /dev/shm/wlm-fill' ||
    fail "healthcheck reprovado com as pastas temporárias cheias"
  echo "/tmp, /run e /dev/shm cheios de dados e de arquivos: ok"
}

# A imagem que um usuário monta com FROM (specs/009, RF-08) roda uma tool com o
# programa que ele instalou. É construída e sobe durante os outros testes.
start_extension() {
  IMAGES+=("$1-extended")
  start_build "extension-$2" "$WORK/extension" "$2" extended --build-arg "BASE=$1" --load -t "$1-extended"
}

# run_extension <imagem> <arquitetura> <PID da construção>
run_extension() {
  finish_build "extension-$2" "$3"
  docker run --detach --pull never --platform "linux/$2" --read-only --name "$ID-extended" \
    --memory 256m --memory-swap 256m "${LIMITS[@]}" \
    --publish 127.0.0.1::8080 --volume "$WORK/data:/data:ro" --env "SERVER_TOKEN=$SERVER_TOKEN" \
    "$1-extended" > /dev/null
}

finish_extension() {
  local answer name="$ID-extended"
  wait_healthy "$name"
  answer=$(call_tool "$(docker port "$name" 8080/tcp)" tree "{}")
  expect_text tree "$answer" 'tools\ntree.yaml\n'
  docker rm --force "$name" > /dev/null
  echo "imagem estendida com FROM: ok"
}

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
      fail "o container $1 não ficou saudável"
    fi
    sleep 0.5
  done
}

# start_compose <imagem> <arquitetura>
start_compose() {
  # A porta 0 deixa o Docker escolher uma livre.
  cat > "$WORK/test.env" <<END
WLM_IMAGE=$1
WLM_PORT=0
WLM_DATA_DIR=$WORK/data
WLM_TOKEN=$GLOBAL_TOKEN
WLM_METRICS_LISTEN=127.0.0.1:9090
END
  # Sem swap extra, que esconderia a falta de memória.
  cat > "$WORK/override.yml" <<END
services:
  $SERVICE:
    memswap_limit: $MEMORY
    environment:
      SERVER_TOKEN: $SERVER_TOKEN
END
  export DOCKER_DEFAULT_PLATFORM="linux/$2"
  compose up --detach --pull never --wait --wait-timeout 60 > "$WORK/up.log" 2>&1 || {
    cat "$WORK/up.log" >&2
    fail "o container não ficou saudável"
  }
}

# stop_compose <container>
stop_compose() {
  compose stop > /dev/null 2>&1
  equal "código de saída após SIGTERM" "$(docker inspect -f '{{.State.ExitCode}}' "$1")" 0
  compose down --volumes > /dev/null 2>&1
  rm "$WORK/test.env"
  unset DOCKER_DEFAULT_PLATFORM
}

test_container() {
  local variant=$1 arch=$2 image="$ID:$1-$2" container address extension
  echo "imagem $variant, linux/$arch: construindo"
  IMAGES+=("$image")
  start_build "$variant-$arch" . "$arch" "$variant" --load -t "$image" \
    --label "org.opencontainers.image.version=$VERSION" --label "org.opencontainers.image.revision=$REVISION"
  finish_build "$variant-$arch" "$!"
  equal "arquitetura da imagem" "$(docker image inspect -f '{{.Architecture}}' "$image")" "$arch"
  equal "usuário da imagem" "$(docker image inspect -f '{{.Config.User}}' "$image")" 10001:10001
  start_extension "$image" "$arch"
  extension=$!

  # Sem servidor no container, a checagem de saúde precisa falhar.
  if docker run --rm --pull never --platform "linux/$arch" --name "$ID-probe" \
    --memory 64m --memory-swap 64m "${LIMITS[@]}" "$image" healthcheck 2> /dev/null; then
    fail "healthcheck aprovado sem servidor"
  fi

  # Sem compose nem pasta montada, sobe com a /data vazia da própria imagem. A
  # memória é a da meta de carga; sem swap, passar dela mata o servidor.
  docker run --detach --pull never --platform "linux/$arch" --read-only --name "$ID-alone" \
    --memory 32m --memory-swap 32m "${LIMITS[@]}" "$image" > /dev/null
  wait_healthy "$ID-alone"
  if [ "$arch" = "$NATIVE" ]; then
    docker exec "$ID-alone" bash -c "$FLOOD" || fail "o servidor não resistiu a cabeçalhos sem fim em 32 MB"
    equal "container após cabeçalhos sem fim" "$(docker inspect -f '{{.State.Running}} {{.State.OOMKilled}}' "$ID-alone")" "true false"
  fi
  docker rm --force "$ID-alone" > /dev/null

  start_compose "$image" "$arch"
  run_extension "$image" "$arch" "$extension"
  container=$(compose ps --quiet "$SERVICE")
  equal "HEALTHCHECK" "$(docker inspect -f '{{.State.Health.Status}}' "$container")" healthy
  compose exec -T "$SERVICE" sh -c "$CHECKS" sh "$variant"
  compose exec -T --user 0:0 "$SERVICE" sh -c "$STATIC"
  address=$(compose port "$SERVICE" 8080)
  equal "/healthz" "$(curl --silent --show-error --fail --max-time 5 "http://$address/healthz")" ok

  # A proteção é do kernel. Sob emulação, o processo visto por ele é o emulador.
  if [ "$arch" = "$NATIVE" ]; then
    test_environ "$address"
  else
    echo "tokens fora do alcance das tools: não testado sob emulação"
  fi
  test_tools "$variant" "$address"
  test_full_disk "$variant" "$address" "$container"
  finish_extension
  report "$variant" "$arch" "$container"

  stop_compose "$container"
  if [ -n "$SAVE" ]; then docker save --output "$SAVE/$variant-$arch.tar" "$image"; fi
}

# Roteiro curto em uma imagem publicada.
test_published() {
  local image=$1 variant=$2 arch=$3 version=$4 container address answer
  equal "arquitetura da imagem" "$(docker image inspect -f '{{.Architecture}}' "$image")" "$arch"
  equal "usuário da imagem" "$(docker image inspect -f '{{.Config.User}}' "$image")" 10001:10001
  start_compose "$image" "$arch"
  container=$(compose ps --quiet "$SERVICE")
  equal "HEALTHCHECK" "$(docker inspect -f '{{.State.Health.Status}}' "$container")" healthy
  compose exec -T "$SERVICE" sh -c "$CHECKS" sh "$variant"
  equal "versão" "$(compose exec -T "$SERVICE" white-label-mcp --version)" "white-label-mcp $version"
  address=$(compose port "$SERVICE" 8080)

  answer=$(initialize "$address")
  case "$answer" in
    *'"protocolVersion":"2025-11-25"'*) ;;
    *) fail "initialize: $answer" ;;
  esac
  answer=$(request "$address" tools/list "")
  case "$answer" in *'"name":"bash"'*) ;; *) fail "tools/list: $answer" ;; esac
  echo "initialize e tools/list: ok"

  test_tools "$variant" "$address"
  stop_compose "$container"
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
USAGE="uso: scripts/test-image.sh [amd64|arm64]... ou --published <imagem> <minimal|full> <amd64|arm64> <versão>"
PUBLISHED=()
if [ "${1:-}" = --published ]; then
  [ "$#" -eq 5 ] || fail "$USAGE"
  case "$3" in minimal | full) ;; *) fail "$USAGE" ;; esac
  PUBLISHED=("$2" "$3" "$4" "$5")
  set -- "$4"
fi
ARCHS=("$@")
[ "$#" -gt 0 ] || ARCHS=(amd64 arm64)
for arch in "${ARCHS[@]}"; do
  case "$arch" in amd64 | arm64) ;; *) fail "$USAGE" ;; esac
done

write_content
test_compose_file
# O limite de memória do compose de referência, em bytes.
MEMORY=$(sed -n 's/^ *mem_limit: "\([0-9]*\)"$/\1/p' "$WORK/default.yml")
[ -n "$MEMORY" ] || fail "o compose não limita a memória"
if [ "${#PUBLISHED[@]}" -gt 0 ]; then
  test_published "${PUBLISHED[@]}"
  exit
fi

VERSION=$(./scripts/release.sh version)
REVISION=$(git rev-parse HEAD)
[ -z "$SAVE" ] || mkdir -p "$SAVE"
compile
start_cache_test
CACHE_TEST=$!
for variant in $VARIANTS; do
  for arch in "${ARCHS[@]}"; do test_container "$variant" "$arch"; done
done
finish_cache_test "$CACHE_TEST"
