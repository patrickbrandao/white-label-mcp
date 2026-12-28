# 006 — Execução de tools

Status: aprovada
Depende de: 003, 004, 008

## Contexto
Tools executam comandos reais com parâmetros escritos por um agente. O texto do agente nunca pode ser interpretado como comando, e uma tool não pode esgotar a máquina nem ver segredos do servidor.

## Declaração

```yaml
# tools/ping.yaml
name: ping                  # opcional no arquivo individual; deve ser igual ao nome do arquivo
description: Testa a resposta de um host
command: ["ping", "-c", "{{count}}", "{{host}}"]
params:
  host:
    type: string
    description: Nome ou IP
    required: true
    pattern: "^[A-Za-z0-9.:-]+$"
  count:
    type: integer
    default: 3
    minimum: 1
    maximum: 10
env: none                   # none (padrão), all ou uma lista: [API_URL]
timeout: 30s                # opcional
```

O arquivo central usa uma lista: `tools:` seguido dos mesmos campos, com `name` obrigatório.

## Requisitos

### Descoberta
- RF-01: as tools do arquivo central e as da pasta `tools/` se somam. Para o mesmo nome, vale o arquivo de `tools/`, mesmo inválido, com aviso no log. Nome repetido dentro do arquivo central é erro: valeria uma escolha escondida, então as repetidas saem do ar.
- RF-02: o nome da tool e o de cada parâmetro casam com `^[A-Za-z0-9_-]{1,64}$`. `{{nome}}` se escreve sem espaços; com espaços, é texto comum. Uma tool tem até 256 parâmetros. Tipos aceitos em `params`: `string`, `integer`, `number`, `boolean` e lista desses tipos. Uma lista se declara com `type: array` e `items: <tipo>`; nela, `pattern`, `minimum`, `maximum` e `allowLeadingDash` valem para cada item. Campo desconhecido na declaração torna a tool inválida.
- RF-03: `params` é publicado ao cliente como JSON Schema em `inputSchema`, sempre com `type: object` e `additionalProperties: false`, e com a lista `required` na raiz quando algum parâmetro é obrigatório. `pattern` usa a sintaxe de expressões regulares do Rust, sem lookaround nem classes Unicode como `\p{L}`; expressão não aceita invalida a tool.

### Montagem do comando
- RF-04: o processo é criado sem shell. Cada elemento de `command` é um argumento, e o valor de um parâmetro nunca se divide em dois. O programa pode ser um caminho absoluto, um nome procurado no `PATH` ou um caminho dentro da pasta; só este último fica confinado a ela.
- RF-05: um parâmetro do tipo lista, sozinho em um elemento, vira um argumento por item. Dentro de um elemento maior, é inválido.
- RF-06: elemento com parâmetro opcional não informado e sem `default` é omitido.
- RF-07: os valores são validados contra `params` antes de criar o processo. Parâmetro desconhecido é erro. O erro de validação volta como resultado da tool, com `isError: true`, para que o agente possa corrigir a chamada. Tool desconhecida e `arguments` que não seja objeto são erros do protocolo, com `-32602`. `arguments: null` também é erro do protocolo; o campo ausente equivale a um objeto vazio.
- RF-08: texto iniciado por `-` é recusado, para não virar opção do comando, salvo com `allowLeadingDash: true` no parâmetro. A regra vale para o elemento já montado, quando ele começa por parâmetro: um texto vazio não pode deixar o `-` seguinte virar opção. Números não são texto: um negativo é aceito e se controla com `minimum`. Zero negativo é entregue como `0`.
- RF-09: o primeiro elemento de `command` é fixo, sem parâmetros. Se começar com `./`, é relativo à raiz do servidor MCP e não sai dela por `..`, nem da pasta montada por link simbólico. Programa inexistente devolve `isError: true`. Um link da pasta do servidor para outro ponto da pasta montada é aceito, como em [003](003-pasta-e-configuracao.md).
- RF-10: o diretório de trabalho é a raiz do servidor MCP; a entrada padrão é vazia (`/dev/null`). A tool recebe só os descritores 0, 1 e 2: os demais, mesmo os herdados de quem iniciou o servidor, não chegam a ela. Os argumentos somam até 1 MiB; no Linux, cada um tem até 131.071 bytes (128 KiB menos o byte final).

