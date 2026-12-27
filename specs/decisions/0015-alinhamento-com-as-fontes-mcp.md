# 0015 — Alinhamento com as fontes MCP

Status: aceita
Data: 2026-12-27

## Contexto
A leitura das fontes oficiais, antes do primeiro código, mostrou pontos em que 004 e 007 divergiam da especificação ou eram omissas.

## Decisão
- Sem cabeçalho de versão, vale a versão negociada na sessão, e só depois 2025-03-26.
- O limite de 50 mensagens por lote continua, embora a especificação 2025-03-26 não preveja limite.
- Nas versões com `initialize`, só `notifications/cancelled` cancela uma chamada; a queda da conexão, não. No HTTP+SSE, fechar a conexão continua encerrando a sessão e suas tools.
- A extensão de skills é declarada só em 2026-07-28, versão para a qual foi escrita. Clientes antigos usam `list_skills` e `read_skill`.
- As mensagens de assinatura, os dados do erro de versão, o formato das entradas de skill e as regras de `name` e `description` seguem o texto oficial.

## Alternativas consideradas
- Lote sem limite: um único corpo de 1 MiB poderia pedir milhares de operações.
- Declarar a extensão de skills também nas versões antigas: comportamento sem definição oficial.

## Consequências
- Um cliente 2025-03-26 que envie lotes com mais de 50 mensagens recebe erro.
- Se a extensão de skills passar a valer nas versões antigas, basta declará-la.
