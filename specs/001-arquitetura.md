# 001 — Arquitetura

Status: aprovada
Depende de: 000

## Contexto
Um único processo, sem estado persistente, que lê uma pasta e fala MCP por HTTP. Um binário dividido em módulos basta para esse porte e gasta menos RAM do que serviços separados.

## Componentes

| Módulo | Responsabilidade | Dono dos dados |
|---|---|---|
| `src/config` | Variáveis de ambiente, validação e valores padrão | Configuração do processo |
| `src/transport` | Rotas HTTP, Streamable HTTP, HTTP+SSE, sessões antigas | Sessões e conexões |
| `src/protocol` | Mensagens JSON-RPC, versões do MCP, métodos | Nenhum |
| `src/access` | Token, IP do cliente, `Origin`, limites por IP | Contadores por IP |
| `src/content` | Descoberta de servidores, leitura e validação de arquivos | Modelo do conteúdo |
| `src/cache` | Cache em RAM, atualização e liberação | Conteúdo em memória |
| `src/tools` | Execução de processos | Processos em andamento |
| `src/observability` | Logs, métricas e `/healthz` | Métricas |
| `src/memory.rs` | Alocador do processo: no Linux, blocos de duas páginas ou mais voltam ao sistema ao serem liberados, e alguns de 8 KB ficam guardados, sem RAM ([0018](decisions/0018-alocador-proprio.md)) | Nenhum |

`protocol` não conhece HTTP nem arquivos. `content` não conhece o protocolo. `main` liga os módulos.

## Caminho de uma requisição
1. `transport` recebe a requisição e identifica o servidor MCP pela URL.
2. `access` resolve o IP, valida `Origin` e token.
3. `protocol` interpreta a mensagem conforme a versão do cliente.
4. `cache` entrega o conteúdo; se faltar, `content` lê e valida o arquivo.
5. Em chamada de tool, `tools` executa o processo dentro dos limites.

## Dados
O servidor não grava dados. A pasta montada é somente leitura e é a única fonte de conteúdo. Sessões, contadores e cache vivem na RAM e se perdem ao reiniciar.

## Falhas

| Falha | Comportamento |
|---|---|
| Arquivo inválido | Só o item sai do ar; ver [005](005-cache-e-atualizacao.md) |
| Pasta montada vazia | O servidor inicia sem conteúdo, no modo de `WLM_MODE` ou, em `auto`, no único, e registra aviso |
| Pasta montada ausente ou ilegível | O processo encerra com erro que cita o caminho |
| Configuração inválida | O processo encerra com erro que cita a variável |
| Tool travada | Processo encerrado no tempo limite; ver [006](006-execucao-de-tools.md) |

Ao receber `SIGTERM`, o servidor para de aceitar conexões, fecha na hora os canais de avisos e as conexões SSE sem chamada em andamento, espera até 10 s pelas demais requisições, encerra as tools restantes e sai. O prazo total é de 13 s, e o compose dá 15 s. `SIGINT` tem o mesmo efeito. Uma conexão que ainda não enviou os cabeçalhos completos não conta como requisição em andamento e é fechada na hora. O encerramento não depende de a saída de log estar sendo lida.

O servidor fala só HTTP/1.1; HTTP/2 e TLS ficam a cargo do proxy reverso.

O processo pode ser o PID 1 do container e, nesse papel, recolhe processos órfãos deixados pelas tools.

## Proteção das conexões
Valem antes do token, porque qualquer um que alcance a porta pode abrir conexões.

- RF-01: linha de requisição e cabeçalhos somam até 16 KiB por conexão; acima disso, 431.
- RF-02: os cabeçalhos completos precisam chegar em 30 s.
- RF-03: uma escrita sem progresso por 30 s fecha a conexão. Um canal de avisos parado por falta de avisos não é escrita sem progresso.
- RF-04: há até `WLM_CONNECTION_MAX` conexões simultâneas. Se o limite de arquivos abertos do processo não comportar esse número mais os arquivos reservados ao próprio servidor, às métricas (33) e às tools (4 por tool simultânea), o servidor o reduz e avisa no log. Com um limite baixo, a reserva das tools fica com no máximo metade do que sobra. Ao atingir o teto, a nova conexão recebe 503 sem que o servidor espere a requisição. Para o 503 não se perder quando ela chega depois, até 16 recusas por porta, fora do teto, descartam o que chega até o cliente fechar, por no máximo 1 s e 2 MiB; as demais fecham na hora. O encerramento não espera por elas; conexões de loopback têm uma reserva, para a verificação de saúde continuar funcionando.
- RF-06: o corpo da requisição precisa chegar inteiro em 30 s; senão, 408 e a conexão é fechada. `Origin` e token são conferidos antes de ler o corpo.
- RF-07: ao fechar uma conexão depois de responder, o servidor descarta o que ainda chega até o cliente fechar, por no máximo 1 s e 2 MiB, para que o resto da requisição não esconda a resposta (400, 401, 408, 413 e 431). A conexão ocupa o teto nesse tempo, salvo no encerramento, que a fecha na hora.
- RF-05: avisos repetidos de falha ao aceitar ou de teto atingido têm frequência limitada no log.

## Stack
- Rust estável (1.101.0 em 2026-12-27), com axum e tokio, em uma única thread de atendimento. Leitura de disco, criação de processos e outro trabalho bloqueante ficam em threads à parte. Medido com 4 núcleos, o modo de uma thread atendeu mais requisições com menos da metade da CPU. Ver [0002](decisions/0002-linguagem-rust.md) e [0003](decisions/0003-protocolo-proprio.md).
- O SDK oficial `rmcp` entra apenas como dependência de teste, no papel de cliente.
- Imagens, plataformas e registros: [009](009-imagens-e-distribuicao.md).
- Testes, logs e métricas: [010](010-qualidade-e-observabilidade.md).

## Contratos
O contrato externo é o próprio MCP, descrito em [004](004-protocolo-e-transportes.md). Não há OpenAPI, porque as únicas rotas fora do MCP são `/healthz` e `/metrics`.

## Critérios de aceite
- [x] As dependências entre módulos seguem a tabela acima. Evidência: testes de dependência em `src/lib.rs`, que também veem importação agrupada.
- [x] O processo encerra de forma limpa com `SIGTERM`. Evidência: `sigterm_waits_for_the_request_in_progress_and_exits_with_zero` e `unfinished_request_does_not_delay_the_exit`.
- [x] Cada falha da tabela tem um teste. Evidência: `tests/startup.rs`, `tests/server.rs`, `tests/mcp_content.rs`, `tests/tools_lifetime.rs` e `src/main.rs`.

## Fora de escopo
Banco de dados, mensageria, cache externo, migrations, backup e várias réplicas com sessões compartilhadas.

## Decisões relacionadas
- [0002](decisions/0002-linguagem-rust.md), [0003](decisions/0003-protocolo-proprio.md)
