#!/usr/bin/env bash
# Teste de carga: roda a imagem mínima com o compose de referência, 1 núcleo e
# 32 MB, com 200 clientes e o cache quase cheio (specs/010, RF-09 a RF-12).
#
# Uso: tests/load/run.sh [--image <imagem>] [stateless|session|http-sse]...
#      tests/load/run.sh --self-test
#      tests/load/run.sh --endurance [duração, como 60s, 10m ou 1h] [--pressure] [--image <imagem>]
#      tests/load/run.sh --endurance --self-test
#
# `--endurance` é o teste de resistência, de 1 hora sem outra duração; ver
# endurance.sh. O resto deste texto é sobre o teste de carga.
#
# Sem tipo de cliente, mede os três, cada um em um container novo. `--image` usa
# uma imagem pronta, em vez de construir a do código atual. `--self-test` leva
# cerca de dois minutos e confere que o teste reprova uma meta não atingida, um
# erro de requisição, a queda do servidor e a falta de memória.
#
# Cada tipo leva cerca de um minuto, em três fases (ver generator.rs):
#   fixed  35 s a 330 requisições por segundo, 10% acima da meta. Passa por uma
#          checagem da pasta, que ocorre a cada 30 s, e dá cerca de 11.600
#          amostras: 580 acima do p95 e 116 acima do p99.
#   max    10 s com todos os clientes sem pausa: a vazão máxima. Mostra também
#          quanto o gerador aguenta.
#   tools  10 s com 20 chamadas por segundo de uma tool curta. Informativa: só
#          erro ou queda reprova.
#
# Reprova sempre: erro de requisição, falta de memória, queda ou reinício. Vazão
# e latência fora da meta reprovam na hora; no CI, só depois de três tentativas,
# porque as máquinas de lá variam.
#
# O relatório fica em target/load/: report.txt, report.json e, por tipo de
# cliente, os eventos do log do servidor, menos os de requisição.
#
# O gerador roda em outro container, na mesma rede, com limites próprios. Pela
# porta publicada, a medida incluiria o encaminhamento do Docker.
#
# Compatível com o bash 3.2 do macOS.
set -euo pipefail
cd "$(dirname "$0")/../.."
# shellcheck source=scripts/env.sh
. scripts/env.sh
umask 022

HERE=tests/load
OUTPUT=target/load
SERVICE=white-label-mcp
ALL_CLIENTS="stateless session http-sse"

# Metas de specs/000 (RNF-01 e RNF-02). Só o --self-test as troca, por outras
# impossíveis.
MIN_RATE=300
MAX_P95_MS=20
MEMORY=32m

RATE=330
FIXED_SECONDS=35
MAX_SECONDS=10
TOOLS_RATE=20
TOOLS_SECONDS=10
ATTEMPTS=1
[ "${CI:-}" != true ] || ATTEMPTS=3

die() {
  echo "ERRO: $*" >&2
  exit 1
}

usage() {
  echo "uso: tests/load/run.sh [--image <imagem>] [stateless|session|http-sse]..." >&2
  echo "     tests/load/run.sh --self-test" >&2
  echo "     tests/load/run.sh --endurance [60s|10m|1h] [--pressure] [--image <imagem>]" >&2
  echo "     tests/load/run.sh --endurance --self-test" >&2
  exit 2
}

IMAGE=""
SELF_TEST=""
ENDURANCE=""  # segundos do teste de resistência
PRESSURE=""   # repete o pior momento da memória; ver endurance.sh
CLIENTS=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --image)
      [ "$#" -gt 1 ] || usage
      IMAGE=$2
      shift
      ;;
    --self-test) SELF_TEST=yes ;;
    --endurance)
      ENDURANCE=3600
      if [[ "${2:-}" =~ ^([1-9][0-9]{0,5})([smh])$ ]]; then
        ENDURANCE=${BASH_REMATCH[1]}
        case "${BASH_REMATCH[2]}" in m) ENDURANCE=$((ENDURANCE * 60)) ;; h) ENDURANCE=$((ENDURANCE * 3600)) ;; esac
        shift
      fi
      [ "$ENDURANCE" -ge 60 ] || usage
      ;;
    --pressure) PRESSURE=yes ;;
    stateless | session | http-sse) CLIENTS="$CLIENTS $1" ;;
    *) usage ;;
  esac
  shift
