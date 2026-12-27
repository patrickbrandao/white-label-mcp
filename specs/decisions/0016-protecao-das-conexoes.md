# 0016 — Proteção das conexões

Status: aceita
Data: 2026-12-27

## Contexto
A revisão da fase 1 derrubou o servidor por falta de memória só com cabeçalhos incompletos, sem token: cada conexão guardava até 417 KB. Também mostrou que um cliente que não lê as respostas ficava conectado sem prazo, e que esgotar os arquivos abertos fazia a verificação de saúde falhar.

## Decisão
- Limitar cabeçalhos, prazos de leitura e de escrita e o número de conexões, conforme [001](../001-arquitetura.md).
- Criar `WLM_CONNECTION_MAX`, com padrão de 1.000, igual ao de sessões antigas.
- Descartar eventos de log, em vez de travar, quando a saída não é lida.
- Incluir `::1/128` nas faixas confiáveis por padrão, como já ocorre com `127.0.0.0/8`. A ausência foi um lapso da tabela, e um proxy local por IPv6 seria tratado como cliente.

## Alternativas consideradas
- Deixar a proteção só para o proxy reverso: o servidor também é usado sem um.
- Teto de conexões por IP: atrás de proxy todas chegam do mesmo endereço.

## Consequências
- Mais uma variável no contrato público.
- Clientes com mais de 16 KiB de cabeçalhos são recusados.
