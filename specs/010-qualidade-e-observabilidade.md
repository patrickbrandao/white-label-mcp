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

- RF-01: `scripts/verify.sh quick` compara com o ponto em que o trabalho saiu do `main`, incluindo arquivos ainda sem commit; `WLM_BASE` informa outro ponto. A linha `//! verify: <módulos>` em um teste de integração o limita às mudanças nesses módulos; sem ela, ele roda a cada mudança em `src/`. Roda todas as etapas mesmo após uma falha e devolve erro se alguma falhar.
- RF-02: `scripts/verify.sh full` para na primeira falha. `full --only <etapas>` roda só as etapas citadas e se declara parcial; só a completa libera uma versão. No CI, as etapas se dividem em jobs simultâneos, com cada plataforma da imagem em máquina nativa, e o job `verify` só passa se todas as etapas passarem.
- RF-03: ambos mostram, no fim, o resultado e o tempo de cada etapa. Os testes rodam em paralelo, com até 4 processos, e o resumo mostra quantos foram aprovados, falharam e foram ignorados. O teste de carga roda sempre sozinho.
- RF-04: `quick` aceita um filtro de testes depois de `--`.
- A cobertura conta só o código do produto: os módulos de teste ficam fora da conta.

## Conformidade MCP
- RF-05: a suíte oficial `@modelcontextprotocol/conformance`, com versão fixada, roda contra o servidor em cada versão que ela cobre: 2025-03-26, 2025-06-18, 2025-11-25 e 2026-07-28. A suíte só testa 2026-07-28 por padrão; as demais são pedidas com `--spec-version`. Cada versão roda nos dois modos, único e vários.
- RF-06: o servidor é testado com uma pasta de exemplo em `tests/`, com os nomes e conteúdos que a suíte espera de tools e prompts. O produto não ganha recurso nem comportamento especial para a suíte.
- RF-07: a lista de exceções é versionada, com o motivo de cada uma, e parte da tabela abaixo. A isenção é por cenário ou, quando só parte dele não se aplica, por verificação. Entrada nova exige que o recurso esteja fora de escopo nas specs.
- Uma recomendação (SHOULD) não atendida também reprova, e uma exceção que deixe de falhar é denunciada.
- RF-08: a suíte v0.2.0 tem só um cenário de servidor para 2025-03-26 e nenhum para 2024-11-05. Essas versões têm testes próprios, assim como a leitura de resources.

| Cenários não aplicáveis | Motivo |
|---|---|
| `resources-read-text`, `resources-read-binary` | Exigem URIs `test://`; o produto publica `wlm://` |
| `resources-templates-read` | Modelos de URI fora de escopo |
| `resources-subscribe`, `resources-unsubscribe` | Não oferecidos nas versões antigas |
| `prompts-get-embedded-resource`, `prompts-get-with-image` | Prompts são só texto |
| `tools-call-image`, `tools-call-audio`, `tools-call-embedded-resource`, `tools-call-mixed-content` | Tools devolvem só texto |
| `tools-call-with-progress`, `tools-call-with-logging`, `logging-set-level` | Saída parcial e logging do protocolo fora de escopo |
| `tools-call-sampling`, `tools-call-elicitation`, `elicitation-*`, `input-required-result-*`, exceto `-unsupported-methods` e `-validate-input` | Sampling e elicitation não oferecidos |
| `completion-complete` | Autocompletar não oferecido |
| `server-sse-polling` | Retomada de stream fora de escopo |
| `json-schema-2020-12`, `http-custom-header-server-validation` | O formato de `params` não gera os esquemas exigidos |
| `sep-2640-skills-directory` | `resources/directory/read` fora de escopo |
| `tasks-*` | Extensão não oferecida |
| Verificações de `server-stateless` que usam tools de elicitation ou de capacidade ausente | Dependem de elicitation e sampling |

Os demais cenários de servidor são obrigatórios em cada versão a que se aplicam.

## Teste de carga
- RF-09: roda na imagem mínima, com 1 núcleo e 32 MB de memória, 200 clientes simultâneos e conteúdo em cache.
- RF-10: falha se houver menos de 300 requisições por segundo, p95 de 20 ms ou mais, erro de requisição ou encerramento por falta de memória.
- RF-21: o relatório traz o pico do container e a memória em uso sem o cache de arquivos. O pico encosta no limite porque o sistema usa a sobra como cache, que devolve quando falta memória. A memória em uso do teste de carga inclui a do `docker exec` que a lê; a do teste de resistência, não.
- RF-11: mede separadamente clientes da versão 2026-07-28, clientes com sessão e conexões HTTP+SSE.
- RF-12: no CI, máquinas compartilhadas variam. O limite de memória reprova sempre; os de vazão e latência reprovam após três tentativas.

