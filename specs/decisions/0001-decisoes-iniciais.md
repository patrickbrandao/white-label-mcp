# 0001 — Decisões iniciais

Status: aceita
Data: 2026-12-27

## Contexto
Reúne as decisões menores da entrevista de 2026-12-27, que não pedem um registro próprio.

## Decisão
- **Nome:** white-label-mcp.
- **Público:** desenvolvedores e pessoal de infra, sem painel web.
- **Medida de sucesso:** da pasta vazia a uma tool funcionando em até 5 minutos.
- **Metas:** 200 clientes em 32 MB e 300 req/s com p95 abaixo de 20 ms, em 1 núcleo.
- **Código:** GitHub público, `patrickbrandao/white-label-mcp`, licença Apache 2.0.
- **Imagens:** `ghcr.io/patrickbrandao/white-label-mcp` e `docker.io/tmsoftbrasil/white-label-mcp`, variantes mínima e completa, amd64 e arm64.
- **Documentação:** só em português, no README e em `docs/`, sem site no MVP.
- **Versões:** SemVer e Keep a Changelog.
- **Desenvolvimento:** Rust e Docker locais, no macOS.
- **Operação:** logs JSON, `/healthz` e métricas Prometheus opcionais.

## Alternativas consideradas
- Nomes `mcpvol`, `volslot` e `mcpquiver`.
- Metas de 1.000 clientes em 64 MB e de 5.000 em 128 MB.
- Documentação em inglês, ou nos dois idiomas.
- Uma única variante de imagem.

## Consequências
- Tópicos pulados por não se aplicarem: banco de dados, mensageria, cache externo, administradores, OpenAPI, migrations, backup e retenção. O servidor não grava dados.
- Fora do MVP: painel web, proxy de MCPs, OAuth e catálogo remoto.
- Documentação só em português limita o alcance externo.