### Ambiente e segredos
- RF-11: por padrão, a tool não recebe variáveis do container. `env: all` herda todas, e uma lista herda só as citadas.
- RF-12: um `PATH` fixo, `/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin`, está sempre presente, para que os comandos sejam encontrados, inclusive com `env: all`.
- RF-13: tokens nunca são repassados. `WLM_TOKEN`, `WLM_TOKEN_FILE` e toda variável citada em `token.env` são removidas, mesmo com `env: all` ou se listadas. No modo vários, valem as variáveis citadas por qualquer servidor MCP do container; se o arquivo de algum deles não puder ser lido, a tool que herda variáveis falha, para não expor um token alheio. As variáveis citadas são conhecidas desde o início, sem depender do primeiro acesso a cada servidor, e uma variável já citada continua barrada enquanto o processo viver, mesmo que o arquivo mude ou suma.
- RF-14: o processo do servidor impede que tools leiam seu ambiente por `/proc`, desligando o atributo `dumpable` no Linux logo ao iniciar. Se não conseguir, encerra com erro. Isso inclui o subcomando `healthcheck`; como há um instante entre o início do processo e a proteção, o binário da imagem tem permissão 0711, que permite executar e impede a leitura desse instante por outro processo do mesmo usuário. A verificação de saúde não pode ser trocada por um comando de shell, que deixaria os tokens legíveis enquanto durasse. O binário precisa ser o PID 1 do container: um init como o do Docker manteria os tokens legíveis no próprio ambiente.

### Limites
- RF-15: ao vencer o tempo limite, o grupo de processos inteiro recebe `SIGTERM` e, após 2 s, `SIGKILL`. O resultado é erro de tempo esgotado, com o texto `timed out`. Se o processo principal sair e um filho mantiver a saída aberta, a chamada termina no máximo no tempo limite. Processos deixados em segundo plano são encerrados quando a tool termina, mesmo que tenham saído do grupo com `setsid`. A resposta de tempo esgotado sai na hora, com a saída parcial, e a vaga da tool só é devolvida quando os processos terminam. Isso inclui os que saíram do grupo: cada um continua ligado à tool que o criou, é encerrado no prazo dela e ocupa a vaga dela, mesmo com outras tools em andamento. No Linux, o vínculo é uma marca herdada pelos processos da tool (`RLIMIT_RTTIME`), que resiste a `setsid` e à troca de ambiente. Um órfão sem marca não ocupa vaga e é encerrado em cerca de 1 s. Ao encerrar, o servidor também espera a parada das tools canceladas ou sem conexão. O campo `timeout` da tool vale sobre o do servidor, e este sobre `WLM_TOOL_TIMEOUT`. Processos terminados são recolhidos em cerca de 10 ms, sem se acumular até o limite de processos do container.
- RF-16: a saída padrão é cortada no limite, e o resultado informa o corte com o texto `truncated`. A saída de erro tem espaço próprio, de até um quarto do limite, com o próprio aviso de corte: ela nunca ocupa o lugar do resultado. Uma resposta soma, assim, até 1,25 limite. O processo segue até terminar ou vencer o tempo.
- A especificação MCP manda limitar a taxa de chamadas, sem definir como. Aqui, o limite é a simultaneidade por IP e no container, com fila limitada.
- RF-17: cada IP de cliente executa até `WLM_TOOL_MAX_PER_IP` tools ao mesmo tempo, e o container, até `WLM_TOOL_MAX_TOTAL`. Endereços IPv6 são agrupados por /64.
- RF-18: chamadas acima desses limites esperam em fila por ordem de chegada, por até o tempo limite da tool. A fila comporta 100 chamadas no container; além disso, a resposta é erro imediato. Fila cheia e espera vencida são resultado da tool, com `isError: true`. As 50 vagas finais só aceitam clientes sem outra chamada em espera, para que um cliente não ocupe a fila inteira.
- RF-22: no Linux, os processos das tools são os primeiros candidatos quando falta memória (`oom_score_adj` em 1000), para que o servidor continue no ar. A tool recebe o valor logo após iniciar, em geral em menos de 0,2 ms; com a CPU saturada, já se mediram 18 ms. Um filho criado no instante da partida pode levar até cerca de 1 s. Os processos que o Docker cria no container, na verificação de saúde e no `docker exec`, têm a mesma prioridade do servidor, que é encerrado antes por ser maior: o limite de memória precisa comportar os dois. As tools herdam do servidor a recusa de páginas de 2 MB ([0018](decisions/0018-alocador-proprio.md)).

