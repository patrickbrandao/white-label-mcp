# 004 — Protocolo e transportes

Status: aprovada
Depende de: 001, 003

## Contexto
A versão 2026-07-28 do MCP removeu o `initialize` e as sessões, mas muitos clientes ainda usam as versões anteriores. O servidor atende os dois grupos, com implementação própria do protocolo.

As fontes oficiais e a data da última leitura estão em [docs/padroes-mcp.md](../docs/padroes-mcp.md).

## Versões atendidas

| Versão | Transporte | Sessão | Instruções devolvidas em |
|---|---|---|---|
| 2026-07-28 | Streamable HTTP, só POST | não existe | `server/discover` |
| 2025-11-25 | Streamable HTTP | `Mcp-Session-Id` | `initialize` |
| 2025-06-18 | Streamable HTTP | `Mcp-Session-Id` | `initialize` |
| 2025-03-26 | Streamable HTTP, com lotes JSON-RPC | `Mcp-Session-Id` | `initialize` |
| 2024-11-05 | HTTP+SSE | conexão SSE | `initialize` |

## Rotas

| Rota no modo único | Rota no modo vários | Uso |
|---|---|---|
| `/mcp` | `/<pasta>/mcp` | Streamable HTTP, todas as versões |
| `/sse` | `/<pasta>/sse` | Abertura da conexão HTTP+SSE |
| `/messages` | `/<pasta>/messages` | Mensagens do cliente no HTTP+SSE |
| `/healthz` | `/healthz` | Saúde do processo |

Pasta inexistente responde 404.

## Requisitos

### Comuns
- Nomes de cabeçalhos são comparados sem diferenciar maiúsculas, como manda o HTTP.
- RF-01: o conteúdo de `INSTRUCTIONS.md` é devolvido no campo `instructions` de `server/discover` e de `initialize`. Sem o arquivo, o campo é omitido.
- RF-02: `Origin` presente e não permitido responde 403. A regra de permissão está em [008](008-acesso-ip-e-limites.md).
- RF-03: o corpo da requisição tem limite de 1 MiB; acima disso, 413. Corpos acima de 16 KiB dividem um teto global de 8 MiB, para que muitos envios simultâneos não esgotem a RAM; sem espaço, esperam até 30 s e recebem 503. O espaço é ocupado conforme os bytes chegam, e um corpo sem progresso por 5 s responde 408. Uma reserva de 1 MiB dentro do teto garante que sempre haja um corpo capaz de terminar. Os 503 por falta de espaço ou de conexão trazem `Retry-After: 5`.
- RF-28: `Accept` que exclua JSON, ou SSE nos canais, responde 406, inclusive por `q=0`; `POST /messages`, do HTTP+SSE, não confere `Accept`, porque responde pelo canal; `Content-Type` que não seja JSON, 415. Cabeçalho MCP repetido é recusado. Na versão 2026-07-28, `GET` e `DELETE` respondem 405.
- RF-04: `tools/list`, `prompts/list` e `resources/list` devolvem os itens em ordem alfabética estável, com paginação. `resources/templates/list` devolve sempre uma lista vazia, pois modelos de URI estão fora de escopo.
- RF-26: uma página tem até 100 itens ou cerca de 64 KiB, o que vier primeiro. Cursor inválido responde `-32602`.
- RF-27: o `id` de uma requisição é texto ou inteiro, com até 1024 bytes.
- RF-05: respostas SSE incluem `X-Accel-Buffering: no`.

