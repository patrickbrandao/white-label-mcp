#!/usr/bin/env bash
# Procura vulnerabilidades com correção disponível nas imagens guardadas por
# scripts/test-image.sh (specs/010-qualidade-e-observabilidade.md, CI).
#
# Uso: scripts/scan-images.sh <pasta com os .tar>
#
# As críticas reprovam. As altas só aparecem, também no resumo do job no GitHub:
# avisam que vale reconstruir ou atualizar a base. Precisa do Grype. O código
# Rust não entra aqui: quem o confere é o cargo-deny.
set -euo pipefail
cd "$(dirname "$0")/.."

[ "$#" -eq 1 ] || { echo "uso: $0 <pasta>" >&2; exit 2; }
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

critical=0
{
  echo "### Vulnerabilidades com correção disponível"
  echo
  echo "| Imagem | Críticas | Altas | Pacotes |"
  echo "|---|---|---|---|"
} > "$WORK/summary.md"
for variant in minimal full; do
  for arch in amd64 arm64; do
    # Sem o arquivo ou com o Grype em falha, o script para: não ler uma imagem
    # não pode parecer que ela está limpa.
    grype "docker-archive:$1/$variant-$arch.tar" --quiet --only-fixed --output json \
      > "$WORK/scan.json" || {
      echo "ERRO: o Grype não conseguiu ler $1/$variant-$arch.tar" >&2
      exit 1
    }
    # Uma saída vazia, cortada ou de outra coisa também não é uma imagem limpa.
    jq -es 'length == 1 and (.[0] | .source.type == "image" and (.matches | type == "array"))' \
      "$WORK/scan.json" > /dev/null || {
      echo "ERRO: resultado ilegível do Grype para $1/$variant-$arch.tar" >&2
      exit 1
    }
    jq -r --arg image "$variant, linux/$arch" '
      def severity($name): [.matches[] | select(.vulnerability.severity == $name)];
      (severity("Critical") + severity("High")
        | group_by(.artifact.name)
        | map("\(.[0].artifact.name) \(.[0].artifact.version): " +
            (map("\(.vulnerability.id) (corrigida em \(.vulnerability.fix.versions | join(" ou ")))") | unique | join(", ")))
        | join("<br>")) as $packages |
      "| \($image) | \(severity("Critical") | length) | \(severity("High") | length) | \($packages) |"
    ' "$WORK/scan.json" >> "$WORK/summary.md"
    critical=$((critical + $(jq '[.matches[] | select(.vulnerability.severity == "Critical")] | length' "$WORK/scan.json")))
  done
done
images=$(grep -c '^| [a-z]*, linux/' "$WORK/summary.md") || true

cat "$WORK/summary.md"
[ -z "${GITHUB_STEP_SUMMARY:-}" ] || cat "$WORK/summary.md" >> "$GITHUB_STEP_SUMMARY"
if [ "$images" -ne 4 ]; then
  echo "ERRO: $images imagens examinadas; eram esperadas 4" >&2
  exit 1
fi
if [ "$critical" -gt 0 ]; then
  echo "ERRO: há falhas críticas com correção disponível: $critical" >&2
  exit 1
fi
