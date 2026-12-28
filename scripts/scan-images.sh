#!/usr/bin/env bash
# Procura vulnerabilidades com correção disponível nas imagens
# (specs/010-qualidade-e-observabilidade.md, CI).
#
# Uso: scripts/scan-images.sh <pasta com os .tar>   guardados por scripts/test-image.sh
#      scripts/scan-images.sh --published           latest e full, como estão no GHCR
#
# --published lê o registro sem login e sem Docker. O Docker Hub tem os mesmos
# digests (scripts/check-release.sh).
#
# As críticas reprovam. As altas só aparecem, também no resumo do job no GitHub:
# avisam que vale reconstruir ou atualizar a base. Precisa do Grype. O código
# Rust não entra aqui: quem o confere é o cargo-deny.
set -euo pipefail
cd "$(dirname "$0")/.."
. scripts/release-common.sh

[ "$#" -eq 1 ] || { echo "uso: $0 <pasta>|--published" >&2; exit 2; }
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

# scan <variante> <arch>: o JSON do Grype.
scan() {
  local tag=latest
  if [ "$SOURCE" != --published ]; then
    grype "docker-archive:$SOURCE/$1-$2.tar" --quiet --only-fixed --output json
    return
  fi
  [ "$1" = minimal ] || tag=$1
  retry grype "registry:$GHCR:$tag" --platform "linux/$2" --quiet --only-fixed --output json
}

SOURCE=$1
critical=0
{
  echo "### Vulnerabilidades com correção disponível"
  echo
  echo "| Imagem | Críticas | Altas | Pacotes |"
  echo "|---|---|---|---|"
} > "$WORK/summary.md"
for variant in minimal full; do
  for arch in amd64 arm64; do
    # Sem a imagem ou com o Grype em falha, o script para: não ler uma imagem
    # não pode parecer que ela está limpa.
    scan "$variant" "$arch" > "$WORK/scan.json" ||
      fail "o Grype não conseguiu ler a imagem $variant, linux/$arch ($SOURCE)"
    # Uma saída vazia, cortada, de outra coisa ou de outra plataforma também não
    # é uma imagem limpa.
    jq -es --arg arch "$arch" 'length == 1 and (.[0] |
      .source.type == "image" and .source.target.architecture == $arch and (.matches | type == "array"))' \
      "$WORK/scan.json" > /dev/null ||
      fail "resultado ilegível do Grype para a imagem $variant, linux/$arch ($SOURCE)"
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
[ "$images" -eq 4 ] || fail "$images imagens examinadas; eram esperadas 4"
[ "$critical" -eq 0 ] || fail "há falhas críticas com correção disponível: $critical"