### Versão 2026-07-28
- RF-06: `server/discover` informa as versões atendidas no Streamable HTTP (as quatro primeiras da tabela), as capacidades e a identidade do servidor.
- RF-07: os cabeçalhos `MCP-Protocol-Version`, `Mcp-Method` e, em `tools/call`, `resources/read` e `prompts/get`, `Mcp-Name` são obrigatórios e devem coincidir com o corpo. Divergência ou ausência: 400 com o erro `HeaderMismatch` (`-32020`). `Mcp-Name` no formato `=?base64?...?=` é decodificado antes da comparação. Notificações não passam por essa conferência e recebem 202. Corpo cujo `_meta` não traga `protocolVersion` ou `clientCapabilities`: 400 com `-32602`.
- RF-08: versão não atendida: 400 com `UnsupportedProtocolVersion` (`-32022`), com `data.supported` (versões atendidas) e `data.requested` (versão pedida).
- RF-09: método desconhecido: 404 com `-32601`.
- RF-10: resultados trazem `resultType: "complete"`. Os que a especificação define como armazenáveis trazem `ttlMs` igual ao intervalo de atualização e `cacheScope: "private"`. Com `WLM_REFRESH_MODE=off`, `ttlMs` usa 30 s. Todo resultado traz a identidade do servidor no `_meta`, em `serverInfo`, com a chave definida pela especificação.
- RF-11: `subscriptions/listen` entrega avisos de mudança nas listas e nos resources assinados, com uma linha de comentário a cada 15 s para manter a conexão. A primeira mensagem é `notifications/subscriptions/acknowledged`, enviada só quando o servidor já compara mudanças: nenhuma mudança posterior a ela se perde. Depois de um aviso, qualquer leitura traz a versão nova ou uma mais nova; uma única escrita pode gerar dois avisos iguais. Todo aviso traz `io.modelcontextprotocol/subscriptionId` no `_meta`. Cada assinatura aceita até 256 URIs de resources, com 64 KiB no total; acima disso, `-32602`. As assinaturas abertas somam até 4 MiB de RAM estimada no processo: o texto das URIs mais 288 bytes por URI. Sem espaço, 503 com `Retry-After`. Um cliente sozinho ocupa até metade desse teto, com o mesmo agrupamento de IP de [006](006-execucao-de-tools.md). Assinatura só de listas não ocupa o teto. URI que nunca poderia existir fica fora da confirmação, sem erro. Quando o servidor encerra a assinatura, envia a resposta final da requisição.
- RF-12: fechar a conexão de uma chamada cancela a tool em execução.

### Versões com `initialize`
- RF-13: sem `MCP-Protocol-Version` e sem versão no corpo, uma requisição que não seja `initialize` usa a versão negociada na sessão; sem sessão, é tratada como 2025-03-26. Dentro de uma sessão, vale a versão negociada nela: um cabeçalho com outra versão não libera recursos que ela não tem, como lotes.
- RF-14: `initialize` negocia a versão (versão não atendida resulta em 2025-11-25; 2024-11-05 também é aceita no Streamable HTTP), cria a sessão e devolve `Mcp-Session-Id` com valor aleatório de 128 bits ou mais.
- RF-15: requisição sem o identificador responde 400; com identificador desconhecido ou expirado, 404, o que faz o cliente iniciar outra sessão. O corpo do erro é JSON-RPC, com `-32600`.
- RF-16: `GET` abre o canal de avisos do servidor; `DELETE` responde 204, encerra a sessão, fecha o canal e cancela as chamadas. Há um canal por sessão: abrir outro fecha o anterior. Canal aberto ou chamada em andamento mantém a sessão viva. O `GET` e o `/sse` também enviam uma linha de comentário a cada 15 s.
- RF-17: a sessão guarda apenas identificador, servidor, versão, IP de criação, instante do último uso e a referência ao canal aberto.
- RF-18: ao atingir `WLM_SESSION_MAX`, uma sessão do cliente que tem mais sessões é encerrada, para que um cliente não derrube os outros: a sem uso há mais tempo, começando pelas que não têm canal aberto. Cliente é o IP de criação, com IPv6 agrupado por /64, como nos limites de tools; em empate, sai a sessão sem uso há mais tempo. Uma sessão com chamada em andamento só é encerrada se não houver outra do mesmo cliente ou dos que empatam com ele: manter chamadas abertas não transfere a perda aos demais. Um lote conta como uma chamada em andamento do começo ao fim. Se ainda assim a sessão sair, as chamadas dela terminam normalmente; só o `DELETE` as cancela, com os itens de lote que não começaram. Conexões HTTP+SSE não entram nessa conta; quem as limita é `WLM_CONNECTION_MAX`.
- RF-19: nestas versões, `resources/subscribe` não é oferecido, e a capacidade `subscribe` não é anunciada. Os avisos de mudança nas listas são.
- RF-20: lotes JSON-RPC só são aceitos em 2025-03-26, com até 50 mensagens. Lote maior é recusado com 400 e `-32600`; o limite não existe na especificação e protege CPU e RAM. `initialize` dentro de lote é erro daquele item. As mensagens de um lote são atendidas em sequência.
- RF-25: nestas versões e no HTTP+SSE, `notifications/cancelled` cancela a chamada em andamento, inclusive a tool. O POST da chamada cancelada termina com 202 e sem corpo. No Streamable HTTP, a queda da conexão de um POST não cancela a chamada; vale o tempo limite da tool.

