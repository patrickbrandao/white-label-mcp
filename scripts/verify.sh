#!/usr/bin/env bash
# Verificação do projeto em dois níveis (specs/010-qualidade-e-observabilidade.md).
#
# Uso: scripts/verify.sh quick [-- <filtro de testes>...]
#      scripts/verify.sh full [--only <etapa>[,<etapa>...]]
#      scripts/verify.sh full --list
#
# quick  Formatação, lint e os testes ligados ao que mudou desde o ponto em que
#        o trabalho saiu de origin/main, incluindo arquivos sem commit. Roda
#        todas as etapas, mesmo após uma falha. O que vem depois de `--` vai
#        para o executor de testes e substitui a seleção pelo que mudou.
# full   Todas as etapas. Na primeira falha, cancela o que falta. `--only` roda só
#        as escolhidas, e o resumo diz que foi parcial: é como o CI as divide
#        entre máquinas. `--list` mostra os nomes.
#
# Os arquivos de teste são compilados todos juntos e rodam em paralelo, cada um
# direto do seu executável: no macOS, `cargo test` recria o binário do servidor,
# que os outros estão usando. No `full`, dependências, imagens e conformidade também
# rodam juntas: não disputam a trava de target/. A cobertura tem os testes com
# prazo, e a carga mede o servidor; por isso rodam sozinhas.
#
# WLM_BASE=<commit ou branch> troca origin/main por outro ponto de comparação.
#
# Um arquivo de tests/ pode limitar quando roda no `quick`, com os módulos de
# src/ que exercita, em uma linha como a abaixo. Sem ela, roda a cada mudança
# em src/.
#   //! verify: content cache
#
# Compatível com o bash 3.2 do macOS. Sem `set -e`: cada etapa devolve o seu
# resultado, e o laço no fim do arquivo decide se continua.
set -uo pipefail
cd "$(dirname "$0")/.." || exit 1
. scripts/env.sh

MIN_COVERAGE=80
# Testes que mais demoram. Começam primeiro, para não sobrarem sozinhos no fim.
SLOWEST="mcp_slow"

# Etapas do `full`. Uma nova entra também em um job de .github/workflows/ci.yml,
# que confere esta lista.
STEPS="format lint tests coverage dependencies images-amd64 images-arm64 conformance load"
ONLY=""  # etapas escolhidas, entre espaços; vazio roda todas

usage() {
  echo "uso: scripts/verify.sh quick [-- <filtro de testes>...]" >&2
  echo "     scripts/verify.sh full [--only <etapa>[,<etapa>...]]" >&2
  echo "     scripts/verify.sh full --list" >&2
  echo "etapas: $STEPS" >&2
  exit 2
}

LEVEL=${1:-}
[ "$#" -gt 0 ] && shift
FILTER=()

# select_steps <etapa>[,<etapa>...]
select_steps() {
  local names name
  IFS=, read -r -a names <<<"$1"
  # Um nome errado não pode virar uma verificação que não verifica nada.
  [ "${#names[@]}" -gt 0 ] || usage
  for name in "${names[@]}"; do
    case "$name" in
      *[!a-z0-9-]* | "") ;;
      *) case " $STEPS " in *" $name "*) ONLY="$ONLY $name "; continue ;; esac ;;
    esac
    echo "ERRO: etapa desconhecida: \"$name\"" >&2
    usage
  done
}

# wants <etapa>
wants() {
  [ -n "$ONLY" ] || return 0
  case "$ONLY" in *" $1 "*) ;; *) return 1 ;; esac
}

case "$LEVEL" in
  quick)
    if [ "$#" -gt 0 ]; then
      [ "$1" = "--" ] && [ "$#" -gt 1 ] || usage
      shift
      FILTER=("$@")
    fi
    ;;
  full)
    case "$#:${1:-}" in
      0:) ;;
      1:--list)
        echo "${STEPS// /$'\n'}"
        exit
        ;;
      2:--only) select_steps "$2" ;;
      *) usage ;;
    esac
    ;;
  *) usage ;;
