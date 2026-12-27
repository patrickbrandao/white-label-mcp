# 0003 — Implementação própria do protocolo MCP

Status: aceita
Data: 2026-12-27

## Contexto
O SDK oficial `rmcp` 3.17.0 atende a versão 2026-07-28 e as anteriores no Streamable HTTP. Não foi encontrado nele servidor para o HTTP+SSE de 2024-11-05.

## Decisão
Implementar o protocolo no projeto, sobre axum e tokio. O `rmcp` entra só nos testes, como cliente.

A suíte oficial de conformidade é obrigatória no CI, para compensar a ausência do SDK.

## Alternativas consideradas
- **`rmcp` sobre axum:** menos código de protocolo para manter.
- **Protocolo próprio sobre hyper:** menor consumo possível e mais código próprio.

## Consequências
- Controle direto sobre memória, conexões e transportes antigos.
- Cada mudança da especificação vira trabalho nosso. O papel `monitor-mcp` existe para percebê-las cedo.
- Um erro de leitura da especificação pode passar onde a suíte não cobre, em especial no HTTP+SSE.
