# 0004 — Versões e transportes do MCP

Status: aceita
Data: 2026-12-27

## Contexto
A versão 2026-07-28 removeu `initialize` e sessões e passou as instruções do servidor para `server/discover`. O HTTP+SSE de 2024 está obsoleto na especificação, mas ainda há clientes que o usam.

## Decisão
Atender 2026-07-28, 2025-11-25, 2025-06-18, 2025-03-26 e 2024-11-05, incluindo sessões e HTTP+SSE. Os transportes antigos são desenvolvidos desde o início, junto com o principal.

## Alternativas consideradas
- Só a versão nova: menos código, e clientes não migrados ficam de fora.
- Versões antigas sem sessão: menos RAM.
- HTTP+SSE em fase própria, depois do transporte principal, ou só após o MVP.

## Consequências
- A primeira versão utilizável demora mais.
- Sessões e conexões SSE consomem RAM por cliente e entram no teste de carga.
- Ociosidade é medida por requisições, porque na versão nova não existe conexão que indique uso.
