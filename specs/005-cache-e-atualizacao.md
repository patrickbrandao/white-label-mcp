# 005 — Cache e atualização

Status: aprovada
Depende de: 003, 004

## Contexto
Ler o disco a cada pedido desperdiça I/O; manter tudo na RAM contraria a meta de 32 MB. O servidor lê sob demanda, guarda o que foi pedido e devolve a memória quando ninguém usa.

## Requisitos

### Leitura
- RF-01: nenhum arquivo de conteúdo é lido na inicialização. Ela apenas verifica quais nomes existem, para escolher o modo. A exceção é o arquivo central de cada servidor (`server.json` ou `server.yaml`): ele é lido para conhecer as variáveis que guardam tokens e saber quais servidores os exigem, sem ficar em cache.
- RF-02: na primeira requisição que precise de um item, o arquivo é lido, validado e guardado.
- RF-03: requisições simultâneas do mesmo item ausente fazem uma única leitura.

### Limites
- RF-04: o teto de `WLM_CACHE_MAX_BYTES` é global, somando todos os servidores MCP do container.
- RF-05: ao atingir o teto, sai o item usado há mais tempo, de qualquer servidor. Um item que saiu, mas ainda está sendo enviado a um cliente lento, continua contando no teto. Sem espaço, um arquivo acima de 24 KiB é enviado em partes, direto do disco; prompt ou `INSTRUCTIONS.md` acima desse tamanho responde `-32603` até haver espaço.
- RF-06: arquivo maior que `WLM_CACHE_MAX_FILE` não entra no cache: é lido do disco a cada pedido e enviado em partes, sem ser carregado inteiro.
- RF-18: cada pasta de conteúdo comporta até o teto do cache dividido por 512 itens, com mínimo de 1.024; acima disso, vale a lista anterior ou, sem ela, a resposta é erro, nunca uma lista incompleta. Até quatro leituras de disco ocorrem ao mesmo tempo, e seus buffers temporários ficam fora do teto.
- RF-07: arquivos de definição (`server`, `tools`, `resources`, `prompts/*.md`, `SKILL.md` e `INSTRUCTIONS.md`) acima de `WLM_CACHE_MAX_FILE` são inválidos.

### Atualização
- RF-08: em `poll`, o servidor MCP em uso é checado a cada `WLM_REFRESH_INTERVAL`. A checagem compara data e tamanho e relê só o que mudou, quando for pedido.
- RF-09: em `watch`, avisos do sistema operacional (inotify, no Linux) invalidam o item. Se o aviso não estiver disponível no volume, o servidor registra aviso e passa a usar `poll`, no processo inteiro. O mesmo vale para uma pasta que não pode ser observada por falta de permissão. É o caso de volumes de rede, como NFS e SMB. Um `server.*` que não cabe no cache e define o acesso de um canal aberto também é conferido por intervalo.
- RF-10: em `off`, o conteúdo em cache não é checado; ele só é relido depois de liberado ou ao reiniciar.
- RF-11: quando uma lista muda, clientes com canal de avisos aberto recebem a notificação correspondente.
- RF-19: um arquivo que some entre a listagem e a leitura não é uma falha. A varredura é refeita até duas vezes, com 20 ms de espera: o apagado fica fora da lista ou responde como inexistente, e o que voltou é lido. O que demorar mais volta na checagem seguinte. Se a pasta do servidor for removida durante a requisição, as listas vêm vazias. Vale também para uma pasta de itens apagada depois de aberta e para um JSON que some depois de listado, que não é trocado pelo YAML de mesmo nome. Não vale para `server.json/yaml`, que segue RF-17.

### Ociosidade
- RF-12: um servidor MCP sem requisições por `WLM_IDLE_TIMEOUT` tem o cache liberado e para de ser monitorado. A próxima requisição recarrega e retoma o monitoramento.
- RF-13: uma conexão aberta sem requisições não conta como uso. Tool em execução conta.
- RF-14: na liberação, fica na RAM só um resumo das listas para cada servidor com canal de avisos aberto. Se o conteúdo mudou, o aviso sai na retomada.

### Conteúdo inválido
- RF-15: um item inválido sai do ar sozinho; o erro vai para o log com arquivo e motivo, uma vez por versão do arquivo. Se o mesmo erro voltar depois de uma correção, é registrado de novo. Um item que nunca teve versão válida em cache e quebra some das listas na verificação seguinte.
- RF-16: se havia versão válida em cache, ela continua valendo até a correção do arquivo ou a liberação da RAM. O mesmo vale para uma pasta de itens que existe mas não pode ser lida: a lista anterior permanece, com um erro no log.
- RF-17: `server.json/yaml` inválido, sem versão válida em cache, deixa aquele servidor MCP indisponível, com 503. Ele define o acesso, e ignorá-lo poderia abrir um servidor protegido. A ausência anterior do arquivo não conta como versão válida. Se o arquivo de um servidor com token sumir, a ausência precisa durar 5 s antes de o acesso abrir, porque editores e o Git apagam e recriam arquivos; até lá vale a versão anterior ou, se ela já saiu do cache, a resposta é 503. O servidor guarda na RAM, fora do teto, que aquele servidor MCP tinha token, nunca o token. Isso vale também para um servidor que ainda não recebeu acesso. Os 5 s contam da primeira requisição que nota a falta. Um arquivo desses modificado há menos de 100 ms, ou com data no futuro, só vale depois de ser visto sem mudança durante essa espera, para não ler uma gravação pela metade. Só vale a versão vista sem mudança: se o arquivo, ou o do segredo, mudar até o fim da leitura, vale a versão anterior ou, sem ela, a resposta é 503, e o disco é consultado de novo em 500 ms. Limite conhecido: uma pasta criada com o processo no ar e cujo arquivo suma antes da primeira leitura abre sem token, porque nada indicou que ela o exigia; `WLM_TOKEN` protege também esse caso.

## Critérios de aceite
- [x] Com o servidor ocioso, nenhuma leitura de disco ocorre após a liberação. Evidência: `idle_server_is_released_and_the_disk_is_left_alone`; por fora, 4 chamadas ao sistema em 10 s.
- [x] Após a liberação de um servidor, a memória do cache dele volta a zero nas métricas. Evidência: `idle_release_is_counted`.
- [x] O cache nunca passa do teto sob carga com arquivos variados. Evidência: `cache_never_exceeds_the_limit_under_load`.
- [x] Alterar um arquivo em uso aparece ao cliente em até um intervalo de atualização. Evidência: `change_appears_within_one_interval`.
- [x] Arquivo quebrado mantém a versão anterior e gera um único erro no log. Evidência: `broken_files_keep_the_previous_version_with_one_error_each`.

## Fora de escopo
Cache em disco ou compartilhado entre containers.

## Decisões relacionadas
- [0007](decisions/0007-cache-sob-demanda.md), [0013](decisions/0013-detalhes-provisorios.md)