esac

# --- Apoio às etapas ---------------------------------------------------------

SKIPPED=""  # motivo, quando a etapa não tem o que fazer
DETAIL=""   # complemento do resultado da etapa no resumo
skip() { SKIPPED=$1; }

fail() {
  echo "ERRO: $*" >&2
  return 1
}

# need <comando> <como instalar>
need() {
  command -v "$1" >/dev/null 2>&1 || fail "ferramenta ausente: $1. Instale com: $2"
}

# Integração: cada tests/*.rs e cada tests/*/main.rs é um executável de teste.
integration_targets() {
  local file
  for file in tests/*.rs; do
    [ -f "$file" ] && basename "$file" .rs
  done
  for file in tests/*/main.rs; do
    [ -f "$file" ] && basename "$(dirname "$file")"
  done
  return 0
}

# --- Execução em paralelo ----------------------------------------------------

WORK=$(mktemp -d) || exit 1

# Metade das CPUs, no máximo 4: cada parte já usa várias threads, e os testes
# com prazo precisam de folga nas máquinas de poucos núcleos do CI.
LIMIT=$(($(getconf _NPROCESSORS_ONLN) / 2))
[ "$LIMIT" -ge 1 ] || LIMIT=1
[ "$LIMIT" -le 4 ] || LIMIT=4

run_job() {
  set +m
  "$@"
}

# Encerra o que ainda roda, com os descendentes. Dá tempo para que cada script
# remova o que criou, como os containers de test-image.sh.
stop_jobs() {
  local jobs pid attempt alive
  jobs=$(jobs -p)
  [ -n "$jobs" ] || return 0
  for pid in $jobs; do kill -TERM -- "-$pid" 2>/dev/null; done
  for ((attempt = 0; attempt < 600; attempt++)); do
    alive=""
    for pid in $jobs; do kill -0 -- "-$pid" 2>/dev/null && alive=yes; done
    [ -n "$alive" ] || break
    sleep 0.1
  done
  for pid in $jobs; do
    kill -KILL -- "-$pid" 2>/dev/null
    wait "$pid" 2>/dev/null
  done
}

