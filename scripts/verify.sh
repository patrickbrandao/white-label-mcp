#!/usr/bin/env bash
# Verificação do projeto em dois níveis (specs/010-qualidade-e-observabilidade.md).
#
# Uso: scripts/verify.sh quick [-- <filtro de testes>...]
#      scripts/verify.sh full
#
# quick  Formatação, lint e os testes ligados ao que mudou desde o ponto em que
#        o trabalho saiu de origin/main, incluindo arquivos sem commit. Roda
#        todas as etapas, mesmo após uma falha. O que vem depois de `--` vai
#        para o executor de testes e substitui a seleção pelo que mudou.
# full   Todas as etapas. Para na primeira falha.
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

usage() {
  echo "uso: scripts/verify.sh quick [-- <filtro de testes>...]" >&2
  echo "     scripts/verify.sh full" >&2
  exit 2
}

LEVEL=${1:-}
[ "$#" -gt 0 ] && shift
FILTER=()
case "$LEVEL" in
  quick)
    if [ "$#" -gt 0 ]; then
      [ "$1" = "--" ] && [ "$#" -gt 1 ] || usage
      shift
      FILTER=("$@")
    fi
    ;;
  full) [ "$#" -eq 0 ] || usage ;;
  *) usage ;;
esac

# --- Apoio às etapas ---------------------------------------------------------

SKIPPED=""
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

# --- Seleção do `quick` ------------------------------------------------------

RUN_ALL=""        # motivo para rodar todos os testes; vazio quando há seleção
MODULES=" "       # módulos de src/ alterados
TARGETS=" "       # testes de integração selecionados
FILTER_MATCHES=0  # testes que correspondem ao filtro, nas duas etapas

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

# Roda só os testes que correspondem ao filtro. Recebe os alvos do cargo.
run_filtered() {
  local list count
  list=$(cargo test --locked "$@" -- --list "${FILTER[@]}") || return
  count=$(printf '%s\n' "$list" | grep -c ': test$')
  if [ "$count" -eq 0 ]; then
    skip "nenhum teste corresponde ao filtro"
    return 0
  fi
  FILTER_MATCHES=$((FILTER_MATCHES + count))
  cargo test --locked "$@" -- "${FILTER[@]}"
}

# --- Etapas ------------------------------------------------------------------

step_format() { cargo fmt --all --check; }

step_lint() { cargo clippy --locked --all-targets -- -D warnings; }

step_unit() {
  local list name module
  local names=() docs=()
  if [ "${#FILTER[@]}" -gt 0 ]; then
    run_filtered --lib --bins
    return
  fi
  if [ -n "$RUN_ALL" ]; then
    cargo test --locked --lib --bins && cargo test --locked --doc
    return
  fi
  if [ "$MODULES" = " " ]; then
    skip "nenhum módulo de src/ mudou"
    return
  fi

  # Além dos módulos alterados, os testes da raiz (`tests::`), que conferem as
  # dependências entre módulos, e os do binário, que liga todos eles.
  list=$(cargo test --locked --lib -- --list) || return
  while IFS= read -r name; do
    case "$name" in *": test") name=${name%: test} ;; *) continue ;; esac
    module=${name%%::*}
    case " tests$MODULES" in *" $module "*) names+=("$name") ;; esac
  done <<EOF
$list
EOF
  for module in $MODULES; do docs+=("src/$module/" "src/$module.rs"); done
  if [ "${#names[@]}" -gt 0 ]; then
    cargo test --locked --lib -- --exact "${names[@]}" || return
  fi
  cargo test --locked --bins && cargo test --locked --doc -- "${docs[@]}"
}

step_integration() {
  local target
  local arguments=()
  if [ -z "$(integration_targets)" ]; then
    skip "ainda não há testes em tests/"
    return
  fi
  if [ "${#FILTER[@]}" -gt 0 ]; then
    run_filtered --test '*'
    return
  fi
  if [ -n "$RUN_ALL" ]; then
    cargo test --locked --test '*'
    return
  fi
  # shellcheck disable=SC2086 # a lista é separada por espaços
  for target in $(printf '%s\n' $TARGETS | sort -u); do
    arguments+=(--test "$target")
  done
  if [ "${#arguments[@]}" -eq 0 ]; then
    skip "nenhum teste ligado ao que mudou"
    return
  fi
  cargo test --locked "${arguments[@]}"
}

# Os testes de unidade ficam dentro dos módulos e se cobrem por inteiro. Por
# isso a conta deixa de fora o módulo de testes, que é sempre o fim do arquivo.
step_coverage() {
  need cargo-llvm-cov "brew install cargo-llvm-cov ou cargo install --locked cargo-llvm-cov" || return
  local report=target/coverage.lcov
  cargo llvm-cov --locked --lcov --output-path "$report" || return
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

step_images() {
  if [ ! -f Dockerfile ]; then
    skip "Dockerfile ainda não existe"
  elif [ ! -f scripts/test-image.sh ]; then
    fail "Dockerfile existe, mas falta scripts/test-image.sh"
  else
    need docker "https://docs.docker.com/get-started/get-docker/" && bash scripts/test-image.sh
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

# step <nome> <função>
step() {
  local started status
  if [ "$FAILED" -ne 0 ] && [ "$LEVEL" = full ]; then
    record "$1" "cancelada" "-"
    return
  fi
  printf '\n==> %s\n' "$1"
  SKIPPED=""
  started=$SECONDS
  "$2"
  status=$?
  if [ "$status" -ne 0 ]; then
    FAILED=1
    record "$1" "FALHOU" "$((SECONDS - started)) s"
  elif [ -n "$SKIPPED" ]; then
    echo "pulada: $SKIPPED"
    record "$1" "pulada" "$((SECONDS - started)) s" "$SKIPPED"
  else
    record "$1" "ok" "$((SECONDS - started)) s"
  fi
}

trap 'echo "interrompida" >&2; exit 130' INT TERM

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

step "Formatação" step_format
step "Lint" step_lint
step "Testes de unidade" step_unit
step "Testes de integração" step_integration
if [ "$LEVEL" = full ]; then
  step "Cobertura" step_coverage
  step "Conformidade MCP" step_conformance
  step "Dependências" step_dependencies
  step "Imagens" step_images
  step "Carga" step_load
fi

printf '\nResumo (%s, %s s)\n%s' "$LEVEL" "$SECONDS" "$SUMMARY"
if [ "$FAILED" -eq 0 ] && [ "${#FILTER[@]}" -gt 0 ] && [ "$FILTER_MATCHES" -eq 0 ]; then
  fail "nenhum teste corresponde ao filtro: ${FILTER[*]}"
  FAILED=1
fi
if [ "$FAILED" -ne 0 ]; then
  echo "Resultado: REPROVADA"
  exit 1
fi
echo "Resultado: aprovada"
