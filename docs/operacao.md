# Operação

## Saúde

`GET /healthz` responde `ok` quando o processo atende. Não pede token. A imagem já traz um `HEALTHCHECK` que o usa; não o troque por um comando de shell, que [exporia os tokens](acesso.md#proteja-o-ambiente-do-container).

## Logs

Uma linha JSON por evento, na saída padrão. Toda linha tem `ts`, `level`, `event` e `server`, que é `null` nos eventos do processo. Parâmetros, saídas de tools, conteúdo de arquivos, tokens e identificadores de sessão nunca são registrados, em nenhum nível.

```sh
docker compose logs --no-log-prefix | grep '"level":"error"'
```

### Requisições e tools

Cada requisição gera um evento `request`, exceto as de `/healthz`. Cada execução de comando gera também um evento `tool`:

```json
{"ts":"2026-12-28T00:02:09.786Z","level":"info","event":"tool","server":"white-label-mcp","tool":"dias_entre","result":"success","code":0,"duration_ms":2,"queued_ms":0,"bytes":9}
{"ts":"2026-12-28T00:02:09.786Z","level":"info","event":"request","server":"white-label-mcp","endpoint":"/mcp","http_method":"POST","method":"tools/call","item":"dias_entre","protocol_version":"2026-07-28","result":"success","duration_ms":4.392,"client_ip":"172.17.0.1","client_ip_source":"tcp","peer_ip":"172.17.0.1"}
```

| Evento | Valores de `result` |
|---|---|
| `request` | `success`, `tool_error`, `error` (com `code`), `accepted`, `refused` (com `status`), `cancelled` |
| `tool` | `success`, `exit_code`, `signal`, `timeout`, `invalid_arguments`, `not_started`, `queue_full`, `queue_timeout`, `cancelled`, `failed` |

Em `tool`, `code` é o código de saída ou o número do sinal, `queued_ms`, a espera na fila, e `bytes`, o tamanho da saída antes do corte.

### Partida e parada

| Evento | Significado |
|---|---|
| `configuration` | Pasta, origens e proxies em vigor, e se há token global |
| `mode` | Um ou vários servidores, e por quê |
| `listening`, `metrics_listening` | Endereços abertos e, no primeiro, a versão |
| `invalid_config` | Variável inválida, citada em `variable`; o servidor não inicia |
| `startup_failed` | Outra falha na partida, como pasta ilegível ou porta ocupada |
| `root_empty` | A pasta montada está vazia |
| `metrics_exposed` | As métricas aceitam conexões de fora do container |
| `connection_max_reduced` | O limite de arquivos abertos não comporta `WLM_CONNECTION_MAX` |
| `stopping`, `stopped` | Encerramento |
| `requests_interrupted` | Requisições que passaram do prazo de encerramento |

### Conteúdo

Estes trazem `file` e `reason`, e aparecem uma vez por versão do arquivo:

| Evento | Significado |
|---|---|
| `content_invalid` | Item fora do ar por erro no arquivo |
| `content_read_failed` | Falha de leitura, como falta de permissão |
| `content_changing` | O arquivo muda sem parar e não pôde ser conferido |
| `yaml_ignored` | Existe o JSON do mesmo arquivo, que vale |
| `yml_ignored` | A extensão aceita é `.yaml` |
| `extension_ignored` | A extensão está em maiúsculas, como `.YAML` ou `.JSON` |
| `server_ignored` | Pasta com nome inválido ou reservado |
| `tool_overridden` | A tool de `tools.yaml` também está em `tools/`, que vale |
| `automatic_tool_replaced` | Uma tool sua tem o nome de uma tool automática de skills |
| `resource_missing` | `resources.yaml` cita um arquivo que não existe |
| `access_open` | O servidor não tem token nenhum |
| `token_in_file` | O token está escrito em `server.yaml` |
| `watch_unavailable` | O volume não avisa de mudanças; o servidor passou a usar `poll` |

### Funcionamento

| Evento | Significado |
|---|---|
| `tool_not_started` | O programa não existe ou não pode ser executado |
| `tool_failed`, `tools_unavailable` | Falha do sistema ao executar tools |
| `client_ip_header_missing` | Conexão de faixa confiável sem os cabeçalhos do proxy |
| `connection_limit_reached` | `WLM_CONNECTION_MAX` atingido |
| `session_limit_reached` | `WLM_SESSION_MAX` atingido; a sessão mais antiga foi encerrada |
| `session_ended` | Fim de uma sessão, só em `debug` |
| `accept_failed` | O sistema recusou uma conexão nova |
| `log_dropped` | Eventos descartados, com a quantidade em `events` |
| `panic` | Defeito no servidor; relate-o com o campo `location` |

`log_dropped` aparece quando quem lê a saída do container não acompanha o ritmo. O servidor prefere perder linhas de log a parar de atender. Se ele se repetir, o disco ou o coletor de logs está lento; `WLM_LOG_LEVEL=warn` reduz o volume.

O compose guarda até 3 arquivos de 10 MB. O servidor não grava arquivos próprios.

## Métricas

Ficam desligadas. Para ligá-las, em formato Prometheus:

```sh
echo "WLM_METRICS_LISTEN=0.0.0.0:9090" >> .env
docker compose up -d --wait
```

Elas não pedem token: não publique a porta. Consulte-as pela rede dos containers, em `http://white-label-mcp:9090/metrics`. Para um teste rápido, com a pasta do projeto chamada `meu-mcp`:

```sh
docker run --rm --network meu-mcp_default --entrypoint curl \
  ghcr.io/patrickbrandao/white-label-mcp:latest -s http://white-label-mcp:9090/metrics
```

| Métrica | Significado |
|---|---|
| `wlm_requests_total{method,result}` | Requisições, com os mesmos resultados do log |
| `wlm_request_duration_seconds{method}` | Duração, em histograma |
| `wlm_tools_running` | Tools em execução |
| `wlm_tools_queued` | Chamadas na fila |
| `wlm_tool_timeouts_total` | Tools encerradas pelo tempo limite |
| `wlm_cache_bytes`, `wlm_cache_items` | Conteúdo em memória |
| `wlm_cache_idle_releases_total` | Vezes em que a memória foi liberada por falta de uso |
| `wlm_sessions{transport}` | Sessões abertas |
| `wlm_connections` | Conexões abertas |

Vale acompanhar `wlm_tools_queued` acima de zero por muito tempo, que indica falta de vagas, e o crescimento de `wlm_tool_timeouts_total`. A métrica não traz o nome da tool nem o IP; eles estão nos logs.

## Solução de problemas

Comece pelos eventos `error` e `warn`:

```sh
docker compose logs --no-log-prefix | grep -E '"level":"(error|warn)"'
```

### O container não inicia

O motivo está no evento `invalid_config` ou `startup_failed`. Causas comuns: valor sem unidade, como `WLM_REFRESH_INTERVAL=30`; `WLM_TOKEN` e `WLM_TOKEN_FILE` juntas; pasta montada ilegível.

### O cliente recebe um erro HTTP

| Resposta | Causa provável |
|---|---|
| 400 | Cabeçalhos do MCP ausentes ou diferentes do corpo, ou sessão não informada |
| 401 | Token ausente ou errado |
| 403 | `Origin` não aceito; veja `WLM_ALLOWED_ORIGINS` |
| 404 | Caminho errado, pasta inexistente ou sessão expirada; o cliente deve abrir outra. Com vários servidores, o endereço é `/<pasta>/mcp` |
| 406, 415 | `Accept` ou `Content-Type` errado |
| 413 | Corpo acima de 1 MiB |
| 503 | `server.yaml` inválido ou link sem destino, token citado que não existe ou servidor cheio; o log diz qual |

### A tool não aparece

1. Procure `content_invalid` no log. `unknown field` é erro de digitação, assim como `command must be a list`, se foi o nome `command` que saiu errado; `every element of command must be text` é falta de aspas.
2. Confira a extensão: `.yaml`, não `.yml`. Se a lista inteira falha com o código `-32603`, o servidor não consegue ler a pasta: veja as permissões.
3. Espere o intervalo de atualização, 30 s, e peça ao cliente para listar de novo. Alguns só leem a lista ao conectar.
4. Confira o evento `mode`: uma pasta `tools` na raiz desliga os servidores das subpastas.

O servidor só lê o conteúdo quando alguém o pede. Antes da primeira requisição, um arquivo com erro não aparece no log.

### A tool falha

| Mensagem | O que fazer |
|---|---|
| `the program was not found` | Instale-o em uma [imagem própria](implantacao.md#imagem-própria) ou confira o caminho |
| `the program cannot be executed` | Dê permissão de execução ou chame pelo interpretador, como `["bash", "bin/x.sh"]` |
| `the program has no known format` | Falta a primeira linha `#!/bin/bash` no script |
| `timed out` | Aumente `timeout`; o programa pode estar esperando entrada, que é vazia |
| `terminated by signal 9` | Quase sempre falta de memória; aumente `WLM_MEMORY` |
| `Read-only file system` | A pasta publicada não aceita escrita; grave em `/tmp` |
| `No space left on device` | `/tmp` está cheia; apague o que sobrou ou aumente `WLM_TMP_SIZE` |
| `must not start with a dash` | Veja `allowLeadingDash` em [Tools](tools.md#campos-do-parâmetro) |

Uma variável de ambiente vazia na tool costuma ser falta de `env` na [declaração](tools.md#ambiente).

O log diz que a tool falhou, mas não traz a saída, nem a de erro: ela só vai para o agente, e apenas quando o código é diferente de 0. Para vê-la, repita o comando no container, com a mesma pasta e o mesmo ambiente de uma tool sem `env`:

```sh
docker compose exec -w /data -e WLM_TOKEN= white-label-mcp \
  env -i PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
  bash bin/dias_entre.sh 2026-01-01 2026-12-31
```

Com vários servidores, a pasta é `/data/<servidor>`. Esvazie também as variáveis com os [tokens deles](acesso.md#proteja-o-ambiente-do-container).

### Tudo parece vir do mesmo IP

Veja [IP do cliente](acesso.md#ip-do-cliente).

### Um processo sumiu

Processos em segundo plano são encerrados com a tool. O mesmo vale para os deixados por `docker exec`, em cerca de 1 s.