# run_parallel <limite> <tipo> <item>...
# Roda `start_<tipo> <item>` para cada item, com a saída em $WORK/<item>.log, e
# chama `finish_<tipo> <item> <código de saída> <segundos>` quando ele termina.
# O código vazio é de um item cancelado. Falha se algum `finish` falhar.
run_parallel() {
  local limit=$1 kind=$2 index pid status running=0 next=0 failed=0
  shift 2
  local items=("$@") pids=() started=()
  while :; do
    while [ "$running" -lt "$limit" ] && [ "$next" -lt "${#items[@]}" ]; do
      # Com `set -m`, cada item ganha um grupo de processos próprio, e
      # stop_jobs alcança os descendentes dele e mais ninguém.
      set -m
      run_job "start_$kind" "${items[next]}" >"$WORK/${items[next]}.log" 2>&1 </dev/null &
      set +m
      pids[next]=$!
      started[next]=$SECONDS
      running=$((running + 1))
      next=$((next + 1))
    done
    [ "$running" -gt 0 ] || break
    sleep 0.1
    for ((index = 0; index < next; index++)); do
      pid=${pids[index]}
      if [ -z "$pid" ] || kill -0 "$pid" 2>/dev/null; then continue; fi
      wait "$pid"
      status=$?
      pids[index]=""
      running=$((running - 1))
      "finish_$kind" "${items[index]}" "$status" "$((SECONDS - started[index]))" || failed=1
    done
    if [ "$failed" -ne 0 ] && [ "$LEVEL" = full ]; then
      stop_jobs
      for ((index = 0; index < ${#items[@]}; index++)); do
        if [ "$index" -ge "$next" ] || [ -n "${pids[index]}" ]; then
          "finish_$kind" "${items[index]}" "" 0
        fi
      done
      break
    fi
  done
  return "$failed"
}

# --- Seleção do `quick` ------------------------------------------------------

RUN_ALL=""        # motivo para rodar todos os testes; vazio quando há seleção
MODULES=" "       # módulos de src/ alterados
TARGETS=" "       # testes de integração selecionados

select_changes() {
  local ref=${WLM_BASE:-origin/main} base files file module target declared
  if ! base=$(git merge-base "$ref" HEAD 2>/dev/null); then
    if [ -n "${WLM_BASE:-}" ]; then
      fail "WLM_BASE não é um commit com histórico em comum: $WLM_BASE"
      return
    fi
    RUN_ALL="origin/main não encontrado"
    return
  fi
  files=$(git -c core.quotePath=false diff --name-only --no-renames "$base" -- &&
    git -c core.quotePath=false ls-files --others --exclude-standard) || return

  while IFS= read -r file; do
    case "$file" in
      Cargo.toml | Cargo.lock | rust-toolchain.toml | build.rs | .cargo/* | \
        src/lib.rs | src/main.rs | src/config/* | src/observability/* | \
        scripts/verify.sh)
        RUN_ALL="mudança em $file"
        return
        ;;
      src/*)
        module=${file#src/}
        module=${module%%/*}
        module=${module%.rs}
        case "$MODULES" in *" $module "*) ;; *) MODULES="$MODULES$module " ;; esac
        ;;
      tests/*/*)
        # Código de apoio ou conteúdo de exemplo, comum a vários testes.
        for target in $(integration_targets); do TARGETS="$TARGETS$target "; done
        ;;
      README.md | docs/* | .env.example | docker-compose.yml)
        # tests/docs.rs confere links, variáveis e padrões entre eles.
        TARGETS="${TARGETS}docs "
        ;;
      tests/*.rs)
        [ -f "$file" ] && TARGETS="$TARGETS$(basename "$file" .rs) "
        ;;
    esac
  done <<EOF
$files
EOF

  [ "$MODULES" != " " ] || return 0
  for target in $(integration_targets); do
    file=tests/$target.rs
    [ -f "$file" ] || file=tests/$target/main.rs
    declared=$(sed -n 's|^//! verify: *||p' "$file")
    if [ -z "$declared" ]; then
      TARGETS="$TARGETS$target "
      continue
    fi
    for module in $declared; do
      case "$MODULES" in *" $module "*) TARGETS="$TARGETS$target " ;; esac
    done
  done
}

# Partes em que os testes são divididos: `lib`, `bins`, `doc` e o nome de cada
# teste de integração.
PARTS=()

select_parts() {
  local part parts=""
  if [ "${#FILTER[@]}" -gt 0 ]; then
    parts="lib bins $(integration_targets)"
  elif [ -n "$RUN_ALL" ]; then
    parts="lib bins doc $(integration_targets)"
  else
    [ "$MODULES" = " " ] || parts="lib bins doc"
    # shellcheck disable=SC2086 # a lista é separada por espaços
    parts="$parts $(printf '%s\n' $TARGETS | sort -u)"
  fi
  for part in $parts; do
    case " $SLOWEST " in *" $part "*) PARTS+=("$part") ;; esac
  done
  for part in $parts; do
    case " $SLOWEST " in *" $part "*) ;; *) PARTS+=("$part") ;; esac
  done
}

# --- Testes ------------------------------------------------------------------

LIB_ARGUMENTS=()  # testes de unidade selecionados; vazio roda todos
DOC_ARGUMENTS=()  # o mesmo para os exemplos da documentação
COVERAGE=""       # não vazio durante a etapa de cobertura
PASSED=0
FAILURES=0
IGNORED=0

# build_tests <opções do cargo>...
# Compila sem rodar e anota o tipo, o nome e o caminho de cada executável de
# teste em $WORK/executables. Os erros de compilação saem como de costume.
build_tests() {
  local status
  cargo test --locked --no-run --message-format=json-render-diagnostics "$@" >"$WORK/build.json"
  status=$?
  # O `"test":true` do perfil deixa de fora o próprio binário do servidor.
  sed -n 's/^{"reason":"compiler-artifact",.*"target":{"kind":\["\([a-z]*\)"\],.*"name":"\([^"]*\)","src_path":.*"test":true},"features":.*"executable":"\([^"]*\)".*/\1 \2 \3/p' \
    "$WORK/build.json" >"$WORK/executables"
  return "$status"
}

# Executáveis de uma parte, um por linha.
test_executables() {
  local kind name path
  while read -r kind name path; do
    case "$1:$kind" in
      lib:lib | bins:bin) echo "$path" ;;
      *:test) [ "$1" != "$name" ] || echo "$path" ;;
    esac
  done <"$WORK/executables"
}