## Entrada aleatória e resistência
- RF-22: há um alvo de fuzzing para cada entrada que vem de fora ou define o que será executado: mensagens JSON-RPC, definições em YAML e JSON, cabeçalhos de IP e montagem do comando. Cada um verifica propriedades, como não falhar, não passar dos limites e nunca trocar o programa executado, e não só a ausência de `panic`. Toda falha encontrada vira teste de regressão.
- RF-23: antes de cada versão principal, cada alvo roda 10 minutos sem falha.
- RF-24: o teste de resistência mantém carga por 1 hora com os três tipos de cliente, chamadas de tools, arquivos que mudam e sessões que nascem e morrem. Reprova com qualquer erro ou se a RAM em uso crescer mais de 10% depois do aquecimento. Roda sozinho na máquina, antes de cada versão principal, com um modo curto para conferir o próprio teste: `tests/load/run.sh --endurance [duração]`. O aquecimento termina por uma regra fixa, definida no próprio teste, e o crescimento compara a mediana do último quarto da medição com a do primeiro.
- RF-25: `--pressure` repete a verificação de saúde a cada segundo, junto com uma rajada de tools, com os mesmos limites e metas. Roda por 5 minutos antes da medição de 1 hora, porque a verificação normal, a cada 30 s, quase nunca acusa falta de memória em uma medição curta.

## CI
- GitHub Actions. A verificação completa roda a cada push no `main` e em cada tag de versão; a publicação depende dela.
- Vulnerabilidade conhecida em dependência ou licença incompatível com Apache 2.0 reprova.
- Falha crítica com correção disponível na imagem impede a release. Uma busca sem resultado legível também reprova. As falhas altas com correção aparecem no resumo do CI. Uma execução semanal agendada repete a busca nas imagens e nas dependências, para achar falhas novas sem depender de commits. A busca roda também a cada push no `main`, e a base do Alpine é atualizada antes de cada versão.

## Logs
- RF-13: uma linha JSON por evento, na saída padrão, com `ts`, `level`, `event` e `server`. Em eventos do processo, `server` é `null`.
- RF-14: cada requisição, inclusive a rotas inexistentes (sem registrar o caminho, que pode conter um segredo) e exceto a `/healthz`, gera um evento `request`, que registra método MCP, item, resultado, duração, versão do protocolo e os três campos de IP definidos em [008](008-acesso-ip-e-limites.md).
- RF-15: parâmetros, saídas de tools, conteúdo de arquivos, tokens e identificadores de sessão não são registrados em nenhum nível.
- RF-20: a escrita do log não bloqueia o atendimento. Se a saída não for lida e a fila encher, eventos são descartados, e um aviso posterior traz a quantidade.
- RF-16: texto vindo do cliente é limitado a 256 caracteres e tem caracteres de controle removidos.

## Saúde e métricas
- RF-17: `GET /healthz` responde 200 quando o processo atende requisições. Não revela conteúdo nem nomes de servidores.
- RF-18: com `WLM_METRICS_LISTEN` definida, `/metrics` em formato Prometheus fica nesse endereço, separado da porta principal. Desligado por padrão.
- RF-19: métricas: requisições e duração por método, tools em execução e em fila, tempos esgotados, bytes e itens em cache, liberações por ociosidade, sessões e conexões abertas. O IP do cliente nunca é rótulo. Nomes: `wlm_requests_total{method,result}`, `wlm_request_duration_seconds{method}`, `wlm_tools_running`, `wlm_tools_queued`, `wlm_tool_timeouts_total`, `wlm_cache_bytes`, `wlm_cache_items`, `wlm_cache_idle_releases_total`, `wlm_sessions{transport}` e `wlm_connections`. Método desconhecido aparece como `other`.

## Retenção
O servidor não grava arquivos. A retenção dos logs é a do Docker; o compose de exemplo limita o tamanho deles.

## Critérios de aceite
- [x] Um push com erro de lint, teste ou conformidade reprova o CI. Evidência: teste, execução 52179671986; conformidade, execução 52179001781, por defeito do roteiro da suíte; lint, só fora do GitHub, com `scripts/verify.sh` saindo com 1 no mesmo passo que o CI executa.
- [x] O relatório de carga mostra as metas de [000](000-visao-geral.md) e o valor medido. Evidência: artefato `carga-1` do CI 52196073890.
- [x] Um teste procura o token e os parâmetros de uma chamada nos logs em nível `debug` e não os encontra. Evidência: `tests/mcp_access.rs`, `tests/startup.rs` e `tests/tools_content.rs`.

## Fora de escopo
Tracing com OpenTelemetry e painéis prontos.

## Decisões relacionadas
- [0012](decisions/0012-trabalho-direto-no-main.md), [0013](decisions/0013-detalhes-provisorios.md)
