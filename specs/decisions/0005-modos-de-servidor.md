# 0005 — Modo único, modo vários e autodetecção

Status: aceita
Data: 2026-12-27

## Contexto
Um container pode servir uma pasta só ou várias, uma por cliente. No modo único, `tools/` e `skills/` também são subpastas, o que torna a detecção ambígua.

## Decisão
Dois modos, com `/mcp` ou `/<pasta>/mcp`. Sem definição explícita, a raiz decide: se tiver arquivos ou pastas de servidor, o modo é único; senão, se alguma subpasta tiver, o modo é vários. A variável de ambiente pode forçar qualquer um.

## Alternativas consideradas
- Um servidor por container, sempre.
- Subpastas com prioridade sobre a raiz.
- Raiz e subpastas publicadas ao mesmo tempo.
- Escolha obrigatória por variável.

## Consequências
- O caso simples funciona sem configuração.
- A combinação de `server.yaml` na raiz com subpastas de servidor foi alterada pela [0017](0017-raiz-ambigua.md).
- Criar por engano um `INSTRUCTIONS.md` na raiz de uma pasta com vários servidores muda o modo na próxima inicialização. O log informa o modo e o motivo.
