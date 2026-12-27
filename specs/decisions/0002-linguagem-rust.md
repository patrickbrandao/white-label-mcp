# 0002 — Rust como linguagem

Status: aceita
Data: 2026-12-27

## Contexto
A prioridade é atender o máximo de usuários com o mínimo de CPU e RAM. O pedido foi comparar Go e Rust.

Um [benchmark independente](https://www.tmdevlab.com/mcp-server-performance-benchmark-v2.html) de fevereiro de 2026, com 2 vCPUs, 50 usuários virtuais e carga de Redis e HTTP, mediu:

| | Rust | Go |
|---|---|---|
| Requisições por segundo | 4.845 | 3.616 |
| p95 | 10,99 ms | 17,62 ms |
| RAM média | 10,9 MB | 23,9 MB |
| CPU | 117,9% | 209,9% |

Por núcleo usado, são cerca de 4.100 requisições por segundo em Rust e 1.700 em Go.

## Decisão
Rust estável.

## Alternativas consideradas
- **Go:** código mais simples, compilação mais rápida e mais gente apta a contribuir.
- **Medir as duas antes de decidir**, com um protótipo.

## Consequências
- Compilação mais lenta e código mais difícil de alterar.
- A evidência tem limites: é uma só fonte, com versões antigas, o Go testado não usava o SDK oficial e a carga não era leitura de arquivos em cache.
- Tools criam um processo por chamada, e esse custo não depende da linguagem do servidor.
- O teste de carga de [010](../010-qualidade-e-observabilidade.md) confirma ou refuta a escolha.