done
# A resistência usa sempre os três tipos.
if [ -n "$ENDURANCE" ]; then
  [ -z "$CLIENTS" ] || usage
  OUTPUT=target/endurance
fi
[ -n "$CLIENTS" ] || CLIENTS=$ALL_CLIENTS
# O autoteste já escolhe o que acrescentar à carga.
[ -z "$PRESSURE" ] || { [ -n "$ENDURANCE" ] && [ -z "$SELF_TEST" ]; } || usage

for tool in docker jq; do
  command -v "$tool" >/dev/null 2>&1 || die "ferramenta ausente: $tool"
done

# Um .env ou variável de quem roda não pode mudar o que é medido.
ID="${WLM_LOAD_ID:-wlm-test-load}-$$-$RANDOM"
for name in "${!WLM_@}" "${!COMPOSE_@}" TRUSTED_PROXIES; do unset "$name"; done

WORK=$(mktemp -d "${TMPDIR:-/tmp}/wlm-load.XXXXXX")
SERVER="$ID-server"
GENERATOR="$ID-generator"
OWN_IMAGES=()

compose() {
  docker compose -p "$ID" --env-file "$WORK/test.env" -f docker-compose.yml -f "$WORK/override.yml" "$@"
}

cleanup() {
  local status=$?
  trap - EXIT
  set +e
  # shellcheck disable=SC2046 # a lista é separada por linhas
  kill $(jobs -pr) 2>/dev/null
  docker rm --force "$GENERATOR" >/dev/null 2>&1
  [ ! -f "$WORK/override.yml" ] || compose down --volumes --timeout 5 >/dev/null 2>&1
  docker volume rm "$ID-data" >/dev/null 2>&1
  if [ "${#OWN_IMAGES[@]}" -gt 0 ]; then docker image rm "${OWN_IMAGES[@]}" >/dev/null 2>&1; fi
  rm -rf "$WORK"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' HUP INT TERM

# --- Preparação ------------------------------------------------------------------

# A máquina de desenvolvimento é dividida com outros projetos; a do CI, não.
BUILD_LIMITS=()
[ "${CI:-}" = true ] || BUILD_LIMITS=(
  --resource memory=3g --resource memory-swap=3g
  --resource cpu-period=100000 --resource cpu-quota=200000
)

# build <alvo> <arquivo do Docker>
build() {
  docker buildx build --progress=plain --provenance=false --load ${BUILD_LIMITS[@]+"${BUILD_LIMITS[@]}"} \
    --build-context "load=$HERE" --target "$1" --tag "$ID:$1" --file "$2" . >"$WORK/build.log" 2>&1 || {
    tail -n 40 "$WORK/build.log" >&2
    die "a construção de \"$1\" falhou"
  }
  OWN_IMAGES+=("$ID:$1")
}

# generator <argumento>...
# Sem capacidades nem escrita, e com teto de tudo: 200 clientes ocupam pouco.
generator() {
  docker run --rm --name "$GENERATOR" --network "${NETWORK:-none}" --read-only --cap-drop ALL \
    --security-opt no-new-privileges --memory 512m --memory-swap 512m --cpus 2 --pids-limit 512 \
    ${VOLUME[@]+"${VOLUME[@]}"} "$ID:generator" "$@"
}

echo "preparando as imagens e o conteúdo"
cat Dockerfile "$HERE/generator.Dockerfile" >"$WORK/Dockerfile"
build generator "$WORK/Dockerfile"
if [ -z "$IMAGE" ]; then
  build minimal Dockerfile
  IMAGE="$ID:minimal"
fi

if [ -z "$ENDURANCE" ]; then
  mkdir "$WORK/data"
  VOLUME=(--user "$(id -u):$(id -g)" --volume "$WORK/data:/data")
  generator content /data
  VOLUME=()
fi
NETWORK="${ID}_default"

# O swap igual à memória proíbe o uso dele. Sem reinício, uma queda aparece.
cat >"$WORK/override.yml" <<END
services:
  $SERVICE:
    image: $IMAGE
    pull_policy: never
    container_name: $SERVER
    restart: "no"
    ports: !reset []
    memswap_limit: \${WLM_MEMORY}
END
[ -z "$PRESSURE" ] || cat >>"$WORK/override.yml" <<END
    healthcheck:
      interval: 1s
END
[ -z "$ENDURANCE" ] || cat >>"$WORK/override.yml" <<END
    volumes:
      - content:/data:ro
volumes:
  content:
    external: true
    name: $ID-data
END

rm -rf "$OUTPUT"
mkdir -p "$OUTPUT"

# --- Medição ----------------------------------------------------------------------

# Memória e CPU do container do servidor, em JSON; `null` se ele não está no ar.
# `in_use` é o que o kernel não pode retomar. O pico inclui o cache de arquivos,
# que ele descarta quando falta espaço.
usage_of_server() {
  local text
  # shellcheck disable=SC2016 # expande no container
  text=$(docker exec "$SERVER" sh -c 'cd /sys/fs/cgroup && echo "peak $(cat memory.peak)" &&
    grep -E "^(anon|kernel|sock) " memory.stat && sed "s/^/event_/" memory.events &&
    grep "^usage_usec " cpu.stat' 2>/dev/null) || {
    echo null
    return
  }
  jq -Rn '[inputs | split(" ") | {(.[0]): (.[1] | tonumber)}] | add
    | {peak, in_use: (.anon + .kernel + .sock), limit_hits: .event_max,
       oom_kills: .event_oom_kill, cpu_us: .usage_usec}' <<<"$text"
}

# phase <fase> <cliente> <segundos> [taxa]: resultado do gerador, em JSON. Sem
# ele, nem os primeiros clientes foram atendidos.
phase() {
  local name=$1
  shift
  if ! generator run "$SERVICE:8080" "$1" "$name" "${@:2}" 2>"$WORK/$name.err"; then
    jq -Rs '{errors: 1, error_samples: [.[:400] | gsub("^ERRO: |\\s+$"; "")]}' <"$WORK/$name.err"
  fi
}

start_server() {
  if ! compose up --detach --wait --wait-timeout 60 >"$WORK/up.log" 2>&1; then
    cat "$WORK/up.log" >&2
    die "o servidor não iniciou"
  fi
}

# Situação do container do servidor, em JSON.
state_of_server() {
  docker inspect "$SERVER" --format '{"running":{{.State.Running}},"oom_killed":{{.State.OOMKilled}},"exit_code":{{.State.ExitCode}},"restarts":{{.RestartCount}},"memory_limit":{{.HostConfig.Memory}},"swap_limit":{{.HostConfig.MemorySwap}},"cpus":{{.HostConfig.NanoCpus}}}'
}

machine() { docker info --format '{{.NCPU}} CPUs, {{.Architecture}}, Linux {{.KernelVersion}}'; }
commit() { git rev-parse HEAD 2>/dev/null || true; }

DISTURBANCE=""  # função que atrapalha a fase `fixed`, no --self-test

# measure <cliente>: mede em um container novo. O resultado fica em
# $WORK/result.json.
measure() {
  local client=$1 before after_fixed after_max after_tools
  printf 'WLM_DATA_DIR=%s\nWLM_MEMORY=%s\nWLM_CPUS=1\n' "$WORK/data" "$MEMORY" >"$WORK/test.env"
  [ -z "$DISTURBANCE" ] || echo "WLM_REFRESH_INTERVAL=1s" >>"$WORK/test.env"
  start_server
  before=$(usage_of_server)
  [ "$(jq '.peak != null' <<<"$before")" = true ] || die "o kernel não informa memory.peak (cgroup v2, Linux 5.19)"

  if [ -n "$DISTURBANCE" ]; then (sleep 3 && "$DISTURBANCE") & fi
  phase fixed "$client" "$FIXED_SECONDS" "$RATE" >"$WORK/fixed.json"
  after_fixed=$(usage_of_server)
  phase max "$client" "$MAX_SECONDS" >"$WORK/max.json"
  after_max=$(usage_of_server)
  phase tools "$client" "$TOOLS_SECONDS" "$TOOLS_RATE" >"$WORK/tools.json"
  after_tools=$(usage_of_server)

  state_of_server >"$WORK/container.json"
  { docker logs "$SERVER" 2>&1 | grep -vE '"event":"(request|tool)"' | tail -n 200; } >"$OUTPUT/$client.log" || true
  compose down --volumes --timeout 15 >/dev/null 2>&1

  jq -n --arg client "$client" \
    --slurpfile fixed "$WORK/fixed.json" --slurpfile max "$WORK/max.json" \
    --slurpfile tools "$WORK/tools.json" --slurpfile container "$WORK/container.json" \
    --argjson before "$before" --argjson after_fixed "$after_fixed" \
    --argjson after_max "$after_max" --argjson after_tools "$after_tools" '
    {client: $client, fixed: $fixed[0], max: $max[0], tools: $tools[0],
     container: ($container[0] | .cpus /= 1e9),
     memory: {
       started: $before, after_fixed: $after_fixed, after_max: $after_max, after_tools: $after_tools},
     server_cpu_us_per_request:
       (if $after_max and $after_fixed and ($max[0].completed // 0) > 0
        then ($after_max.cpu_us - $after_fixed.cpu_us) / $max[0].completed | round else null end)}
    ' >"$WORK/result.json"
}

# Acrescenta ao resultado os motivos de reprovação: `fatal` reprova sempre, e
# `goals` pode ter nova tentativa.
judge() {
  jq --argjson rate "$MIN_RATE" --argjson p95 "$MAX_P95_MS" '
    def phases: {"taxa fixa": .fixed, "vazão máxima": .max, "tools": .tools} | to_entries[];
    . + {
      fatal: [
        (phases | select(.value.errors > 0)
          | "\(.value.errors) erro(s) na fase \(.key): \(.value.error_samples[0])"),
        (.container
          | (select(.oom_killed) | "faltou memória no container"),
            (select(.running | not) | "o servidor caiu, com o código \(.exit_code)"),
            (select(.restarts > 0) | "o servidor reiniciou \(.restarts) vez(es)")),
        (.memory.after_tools // .memory.after_max // .memory.after_fixed // {}
          | select((.oom_kills // 0) > 0) | "\(.oom_kills) processo(s) encerrado(s) por falta de memória")
      ],
      goals: [
        (phases | select(.key != "tools" and .value.requests_per_second != null)
          | select(.value.requests_per_second < $rate)
          | "\(.key): \(.value.requests_per_second) req/s, abaixo de \($rate)"),
        (.fixed.latency_ms.p95 // empty | select(. >= $p95) | "p95 de \(.) ms; a meta é menos de \($p95) ms")
      ]
    }' "$WORK/result.json" >"$WORK/judged.json"
}

# describe: o resultado em texto.
describe() {
  jq -r '
    def mb: if . == null then "?" else (. / 1048576 * 10 | round / 10 | tostring) + " MB" end;
    def ms: "p50 \(.p50) ms, p95 \(.p95) ms, p99 \(.p99) ms, máximo \(.max) ms";
    def errors: "erros \(.errors)" + (if (.unsent // 0) > 0 then ", não enviadas \(.unsent)" else "" end);
    def line($name): if .latency_ms == null then "  \($name): sem medida, \(errors)"
      else "  \($name): \(.requests_per_second) req/s, \(errors)\n    \(.latency_ms | ms)" end;
    .client + ({stateless: " (2026-07-28)", session: " (2025-11-25)", "http-sse": " (2024-11-05)"}[.client] // ""),
    (.fixed | line("taxa fixa")),
    (.max | line("vazão máxima")),
    (.tools | line("tools (informativo)")),
    "  memória: pico \(.memory.after_max.peak | mb) com conteúdo e \(.memory.after_tools.peak | mb) com tools, de \(.container.memory_limit | mb); em uso, sem o cache de arquivos, \(.memory.after_max.in_use | mb)",
    "  limite de memória atingido e contornado \(.memory.after_tools.limit_hits // "?") vez(es); encerrados por falta de memória: \(.memory.after_tools.oom_kills // "?"); reinícios: \(.container.restarts)",
    "  CPU do servidor por requisição: \(.server_cpu_us_per_request // "?") µs",
    "  gerador: \(.max.generator.cpu_cores // "?") de 2 núcleos na vazão máxima; atraso no envio à taxa fixa, p95 \(.fixed.generator.send_lag_ms.p95 // "?") ms",
    (.fatal[] | "  REPROVADO: \(.)"), (.goals[] | "  FORA DA META: \(.)")
    ' "$1"
}

# assess <cliente>: mede e julga, com novas tentativas se só as metas falharem.
# O número da última fica em ATTEMPT.
assess() {
  for ((ATTEMPT = 1; ATTEMPT <= ATTEMPTS; ATTEMPT++)); do
    echo "medindo $1, tentativa $ATTEMPT de $ATTEMPTS"
    measure "$1"
    judge
    jq --argjson attempt "$ATTEMPT" '. + {attempt: $attempt}' "$WORK/judged.json" >>"$WORK/all.json"
    describe "$WORK/judged.json" | tee -a "$OUTPUT/report.txt"
    if jq -e '.fatal + .goals == []' "$WORK/judged.json" >/dev/null; then return 0; fi
    if [ "$ATTEMPT" -eq "$ATTEMPTS" ] || jq -e '.fatal != []' "$WORK/judged.json" >/dev/null; then
      return 1
    fi
  done
}

# --- Resistência ---------------------------------------------------------------------

if [ -n "$ENDURANCE" ]; then
  # shellcheck source=tests/load/endurance.sh
  . "$HERE/endurance.sh"
  if [ -n "$SELF_TEST" ]; then
    test_endurance
  else
    run_endurance "$ENDURANCE"
  fi
  exit
fi

# --- Autoteste -----------------------------------------------------------------------

remove_a_resource() { rm "$WORK/data/resources/nota-00.md"; }
kill_the_server() { docker kill "$SERVER" >/dev/null; }

# expect_failure <caso> <campo> <texto que o motivo contém> <tentativas>
expect_failure() {
  printf '\n==> deve reprovar com %s\n' "$1"
  if assess stateless; then die "não reprovou com $1"; fi
  jq -e --arg text "$3" ".$2 | any(contains(\$text))" "$WORK/judged.json" >/dev/null ||
    die "reprovou com $1, mas por outro motivo"
  [ "$ATTEMPT" -eq "$4" ] || die "com $1, parou na tentativa $ATTEMPT, não na $4"
  echo "ok: reprovou com $1, na tentativa $ATTEMPT"
}

if [ -n "$SELF_TEST" ]; then
  FIXED_SECONDS=5
  MAX_SECONDS=2
  TOOLS_SECONDS=2
  ATTEMPTS=3
  MIN_RATE=1000000
  expect_failure "vazão abaixo da meta" goals "req/s, abaixo de" 3
  MIN_RATE=300 MAX_P95_MS=0.001
  expect_failure "latência acima da meta" goals "p95 de" 3
  MAX_P95_MS=20 DISTURBANCE=kill_the_server
  expect_failure "a queda do servidor" fatal "o servidor caiu" 1
  DISTURBANCE="" MEMORY=14m
  expect_failure "falta de memória" fatal "faltou memória" 1
  MEMORY=32m DISTURBANCE=remove_a_resource
  expect_failure "erro de requisição" fatal "erro(s) na fase taxa fixa" 1
  printf '\nautoteste aprovado\n'
  exit
fi

# --- Rodada ---------------------------------------------------------------------------

RESULT=aprovado
for client in $CLIENTS; do
  assess "$client" || RESULT=reprovado
done

jq -s --arg result "$RESULT" --argjson rate "$MIN_RATE" --argjson p95 "$MAX_P95_MS" \
  --arg machine "$(machine)" --arg commit "$(commit)" '
  {result: $result, commit: $commit, machine: $machine,
   goals: {requests_per_second_min: $rate, p95_ms_below: $p95, clients: 200, memory: "32 MB", cpus: 1},
   measurements: .}' "$WORK/all.json" >"$OUTPUT/report.json"
{
  echo "metas: $MIN_RATE req/s ou mais, p95 abaixo de $MAX_P95_MS ms, nenhum erro, 200 clientes, 1 núcleo e 32 MB"
  echo "resultado: $RESULT"
} | tee -a "$OUTPUT/report.txt"
[ "$RESULT" = aprovado ]
