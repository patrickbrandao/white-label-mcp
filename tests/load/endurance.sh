# shellcheck shell=bash
# shellcheck disable=SC2034,SC2154 # variáveis comuns a run.sh, que o carrega
# Teste de resistência (specs/010, RF-24): a parte de run.sh para `--endurance`.
#
# O roteiro da carga está em endurance.rs, e as regras do resultado, em
# endurance.jq. Resumo:
# - o tempo se divide em ciclos de 30 s a 2 min. Os últimos 9 s de cada um são de
#   pausa, e o cache precisa ser liberado;
# - o aquecimento é fixado antes, pela duração pedida: ciclos inteiros, ao menos
#   um, até somar um doze avos dela. Vem antes da medição, não dentro dela;
# - crescimento é a mediana do último quarto dos ciclos contra a do primeiro;
# - antes e depois da carga, sem clientes, os descritores e os processos precisam
#   ser os mesmos.
#
# `--pressure` repete a cada segundo o pior momento da memória, para que poucos
# minutos bastem para acusá-lo. O Docker roda a verificação de saúde dentro do
# container, e o processo que a inicia (`runc init`) ocupa ali de 4 a 9 MB por
# alguns milissegundos. Pela imagem, isso ocorre a cada 30 s: em um minuto de
# carga são duas ou três vezes, e uma falta de memória quase nunca aparece. Aqui
# são sessenta, com uma rajada de tools ao mesmo tempo. Limites e metas são os
# mesmos.
#
# O padrão, de 1 h, leva cerca de 70 min com o aquecimento e o preparo; `60s`,
# menos de 3 min. `--self-test` leva cerca de 9 min: confere que uma medição sem
# falha é aprovada, e que vazamento de memória, de descritores e um erro no meio
# da carga reprovam. Não roda no CI.
#
# Em target/endurance/ ficam report.txt, report.json, as medidas de cada momento
# (samples.jsonl e events.jsonl) e server.log, sem os eventos de requisição.
#
# O conteúdo fica em um volume do Docker, e não em uma pasta da máquina: a pasta
# compartilhada do Docker Desktop pode entregar dados antigos após uma troca
# (specs/006, riscos conhecidos).

MAX_GROWTH=10
CACHE_BYTES=$((16 * 1024 * 1024))