# Opções do cargo que escolhem uma parte.
part_options() {
  case "$1" in
    lib | bins | doc) echo "--$1" ;;
    *) echo "--test $1" ;;
  esac
}

start_test() {
  local arguments=() executables executable status=0
  if [ "${#FILTER[@]}" -gt 0 ]; then
    arguments=("${FILTER[@]}")
  elif [ "$1" = lib ] && [ "${#LIB_ARGUMENTS[@]}" -gt 0 ]; then
    arguments=("${LIB_ARGUMENTS[@]}")
  elif [ "$1" = doc ] && [ "${#DOC_ARGUMENTS[@]}" -gt 0 ]; then
    arguments=("${DOC_ARGUMENTS[@]}")
  fi
  # shellcheck source=/dev/null
  [ -z "$COVERAGE" ] || . "$WORK/coverage.env"
  # Os exemplos da documentação não têm executável; o cargo não recria o binário
  # do servidor ao rodá-los.
  if [ "$1" = doc ]; then
    cargo test --locked --doc -- ${arguments[@]+"${arguments[@]}"}
    return
  fi
  executables=$(test_executables "$1")
  if [ -z "$executables" ]; then
    fail "$1 não compilou; o erro está na etapa de compilação"
    return
  fi
  while IFS= read -r executable; do
    "$executable" ${arguments[@]+"${arguments[@]}"} </dev/null || status=$?
  done <<<"$executables"
  return "$status"
}

finish_test() {
  local part=$1 status=$2 seconds=$3 log="$WORK/$1.log" passed failed ignored results
  if [ -z "$status" ]; then
    echo "   cancelado  $part"
    return
  fi
  read -r passed failed ignored results <<EOF
$(awk '/^test result: / { p += $4; f += $6; i += $8; n++ } END { print p + 0, f + 0, i + 0, n + 0 }' "$log")
EOF
  PASSED=$((PASSED + passed))
  FAILURES=$((FAILURES + failed))
  IGNORED=$((IGNORED + ignored))
  if [ "$status" -eq 0 ] && [ "$results" -eq 0 ]; then
    echo "ERRO: a saída não traz o resultado dos testes" >>"$log"
    status=1
  fi
  if [ "$status" -ne 0 ]; then
    printf '\n---- FALHOU: %s (%s s)\n' "$part" "$seconds"
    cat "$log"
    printf -- '---- fim de %s\n\n' "$part"
    return 1
  fi
  [ "${#FILTER[@]}" -gt 0 ] && [ $((passed + ignored)) -eq 0 ] && return
  printf '%5s s  ok  %s (aprovados: %s, ignorados: %s)\n' "$seconds" "$part" "$passed" "$ignored"
}

# run_tests <parte>...
run_tests() {
  local status
  PASSED=0
  FAILURES=0
  IGNORED=0
  run_parallel "$LIMIT" test "$@"
  status=$?
  DETAIL="aprovados: $PASSED, falhas: $FAILURES, ignorados: $IGNORED"
  return "$status"
}

# --- Etapas ------------------------------------------------------------------

# O gerador de carga não faz parte do pacote do cargo e é conferido à parte.
LOAD_GENERATOR=tests/load/generator.rs

