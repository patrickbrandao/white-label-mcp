# 010 — Qualidade e observabilidade

Status: aprovada
Depende de: 001, 002, 004, 005, 006

## Verificação

| Etapa | Rápida | Completa |
|---|---|---|
| Formatação (`rustfmt`) e lint (`clippy`, sem avisos) | sim | sim |
| Testes de unidade | módulos alterados | todos |
| Testes de integração | os ligados ao que mudou | todos |
| Cobertura mínima de 80% das linhas | não | sim |
| Conformidade MCP | não | sim |
| Dependências: vulnerabilidades e licenças | não | sim |
| Construção e teste das imagens | não | sim |
| Teste de carga | não | sim |

- RF-01: `scripts/verify.sh quick` compara com o ponto em que o trabalho saiu do `main`, incluindo arquivos ainda sem commit. Roda todas as etapas mesmo após uma falha e devolve erro se alguma falhar.
- RF-02: `scripts/verify.sh full` para na primeira falha.
- RF-03: ambos mostram, no fim, o resultado e o tempo de cada etapa.
- RF-04: `quick` aceita um filtro de testes depois de `--`.

## Conformidade MCP
- RF-05: a suíte oficial `@modelcontextprotocol/conformance`, com versão fixada, roda contra o servidor em cada versão que ela cobre: 2025-03-26, 2025-06-18, 2025-11-25 e 2026-07-28.
- RF-06: cenário não aplicável fica em uma lista versionada, com o motivo.
- RF-07: o HTTP+SSE de 2024-11-05, fora da suíte, tem testes próprios.

## Teste de carga
- RF-08: roda na imagem mínima, com 1 núcleo e 32 MB de memória, 200 clientes simultâneos e conteúdo em cache.
- RF-09: falha se houver menos de 300 requisições por segundo, p95 de 20 ms ou mais, erro de requisição ou encerramento por falta de memória.
- RF-10: mede separadamente clientes da versão 2026-07-28, clientes com sessão e conexões HTTP+SSE.
- RF-11: no CI, máquinas compartilhadas variam. O limite de memória reprova sempre; os de vazão e latência reprovam após três tentativas.

## CI
- GitHub Actions. A verificação completa roda a cada push no `main` e em cada tag de versão; a publicação depende dela.
- Vulnerabilidade conhecida em dependência ou licença incompatível com Apache 2.0 reprova.
- Falha crítica com correção disponível na imagem impede a release.

## Logs
- RF-12: uma linha JSON por evento, na saída padrão, com `ts`, `level`, `event` e `server`.
- RF-13: cada requisição registra método MCP, item, resultado, duração, versão do protocolo e os três campos de IP definidos em [008](008-acesso-ip-e-limites.md).
- RF-14: parâmetros, saídas de tools, conteúdo de arquivos e tokens não são registrados em nenhum nível.
- RF-15: texto vindo do cliente é limitado a 256 caracteres e tem caracteres de controle removidos.

## Saúde e métricas
- RF-16: `GET /healthz` responde 200 quando o processo atende requisições. Não revela conteúdo nem nomes de servidores.
- RF-17: com `WLM_METRICS_LISTEN` definida, `/metrics` em formato Prometheus fica nesse endereço, separado da porta principal. Desligado por padrão.
- RF-18: métricas: requisições e duração por método, tools em execução e em fila, tempos esgotados, bytes e itens em cache, liberações por ociosidade, sessões e conexões abertas. O IP do cliente nunca é rótulo.

## Retenção
O servidor não grava arquivos. A retenção dos logs é a do Docker; o compose de exemplo limita o tamanho deles.

## Critérios de aceite
- [ ] Um push com erro de lint, teste ou conformidade reprova o CI.
- [ ] O relatório de carga mostra as metas de [000](000-visao-geral.md) e o valor medido.
- [ ] Um teste procura o token e os parâmetros de uma chamada nos logs em nível `debug` e não os encontra.

## Fora de escopo
Tracing com OpenTelemetry e painéis prontos.

## Decisões relacionadas
- [0012](decisions/0012-trabalho-direto-no-main.md), [0013](decisions/0013-detalhes-provisorios.md)