### Resultado
- RF-19: saída com código 0 devolve a saída padrão como texto.
- RF-20: código diferente de 0 devolve `isError: true`, com o código, a saída padrão e a saída de erro.
- RF-21: bytes que não são UTF-8 são substituídos, sem falhar a chamada.

## Riscos conhecidos
- Uma tool que mantém muitos processos vivos ainda pode esgotar o limite de processos do container e fazer falhar as demais.
- Com 32 MB e uma centena de tools de vários processos, o servidor sobrevive, mas pode ficar dezenas de segundos sem responder. O padrão do compose, 256 MB, evita isso.
- No Docker Desktop para macOS, a pasta compartilhada pode entregar dados antigos por instantes após uma troca de arquivo.
- As tools rodam com o usuário do servidor: uma delas pode encerrá-lo com `kill`. Quem escreve as tools é o dono do container.
- `docker exec` recebe o ambiente do container, com os tokens de `env`, e fica legível às tools enquanto durar.
- A varredura de órfãos também encerra um processo deixado em segundo plano por `docker exec`. Ela só roda enquanto há tools em execução; com o servidor ocioso, esse processo continua até a próxima chamada.
- Uma tool que deixa um processo em segundo plano (`cmd &`) com a saída aberta prende a chamada até ele terminar ou o tempo vencer.
- Uma tool que apague de propósito a própria marca pode manter um processo por até cerca de 1 s fora dos limites.
- Depois do limite de saída, o restante é descartado com pausas, para não ocupar a CPU: uma tool que escreve muitos gigabytes pode esgotar o tempo.
- Uma tool lê tudo o que o usuário do container pode ler, inclusive `server.json`. Um token em `value` fica ao alcance dela; por isso `file` ou `env` são preferíveis.
- O programa é conferido antes de ser executado pelo caminho; quem altera a pasta montada nesse intervalo muda o que roda. Essa pessoa já pode trocar a declaração da tool.
- Com `file`, o arquivo do token também é legível pela tool. A forma mais protegida é `env`.

## Critérios de aceite
- [x] Parâmetros com `;`, `$()`, aspas, espaços e quebras de linha chegam intactos como um único argumento. Evidência: `text_arrives_intact_as_one_argument`.
- [x] Um processo que cria filhos é encerrado por completo no tempo limite. Evidência: `time_limit_ends_the_whole_group`.
- [x] Nenhuma combinação de `env` expõe um token, nem a leitura de todo `/proc/*/environ` do container, testada na imagem com o compose de exemplo. Evidência: `tests/tools_secrets.rs`, `tests/tools_environment.rs` e a busca de tokens de `scripts/test-image.sh`, nas duas plataformas.
- [x] A 31ª chamada simultânea do mesmo IP espera; a de outro IP executa. Evidência: `thirty_calls_of_one_address_run_by_default`.
- [x] Saída acima do limite volta cortada e sinalizada. Evidência: `output_is_cut_at_the_limit`.

## Fora de escopo
Tools via HTTP, execução em outro container, sessões interativas e saída parcial durante a execução.

## Decisões relacionadas
- [0008](decisions/0008-execucao-de-tools.md), [0010](decisions/0010-ip-real-do-cliente.md), [0013](decisions/0013-detalhes-provisorios.md)