step_format() {
  cargo fmt --all --check && rustfmt --edition 2024 --check "$LOAD_GENERATOR"
}

step_lint() {
  local target=${CARGO_TARGET_DIR:-target}
  cargo clippy --locked --all-targets -- -D warnings &&
    clippy-driver --edition 2024 -D warnings --emit=metadata \
      --out-dir "$target/load-lint" "$LOAD_GENERATOR"
}

BROKEN=""  # não vazio quando algum teste não compila

step_compile() {
  local part
  local options=()
  if [ "${#PARTS[@]}" -eq 0 ]; then
    skip "nenhum teste ligado ao que mudou"
    return
  fi
  for part in "${PARTS[@]}"; do
    # Os exemplos da documentação só são compilados ao rodar.
    # shellcheck disable=SC2207 # as opções são separadas por espaços
    [ "$part" = doc ] || options+=($(part_options "$part"))
  done
  # Tudo o que compila precisa ficar pronto aqui, mesmo se um teste não
  # compilar: refazer o binário do servidor com testes em execução os derrubaria.
  # É o que `--no-fail-fast` faz ao compilar.
  [ "$LEVEL" = full ] || options+=(--no-fail-fast)
  build_tests "${options[@]}" && return
  BROKEN=yes
  return 1
}

# Escolhe os testes de unidade dos módulos alterados. Vão junto os da raiz
# (`tests::`), que conferem as dependências entre módulos.
select_unit_tests() {
  local executable list name module
  # Se não compilou, a própria parte `lib` falha.
  executable=$(test_executables lib)
  [ -n "$executable" ] && list=$("$executable" --list) || return 0
  LIB_ARGUMENTS=(--exact)
  while IFS= read -r name; do
    case "$name" in *": test") name=${name%: test} ;; *) continue ;; esac
    module=${name%%::*}
    case " tests$MODULES" in *" $module "*) LIB_ARGUMENTS+=("$name") ;; esac
  done <<EOF
$list
EOF
  for module in $MODULES; do DOC_ARGUMENTS+=("src/$module/" "src/$module.rs"); done
}

step_tests() {
  if [ "${#PARTS[@]}" -eq 0 ]; then
    skip "nenhum teste ligado ao que mudou"
    return
  fi
  # Um teste que não compila não impede os outros; o produto, sim.
  if [ -n "$BROKEN" ] && ! cargo check --locked --quiet 2>/dev/null; then
    fail "o projeto não compila; nenhum teste rodou"
    return
  fi
  if [ "${#FILTER[@]}" -eq 0 ] && [ -z "$RUN_ALL" ] && [ "$MODULES" != " " ]; then
    select_unit_tests
  fi
  run_tests "${PARTS[@]}" || return
  if [ "${#FILTER[@]}" -gt 0 ] && [ $((PASSED + IGNORED)) -eq 0 ]; then
    fail "nenhum teste corresponde ao filtro: ${FILTER[*]}"
  fi
}

# Roda um comando com a compilação e os dados de cobertura separados.
with_coverage() {
  # shellcheck source=/dev/null
  (. "$WORK/coverage.env" && "$@")
}