### HTTP+SSE (2024-11-05)
- RF-30: o HTTP+SSE negocia as versões até 2025-11-25.
- RF-21: `GET /sse` abre a conexão e envia o evento `endpoint` com a URL de mensagens e um identificador aleatório.
- RF-22: respostas chegam como eventos `message` nessa conexão; o POST em `/messages` responde 202. Sem identificador, responde 400; com identificador desconhecido ou de outro servidor MCP, 404.
- RF-23: a URL do evento `endpoint` é relativa à origem, para funcionar atrás de proxy reverso.
- RF-29: cada conexão tem até 32 requisições pendentes; acima disso, 503. Requisições em espera ocupam até 1 MiB por conexão e 4 MiB no processo; respostas de tools que esperam o cliente ler, até 1,5 MiB por conexão e 4 MiB no processo, em conta separada. Uma tool só começa com espaço reservado para a maior resposta possível, com a saída de erro, o texto em volta e 2 KiB de estruturas; se as outras conexões não o liberarem em 35 s, a resposta é `-32603`. Com a saída padrão, isso permite até 8 tools simultâneas por conexão HTTP+SSE e 22 no processo. Com limite de saída acima de cerca de 1,2 MiB, a resposta pode passar da reserva: no máximo 2 ao mesmo tempo no processo. Lotes não são aceitos.
- RF-24: fechar a conexão encerra a sessão e as tools que ela iniciou.

## Capacidades não oferecidas
Roots, sampling, elicitation e logging do protocolo não são implementados. Os três primeiros não têm uso em um servidor de conteúdo; roots, sampling e logging estão obsoletos desde 2026-07-28.

## Critérios de aceite
- [x] A suíte oficial de conformidade passa em 2025-03-26, 2025-06-18, 2025-11-25 e 2026-07-28, nos cenários aplicáveis listados em [010](010-qualidade-e-observabilidade.md). Evidência: `tests/conformance/run.sh`, nos dois modos: 1, 10, 12 e 17 cenários, sem reprovação.
- [x] Testes próprios cobrem a versão 2025-03-26: lotes, requisição sem cabeçalho de versão, tools, prompts e resources. Evidência: `tests/mcp_batches.rs`, `batch_calls_tools_in_order` e `tests/mcp_content.rs`.
- [x] Testes próprios cobrem o ciclo HTTP+SSE: conexão, `endpoint`, `initialize`, chamada e encerramento. Evidência: `tests/mcp_http_sse.rs` e `closing_http_sse_cancels_its_calls`.
- [x] Um cliente do SDK oficial lista e chama uma tool. Evidência: `sdk_lists_and_calls_tools`.
- [x] As rotas do modo vários passam nos mesmos testes do modo único. Evidência: macro `mcp_tests!` e suíte de conformidade, nos dois modos.

## Fora de escopo
Transporte stdio, WebSocket e retomada de streams com `Last-Event-ID`.

## Decisões relacionadas
- [0003](decisions/0003-protocolo-proprio.md), [0004](decisions/0004-versoes-e-transportes.md), [0013](decisions/0013-detalhes-provisorios.md), [0015](decisions/0015-alinhamento-com-as-fontes-mcp.md)
