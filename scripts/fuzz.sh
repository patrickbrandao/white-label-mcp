#!/usr/bin/env bash
# Entrada aleatória contra os alvos de fuzz/ (specs/010, RF-22 e RF-23).
#
# Uso: scripts/fuzz.sh [segundos] [alvo...]
#
# Compila uma vez e roda os alvos em paralelo, um processo de um núcleo para cada,
# por 60 s se nada for dito. Com 0, só compila. Sem alvos, roda todos.
#
# Usa a libFuzzer com o Rust do projeto, sem outra ferramenta nem outra toolchain.
# O que ela aprende fica em fuzz/corpus/, fora do Git, e serve à próxima vez. A
# entrada que causa uma falha fica em fuzz/artifacts/<alvo>/ e se repete com o
# comando mostrado no fim. Nenhum alvo cria processos nem usa a rede.
set -euo pipefail
cd "$(dirname "$0")/.."
. scripts/env.sh

ALL="jsonrpc definitions client_ip command"
DURATION=60
if [[ ${1:-} =~ ^[0-9]+$ ]]; then
  DURATION=$1
  shift
fi
TARGETS=("$@")
[ "$#" -gt 0 ] || read -r -a TARGETS <<<"$ALL"
for target in "${TARGETS[@]}"; do
  case " $ALL " in
    *" $target "*) ;;
    *) echo "uso: scripts/fuzz.sh [segundos] [alvo...]; alvos: $ALL" >&2; exit 2 ;;
  esac
done

# Contadores de cobertura e comparações, que guiam a busca. Com `--target`, os
# scripts de build não são instrumentados.
HOST=$(rustc -vV | sed -n 's/^host: //p')
FLAGS="-Cpasses=sancov-module"
for option in level=4 inline-8bit-counters pc-table trace-compares; do
  FLAGS="$FLAGS -Cllvm-args=-sanitizer-coverage-$option"
done
RUSTFLAGS="$FLAGS" cargo build --release --bins --target "$HOST" \
  --target-dir fuzz/target --manifest-path fuzz/Cargo.toml
[ "$DURATION" -gt 0 ] || exit 0

WORK=$(mktemp -d)
PIDS=()
# shellcheck disable=SC2329  # chamada pelo trap
cleanup() {
  [ "${#PIDS[@]}" -eq 0 ] || kill "${PIDS[@]}" 2>/dev/null || true
  wait
  rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' HUP INT TERM

for target in "${TARGETS[@]}"; do
  mkdir -p "fuzz/corpus/$target" "fuzz/artifacts/$target"
  # A saída padrão só tem o log do servidor.
  TMPDIR=$WORK "fuzz/target/$HOST/release/$target" \
    "fuzz/corpus/$target" "fuzz/seeds/$target" -dict="fuzz/dict/$target.dict" \
    -artifact_prefix="fuzz/artifacts/$target/" -max_total_time="$DURATION" \
    -max_len=8192 -timeout=10 -rss_limit_mb=1024 -print_final_stats=1 \
    >/dev/null 2>"$WORK/$target.log" &
  PIDS+=("$!")
done

FAILED=0
echo "alvo          execuções    por_s  cobertura  RAM_MB  resultado"
for index in "${!TARGETS[@]}"; do
  target=${TARGETS[index]}
  log=$WORK/$target.log
  result=ok
  wait "${PIDS[index]}" || result=FALHOU
  awk -v target="$target" -v result="$result" '
    match($0, /cov: [0-9]+/) { coverage = substr($0, RSTART + 5, RLENGTH - 5) }
    /^stat::number_of_executed_units/ { runs = $2 }
    /^stat::average_exec_per_sec/ { speed = $2 }
    /^stat::peak_rss_mb/ { memory = $2 }
    END { printf "%-12s %10s %8s %10s %7s  %s\n", target, runs, speed, coverage, memory, result }
  ' "$log"
  if [ "$result" != ok ]; then
    FAILED=1
    grep -vE '^#[0-9]+|^(INFO|NEW_FUNC|stat::)|NEW_FUNC' "$log" | tail -40
    echo "Para repetir: fuzz/target/$HOST/release/$target <arquivo de fuzz/artifacts/$target/>"
  fi
done
PIDS=()
exit "$FAILED"