# Os testes de unidade ficam dentro dos módulos e se cobrem por inteiro. Por
# isso a conta deixa de fora o módulo de testes, que é sempre o fim do arquivo.
step_coverage() {
  need cargo-llvm-cov "brew install cargo-llvm-cov ou cargo install --locked cargo-llvm-cov" || return
  local report=target/coverage.lcov part status
  local target="$PWD/target/llvm-cov-target" parts=()
  rm -f "$report"
  CARGO_TARGET_DIR=$target cargo llvm-cov show-env --sh >"$WORK/coverage.env" || return
  printf 'export CARGO_TARGET_DIR=%q\n' "$target" >>"$WORK/coverage.env"
  with_coverage cargo llvm-cov clean --workspace || return
  with_coverage build_tests --tests || return
  for part in "${PARTS[@]}"; do [ "$part" = doc ] || parts+=("$part"); done
  COVERAGE=yes
  run_tests "${parts[@]}"
  status=$?
  COVERAGE=""
  [ "$status" -eq 0 ] || return "$status"
  with_coverage cargo llvm-cov report --lcov --output-path "$report" || return
  awk -v root="$PWD/" -v minimum="$MIN_COVERAGE" '
    function show(name, hit, total) {
      printf "%-40s %5d de %5d linhas  %6.2f%%\n", name, hit, total, 100 * hit / total
    }
    /^SF:/ {
      file = substr($0, 4)
      end = 0; number = 0; previous = ""; hit = 0; total = 0
      while ((status = (getline line < file)) > 0) {
        number++
        if (previous == "#[cfg(test)]" && line ~ /^mod /) { end = number - 1; break }
        previous = line
      }
      if (status < 0) { print "ERRO: não foi possível ler " file; broken = 1; exit }
      close(file)
    }
    /^DA:/ {
      split(substr($0, 4), data, ",")
      if (!end || data[1] + 0 < end) { total++; if (data[2] + 0 > 0) hit++ }
    }
    /^end_of_record/ {
      if (total) { sub(root, "", file); show(file, hit, total) }
      all_hit += hit; all_total += total
    }
    END {
      if (broken) exit 1
      if (!all_total) { print "ERRO: relatório de cobertura vazio"; exit 1 }
      show("Total, sem os módulos de teste", all_hit, all_total)
      if (100 * all_hit < minimum * all_total) {
        print "ERRO: cobertura abaixo do mínimo de " minimum "% das linhas"
        exit 1
      }
    }' "$report"
}

# run_enabled <pasta>: roda <pasta>/run.sh quando <pasta>/ENABLED existir.
run_enabled() {
  if [ ! -e "$1/ENABLED" ]; then
    skip "$1/ENABLED ainda não existe"
  elif [ ! -f "$1/run.sh" ]; then
    fail "$1/ENABLED existe, mas falta $1/run.sh"
  else
    bash "$1/run.sh"
  fi
}

step_conformance() { run_enabled tests/conformance; }

step_dependencies() {
  need cargo-deny "brew install cargo-deny ou cargo install --locked cargo-deny" || return
  cargo deny --locked check
}

IMAGE_ARCHS=()  # plataformas escolhidas

step_images() {
  if [ ! -f Dockerfile ]; then
    skip "Dockerfile ainda não existe"
  elif [ ! -f scripts/test-image.sh ]; then
    fail "Dockerfile existe, mas falta scripts/test-image.sh"
  else
    need docker "https://docs.docker.com/get-started/get-docker/" &&
      bash scripts/test-image.sh "${IMAGE_ARCHS[@]}"
  fi
}

step_load() { run_enabled tests/load; }

# --- Execução ----------------------------------------------------------------

SUMMARY=""
FAILED=0

# record <nome> <resultado> <tempo> [motivo]
# O nome fica por último porque o printf do bash conta bytes, não letras, e
# desalinharia a coluna em nomes com acento.
record() {
  local line
  line=$(printf '%7s  %-9s  %s' "$3" "$2" "$1${4:+ ($4)}")
  SUMMARY="$SUMMARY$line
"
}

# finish <nome> <código de saída> <segundos>: usa SKIPPED e DETAIL.
finish() {
  if [ -z "$2" ]; then
    record "$1" "cancelada" "-"
  elif [ "$2" -ne 0 ]; then
    FAILED=1
    record "$1" "FALHOU" "$3 s" "$DETAIL"
  elif [ -n "$SKIPPED" ]; then
    echo "pulada: $SKIPPED"
    record "$1" "pulada" "$3 s" "$SKIPPED"
  else
    record "$1" "ok" "$3 s" "$DETAIL"
  fi
}

canceled() { [ "$FAILED" -ne 0 ] && [ "$LEVEL" = full ]; }

