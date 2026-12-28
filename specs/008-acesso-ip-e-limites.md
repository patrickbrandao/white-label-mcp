# 008 — Acesso, IP do cliente e limites

Status: aprovada
Depende de: 003, 004

## Contexto
Quem acessa o servidor pode executar as tools. O MVP protege por token opcional e precisa saber o IP real do cliente para aplicar limites e registrar logs, mesmo atrás de um proxy reverso.

## Token
- RF-01: o token chega em `Authorization: Bearer <token>`. Token em URL não é aceito. O esquema vale em qualquer caixa. `Authorization` vazio ou repetido é falha de token, exceto no acesso aberto, em que é ignorado.
- RF-02: o token global (`WLM_TOKEN` ou `WLM_TOKEN_FILE`) é conferido primeiro e vale para todos os servidores MCP do container.
- RF-03: se o global estiver ausente ou não conferir, é conferido o token de `server.json/yaml`, vindo de arquivo, variável de ambiente ou valor direto.
- RF-04: o acesso é aberto apenas quando não há token global nem token do servidor. Nesse caso, um aviso vai para o log quando o servidor MCP é carregado.
- RF-05: referência a arquivo ou variável que não exista ou esteja vazia deixa o servidor MCP indisponível, com 503, mesmo para quem traz o token global certo. Ele nunca fica aberto por erro de configuração.
- RF-06: falha de token responde 401 com `WWW-Authenticate: Bearer`, sem dizer qual token foi conferido.
- RF-07: a comparação é feita em tempo constante. O token não aparece em logs, métricas nem mensagens de erro.
- RF-08: token em `value` gera aviso no log, sem o valor.
- RF-09: `/healthz` e as métricas não exigem token.
- RF-21: quando a troca de token ou a remoção dele muda quem pode acessar um servidor, os canais de eventos já abertos com um token que deixou de valer são encerrados quando `server.*` é relido: no intervalo de atualização seguinte; com o servidor ocioso, na requisição seguinte, antes de qualquer aviso; com `WLM_REFRESH_MODE=off`, ao reiniciar ou depois da liberação da RAM. Cada requisição já confere o token de novo.

| Token global | Token do servidor | Aceita |
|---|---|---|
| ausente | ausente | qualquer acesso, com aviso no log |
| presente | ausente | só o global |
| ausente | presente | só o do servidor |
| presente | presente | qualquer um dos dois |

## `Origin`
- RF-10: requisição sem `Origin` é aceita; clientes que não são navegadores não o enviam.
- RF-11: com `Origin`, é aceita se a origem estiver em `WLM_ALLOWED_ORIGINS`. Com a variável vazia, só são aceitas origens em `localhost`, `127.0.0.1` ou `[::1]`, em qualquer porta e esquema.
- RF-12: origem não aceita, `null` ou cabeçalho repetido responde 403. Origens aceitas recebem os cabeçalhos CORS necessários.

## IP real do cliente
O resultado é calculado uma vez por requisição e usado por limites, sessões e logs.

- RF-13: com `TRUSTED_PROXIES` vazia, são confiáveis as faixas privadas da tabela abaixo. Com valor, valem somente os prefixos informados, separados por vírgula; IP isolado equivale a `/32` ou `/128`. Uma faixa IPv4 escrita como IPv6 (`::ffff:10.0.0.0/104`) vale pela IPv4 correspondente; com prefixo menor que 96, é recusada na partida. Consequência do padrão: um cliente que chegue direto de uma faixa privada pode forjar o cabeçalho e escapar do limite por IP. Quem expõe a porta sem proxy, ou usa um Docker que entrega conexões externas com o IP do gateway, deve preencher `TRUSTED_PROXIES`.
- RF-14: entrada inválida em `TRUSTED_PROXIES` impede a inicialização, com mensagem que cita a entrada. A lista efetiva vai para o log de inicialização.
- RF-15: se o IP da conexão não for confiável, ele é o IP do cliente e os cabeçalhos são ignorados.
- RF-16: se for confiável, todas as ocorrências de `X-Forwarded-For` são unidas e percorridas da direita para a esquerda; a primeira entrada não confiável é o cliente. Se todas forem confiáveis, vale a mais à esquerda. Limite de 2048 caracteres e 30 entradas, mantendo as da direita; uma entrada que não caiba inteira é descartada.
- RF-17: se `X-Forwarded-For` estiver ausente ou tiver entrada inválida antes de achar o cliente, vale `X-Real-IP`, desde que apareça uma vez e contenha exatamente um IP. Na falta de ambos, vale o IP da conexão, com aviso de frequência limitada.
- RF-18: antes de comparar, remove-se porta e zona, e IPv4 mapeado em IPv6 vira IPv4.
- RF-19: `Forwarded`, `CF-Connecting-IP` e semelhantes são ignorados.
- RF-20: todo log de requisição traz `client_ip`, `client_ip_source` (`x-forwarded-for`, `x-real-ip` ou `tcp`) e `peer_ip`.

Faixas confiáveis por padrão:

| Família | Prefixos |
|---|---|
| IPv4 | `0.0.0.0/8`, `10.0.0.0/8`, `100.64.0.0/10`, `127.0.0.0/8`, `169.254.0.0/16`, `172.16.0.0/12`, `192.0.0.0/24`, `192.0.2.0/24`, `192.88.99.0/24`, `192.168.0.0/16`, `198.18.0.0/15`, `198.51.100.0/24`, `203.0.113.0/24`, `224.0.0.0/4`, `240.0.0.0/4`, `255.255.255.255/32` |
| IPv6 | `::1/128`, `2001:db8::/32`, `4000::/2`, `8000::/1` |

Quando clientes reais chegam de rede privada, VPN ou CGNAT, `TRUSTED_PROXIES` deve conter o IP exato do proxy. O guia de implantação precisa dizer isso.

## Limites por IP
O limite de tools simultâneas por IP está em [006](006-execucao-de-tools.md). Clientes atrás do mesmo endereço público dividem esse limite. Em IPv6, o cliente é o bloco /64; quem controla um bloco maior obtém vários limites.

## Critérios de aceite
- [x] As quatro linhas da tabela de tokens têm teste, com token certo, errado e ausente. Evidência: `token_table` e `either_token_is_enough`.
- [x] Segredo inexistente resulta em 503, nunca em acesso aberto. Evidência: `missing_secret_makes_the_server_unavailable`.
- [x] Com o proxy em `172.18.0.5` e `X-Forwarded-For: 6.6.6.6, 45.80.10.20`, o cliente é `45.80.10.20`. Evidência: testes de `src/access/client_ip.rs`.
- [x] Com conexão direta de `45.80.10.20` e `X-Forwarded-For: 6.6.6.6`, o cliente é `45.80.10.20`. Evidência: testes de `src/access/client_ip.rs`.
- [x] Com `TRUSTED_PROXIES=172.30.0.2/32`, cabeçalhos vindos de `172.18.0.5` são ignorados. Evidência: `untrusted_peer_headers_are_ignored`.
- [x] `TRUSTED_PROXIES=10.0.0.0/33` impede a inicialização e a mensagem cita o valor. Evidência: `invalid_proxy_is_cited`.

## Fora de escopo
OAuth, usuários, papéis, permissão por tool, TLS no próprio servidor e bloqueio por excesso de tentativas.

## Decisões relacionadas
- [0009](decisions/0009-token-opcional.md), [0010](decisions/0010-ip-real-do-cliente.md), [0013](decisions/0013-detalhes-provisorios.md)