# Roda dentro do container do servidor, porque só lá se veem os processos dele.
# É um processo só, que não cria outros além do `sleep`, e a memória dele quase
# não varia. Como root, sem nenhuma capacidade: o Linux só mostra a ele os
# descritores de um processo protegido.
# shellcheck disable=SC2016 # expande no container
SAMPLER='
cd /sys/fs/cgroup || exit
while :; do
  read -r now _ </proc/uptime
  line="\"t\":$now"
  while read -r key value; do
    case $key in anon | file | kernel | sock | shmem | slab_reclaimable) line="$line,\"$key\":$value" ;; esac
  done <memory.stat
  read -r value <memory.peak
  line="$line,\"peak\":$value"
  while read -r key value; do
    case $key in
      max) line="$line,\"limit_hits\":$value" ;;
      oom_kill) line="$line,\"oom_kills\":$value" ;;
    esac
  done <memory.events
  while read -r key value _; do
    case $key in
      VmRSS:) line="$line,\"rss\":$((value * 1024))" ;;
      RssAnon:) line="$line,\"rss_anon\":$((value * 1024))" ;;
      Threads:) line="$line,\"threads\":$value" ;;
    esac
  done </proc/1/status
  set -- /proc/1/fd/*
  line="$line,\"descriptors\":$#"
  processes=0
  zombies=
  for folder in /proc/[0-9]*; do
    { read -r value <"$folder/stat"; } 2>/dev/null || continue
    [ "${folder#/proc/}" != $$ ] || continue
    processes=$((processes + 1))
    case $value in *") Z "*) zombies="$zombies,${folder#/proc/}" ;; esac
  done
  echo "{$line,\"processes\":$processes,\"zombies\":[${zombies#,}]}"
  sleep 2
done'

# Ocupa mais 200 KB por segundo, sem nunca devolver. Só no --self-test.
# shellcheck disable=SC2016 # expande no container
MEMORY_LEAK='while :; do printf -v part "%*s" 200000 ""; all+=("$part"); sleep 1; done'

# json_lines <arquivo>: só as linhas inteiras. A última pode ter sido cortada.
json_lines() { jq -cR 'fromjson? // empty' "$1"; }

# endure <segundos> <none|tools|memory|descriptors|error>: mede em um container
# novo.
endure() {
  local seconds=$1 injection=$2 logs sampler
  local VOLUME=() NETWORK=none
  docker volume create "$ID-data" >/dev/null
  printf 'WLM_MEMORY=%s\nWLM_CPUS=1\nWLM_METRICS_LISTEN=0.0.0.0:9090\n' "$MEMORY" >"$WORK/test.env"
  generator endurance-settings >>"$WORK/test.env"
  VOLUME=(--volume "$ID-data:/data")
  generator endurance-content /data
  start_server

  docker logs --follow "$SERVER" 2>&1 |
    grep --line-buffered -vE '"event":"(request|tool)"' >"$OUTPUT/server.log" &
  logs=$!
  docker exec --user 0 "$SERVER" sh -c "$SAMPLER" >"$OUTPUT/samples.jsonl" 2>"$WORK/sampler.err" &
  sampler=$!
  if [ "$injection" = memory ]; then docker exec --detach "$SERVER" bash -c "$MEMORY_LEAK"; fi
  NETWORK="${ID}_default"
  if ! generator endurance "$SERVICE:8080" "$SERVICE:9090" /data "$seconds" "$injection" \
    >"$OUTPUT/events.jsonl" 2>"$WORK/generator.err"; then
    jq -cRs '{type: "total", error_samples: [.[-400:] | gsub("\\s+$"; "")]}' \
      <"$WORK/generator.err" >>"$OUTPUT/events.jsonl"
  fi
  state_of_server >"$WORK/container.json"
  compose down --timeout 15 >/dev/null 2>&1
  # As duas terminam com o container.
  wait "$logs" "$sampler" || true
  docker volume rm "$ID-data" >/dev/null
}

# judge_endurance [filtro]: grava o resultado em $WORK/judged.json. O filtro
# altera as medidas antes, para o --self-test.
judge_endurance() {
  local file
  for file in events samples; do json_lines "$OUTPUT/$file.jsonl" >"$WORK/$file.json"; done
  json_lines "$OUTPUT/server.log" >"$WORK/log.json"
  jq -n --slurpfile events "$WORK/events.json" --slurpfile samples "$WORK/samples.json" \
    --slurpfile log "$WORK/log.json" --slurpfile container "$WORK/container.json" \
    '{events: $events, samples: $samples, log: $log, container: $container[0]}' |
    jq "${1:-.}" >"$WORK/measures.json"
  jq --argjson rate "$MIN_RATE" --argjson p95 "$MAX_P95_MS" --argjson growth "$MAX_GROWTH" \
    --argjson cache "$CACHE_BYTES" \
    ".events as \$events | .samples as \$samples | .log as \$log | .container as \$container |
$(cat "$HERE/endurance.jq")" "$WORK/measures.json" >"$WORK/judged.json"
}

describe_endurance() {
  jq -r '
    def mb: if . == null then "?" else . / 1048576 * 10 | round / 10 end;
    def line($name; f): "  \($name): \(.start | f) → \(.middle | f) → \(.end | f), máximo \(.max | f); variação \(.growth_percent // "?")%";
    def list: to_entries[] | "  \(.key): \(.value)";
    (select(.values)
      | "aquecimento de \(.seconds.warm_up) s, medição de \(.seconds.measured) s em ciclos de \(.seconds.cycle) s",
        "começo → meio → fim, em medianas de \(.compared_cycles) ciclo(s):",
        (.values
          | (.memory_in_use | line("memória em uso, sem o cache de arquivos (MB)"; mb)),
            (.memory_rss_anon | line("memória do processo (MB)"; mb)),
            (.memory_rss | line("RSS do processo, com o binário (MB)"; mb)),
            (.cache_bytes | line("cache de conteúdo (MB)"; mb)),
            (.descriptors | line("descritores"; .)), (.sessions | line("sessões"; .)),
            (.connections | line("conexões"; .)), (.processes | line("processos"; .)),
            (.threads | line("threads"; .))),
        "em repouso, antes → depois: descritores \(.at_rest.descriptors.before) → \(.at_rest.descriptors.after), processos \(.at_rest.processes.before) → \(.at_rest.processes.after), memória \(.at_rest.in_use.before | mb) → \(.at_rest.in_use.after | mb) MB",
        "pico do container, com o cache de arquivos: \(.memory_peak | mb) MB; limite atingido e contornado \(.limit_hits) vez(es)",
        "conteúdo: \(.requests_per_second) req/s; pior janela: p95 \(.worst_window.latency_ms.p95) ms, p99 \(.worst_window.latency_ms.p99) ms",
        "tools: p95 \(.tools_latency_ms.p95) ms",
        "requisições dos 200 clientes, com o aquecimento: \(.requests_total)", (.requests | list),
        "trocas de arquivo conferidas; a mais lenta apareceu em \(.slowest_change_ms) ms:", (.changes | list),
        "erros esperados: \(.expected_errors) leituras de arquivo apagado; \(.broken_files_in_log) arquivos quebrados no log",
        "avisos de mudança recebidos: \(.notices); liberações por ociosidade: \(.idle_releases)",
        "clientes:", (.clients | list),
        "erros: \(.errors)"),
    (.failures[] | "REPROVADO: \(.)"),
    "resultado: \(.result)"
    ' "$WORK/judged.json"
}

# --- Autoteste -----------------------------------------------------------------------

# expect_verdict <caso> <texto que o motivo contém>
expect_verdict() {
  if ! jq -e --arg text "$2" '.result == "reprovado" and (.failures | any(contains($text)))' \
    "$WORK/judged.json" >/dev/null; then
    describe_endurance >&2
    die "não reprovou com $1"
  fi
  echo "ok: reprovou com $1: $(jq -r --arg text "$2" \
    '[.failures[] | select(contains($text))][0] | .[:160]' "$WORK/judged.json")"
}

# altered <caso> <filtro> <texto do motivo>: julga de novo a medição aprovada, com
# as medidas alteradas. Só o motivo esperado pode aparecer.
altered() {
  judge_endurance "$2"
  expect_verdict "$1" "$3"
  if ! jq -e '.failures | length == 1' "$WORK/judged.json" >/dev/null; then
    describe_endurance >&2
    die "com $1, reprovou também por outro motivo"
  fi
}

test_endurance() {
  local seconds=60 last_cycle
  printf '\n==> sem falha, deve aprovar\n'
  endure "$seconds" none
  judge_endurance
  describe_endurance
  jq -e '.result == "aprovado"' "$WORK/judged.json" >/dev/null || die "reprovou uma medição sem falha"

  printf '\n==> a mesma medição, com as medidas alteradas\n'
  # shellcheck disable=SC2016 # variáveis do jq
  last_cycle='(.events | map(select(.type == "plan"))[0]
    | [.start + .cycle * (.warm_cycles + .cycles - 1), .start + .cycle * (.warm_cycles + .cycles)]) as $last
    | (.samples[] | select(.t >= $last[0] and .t < $last[1]))'
  altered "a memória do processo 20% maior no fim" "$last_cycle.rss_anon *= 1.2" "memória do processo"
  altered "mais processos no fim" "$last_cycle.processes += 5" "processos: de"
  altered "um reinício" '.container.restarts = 1' "reiniciou"
  altered "a queda do servidor" '.container.running = false' "o servidor caiu"
  altered "falta de memória" '.samples[-1].oom_kills = 1' "por falta de memória"
  altered "um processo zumbi" '.samples[10:12][].zombies = [77]' "zumbi"
  altered "uma janela lenta" '(.events[] | select(.type == "window")).latency_ms.p95 = 20' "p95 de 20 ms"
  altered "um alerta no log" '.log += [{level: "error", event: "x"}]' "inesperado"
  altered "metade das medidas perdida" \
    '.samples |= (to_entries | map(select(.key % 2 == 0).value))' "medição incompleta"

  # Com mais memória, o vazamento aparece como crescimento, e não como falta dela.
  MEMORY=64m
  printf '\n==> vazamento de memória, 200 KB por segundo\n'
  endure "$seconds" memory
  judge_endurance
  expect_verdict "vazamento de memória" "memória em uso"
  printf '\n==> vazamento de descritores, quatro canais por segundo\n'
  endure "$seconds" descriptors
  judge_endurance
  expect_verdict "vazamento de descritores" "descritores: de"
  MEMORY=32m
  printf '\n==> um arquivo fixo some no meio da carga\n'
  endure "$seconds" error
  judge_endurance
  expect_verdict "um erro no meio da carga" "erro(s) na carga"
  printf '\nautoteste aprovado\n'
}

# --- Rodada ---------------------------------------------------------------------------

# run_endurance <segundos>
run_endurance() {
  local injection=none
  [ -z "$PRESSURE" ] || injection=tools
  # O Mac não pode dormir no meio da medição.
  if command -v caffeinate >/dev/null 2>&1; then caffeinate -i -w $$ & fi
  echo "resistência por $1 s, mais o aquecimento; acompanhe em $OUTPUT/events.jsonl"
  endure "$1" "$injection"
  judge_endurance
  jq --arg machine "$(machine)" --arg commit "$(commit)" '{commit: $commit, machine: $machine} + .' \
    "$WORK/judged.json" >"$OUTPUT/report.json"
  describe_endurance | tee "$OUTPUT/report.txt"
  jq -e '.result == "aprovado"' "$OUTPUT/report.json" >/dev/null
}