# not_wanted <nome>: deixa no resumo que a etapa não foi pedida.
not_wanted() { record "$1" "fora" "-"; }

# step <etapa> <nome> <função>
step() {
  local began=$SECONDS
  if ! wants "$1"; then
    not_wanted "$2"
    return
  fi
  shift
  SKIPPED=""
  DETAIL=""
  if canceled; then
    finish "$1" "" 0
    return
  fi
  printf '\n==> %s\n' "$1"
  "$2"
  finish "$1" "$?" "$((SECONDS - began))"
}

# Etapas em paralelo. O item é o final do nome da função `step_*`.
step_name() {
  case "$1" in
    dependencies) echo "Dependências" ;;
    images) echo "Imagens (${IMAGE_ARCHS[*]})" ;;
    conformance) echo "Conformidade MCP" ;;
  esac
}

start_step() {
  local status
  "step_$1"
  status=$?
  printf '%s' "$SKIPPED" >"$WORK/$1.skipped"
  return "$status"
}

finish_step() {
  SKIPPED=""
  DETAIL=""
  if [ -n "$2" ]; then
    printf '\n==> %s\n' "$(step_name "$1")"
    cat "$WORK/$1.log"
    [ ! -f "$WORK/$1.skipped" ] || SKIPPED=$(cat "$WORK/$1.skipped")
  fi
  finish "$(step_name "$1")" "$2" "$3"
  [ "$2" = 0 ]
}

# steps <etapa>...
steps() {
  local item
  [ "$#" -gt 0 ] || return 0
  if canceled; then
    for item in "$@"; do finish_step "$item" "" 0; done
    return
  fi
  printf '\n==> Em paralelo, até %s por vez: %s\n' "$LIMIT" "$*"
  run_parallel "$LIMIT" step "$@"
}

cleanup() {
  trap - EXIT
  stop_jobs
  rm -rf "$WORK"
}
# Os itens em paralelo estão em outros grupos e não recebem o Ctrl-C: quem os
# encerra é o cleanup.
trap cleanup EXIT
trap 'echo "interrompida" >&2; exit 130' HUP INT TERM

need cargo "https://rustup.rs" || exit 1
if [ "$LEVEL" = full ]; then
  RUN_ALL="verificação completa"
elif [ "${#FILTER[@]}" -gt 0 ]; then
  echo "Testes: filtro ${FILTER[*]}"
else
  select_changes || exit 1
  if [ -n "$RUN_ALL" ]; then
    echo "Testes: todos ($RUN_ALL)"
  else
    echo "Testes: módulos alterados:${MODULES% }; integração:${TARGETS% }"
  fi
fi
select_parts

step format "Formatação" step_format
step lint "Lint" step_lint
step tests "Compilação dos testes" step_compile
step tests "Testes de unidade e integração" step_tests
if [ "$LEVEL" = full ]; then
  step coverage "Cobertura" step_coverage
  parallel=()
  if wants dependencies; then parallel+=(dependencies); else not_wanted "Dependências"; fi
  for arch in amd64 arm64; do
    if wants "images-$arch"; then IMAGE_ARCHS+=("$arch"); else not_wanted "Imagens ($arch)"; fi
  done
  [ "${#IMAGE_ARCHS[@]}" -eq 0 ] || parallel+=(images)
  if wants conformance; then parallel+=(conformance); else not_wanted "Conformidade MCP"; fi
  steps ${parallel[@]+"${parallel[@]}"}
  step load "Carga" step_load
fi

printf '\nResumo (%s%s, %s s)\n%s' "$LEVEL" "${ONLY:+ PARCIAL}" "$SECONDS" "$SUMMARY"
if [ "$FAILED" -ne 0 ]; then
  echo "Resultado: REPROVADA"
  exit 1
fi
if [ -n "$ONLY" ]; then
  echo "Resultado: aprovada só nas etapas pedidas; não vale como verificação completa"
else
  echo "Resultado: aprovada"
fi
