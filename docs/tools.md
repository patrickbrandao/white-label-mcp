# Tools

Uma tool é um comando que o agente pode chamar. Você declara o comando e os parâmetros; o servidor confere os valores, executa o processo e devolve a saída.

O comando nunca passa por um shell. Cada parâmetro chega ao programa como um argumento inteiro, com qualquer espaço, aspas ou `$()` dentro.

## Declaração

Um arquivo por tool, em `tools/<nome>.yaml`. O nome do arquivo é o da tool.

```yaml
# tools/saudar.yaml
description: Cumprimenta uma pessoa
command: ["printf", "Olá, %s!", "{{nome}}"]
params:
  nome:
    type: string
    description: Nome da pessoa
    required: true
```

Ou várias em `tools.yaml`, na raiz do servidor, com `name` em cada uma:

```yaml
# tools.yaml
tools:
  - name: hora_utc
    description: Informa a data e a hora em UTC
    command: ["date", "-u", "+%Y-%m-%d %H:%M"]
  - name: versao_do_sistema
    description: Informa a versão do Alpine do container
    command: ["cat", "/etc/alpine-release"]
```

As duas formas se somam. Se o nome estiver nas duas, vale o arquivo de `tools/`. Se ele se repetir dentro de `tools.yaml`, todas as repetidas saem do ar, com o erro no log.

### Campos da tool

| Campo | Padrão | Função |
|---|---|---|
| `name` | nome do arquivo | Obrigatório em `tools.yaml`. Em `tools/`, se existir, deve ser igual ao nome do arquivo |
| `description` | vazio | O que o agente lê para decidir quando usar a tool |
| `command` | obrigatório | Lista com o programa e os argumentos, todos entre aspas |
| `params` | nenhum | Parâmetros, até 256 |
| `env` | `none` | Variáveis de ambiente que a tool recebe |
| `timeout` | o do servidor | Tempo máximo, como `500ms`, `30s` ou `2m` |

Nomes de tools e de parâmetros têm de 1 a 64 letras sem acento, números, `_` e `-`.

### Campos do parâmetro

| Campo | Vale para | Função |
|---|---|---|
| `type` | todos | Obrigatório: `string`, `integer`, `number`, `boolean` ou `array` |
| `items` | `array` | Tipo de cada item; obrigatório na lista |
| `description` | todos | Texto para o agente |
| `required` | todos | `true` se o parâmetro for obrigatório; padrão `false` |
| `default` | todos | Valor usado quando o agente não informa |
| `pattern` | `string` | [Expressão regular](#pattern) |
| `allowLeadingDash` | `string` | Aceita texto iniciado por `-`; padrão `false` |
| `minimum`, `maximum` | `integer`, `number` | Limites do valor |

Em uma lista, `pattern`, `allowLeadingDash`, `minimum` e `maximum` valem para cada item.

### `pattern`

- Use `^` e `$`: sem eles, basta que um trecho combine.
- Aceita classes, grupos, alternativas, repetições e `(?i)`, para ignorar maiúsculas. Não aceita `(?=`, `(?!`, `\1` nem `\p{L}`.
- `\w` não inclui letras com acento. Para aceitá-las, escreva a faixa, como em `[a-zà-ú]`.
- Escreva a expressão entre aspas simples: `'^\d+$'`. Entre aspas duplas, o YAML exige dobrar a barra: `"^\\d+$"`.

### Como o comando é montado

- `{{nome}}`, sem espaços, é trocado pelo valor.
- O primeiro elemento é o programa, sempre fixo. Sem barra, é procurado no `PATH`; com `./`, parte da pasta do servidor.
- A tool roda na pasta do servidor. `bin/x.sh` é relativo a ela.
- Um elemento com parâmetro opcional não informado é omitido inteiro: `"--nivel={{nivel}}"` some sem `nivel`.
- Uma lista sozinha no elemento vira um argumento por item. Dentro de um texto maior, é erro.
- Texto iniciado por `-` é recusado, para o agente não criar opções do comando. Libere com `allowLeadingDash` só se o programa precisar.
- Se um elemento já for um script para `bash -c` ou `sh -c`, **nunca** ponha `{{parâmetro}}` dentro dele: o texto do agente viraria código. Passe-o como argumento e leia `"$1"`.

## Exemplos

### Sem script

Um comando já instalado basta. Este consulta um arquivo da pasta com `jq`:

```yaml
# tools/preco.yaml
description: Informa o preço de um produto pelo código
command: ["jq", "-r", "--arg", "codigo", "{{codigo}}", ".[$codigo] // \"não encontrado\"", "dados/precos.json"]
params:
  codigo:
    type: string
    description: Código do produto, como A10
    required: true
```

```json
{"A10": "R$ 25,00", "B20": "R$ 40,00"}
```

O segundo bloco é `dados/precos.json`.

### Bash

```yaml
# tools/estrelas.yaml
description: Conta as estrelas de um repositório do GitHub
command: ["bash", "bin/estrelas.sh", "{{repositorio}}"]
params:
  repositorio:
    type: string
    description: Dono e nome, como torvalds/linux
    required: true
    pattern: "^[A-Za-z0-9-]+/[A-Za-z0-9._-]+$"
env: [GITHUB_TOKEN]
timeout: 15s
```

```bash
# bin/estrelas.sh
set -euo pipefail
cabecalho=()
[ -z "${GITHUB_TOKEN:-}" ] || cabecalho=(-H "Authorization: Bearer $GITHUB_TOKEN")
curl -sS --fail --max-time 10 "${cabecalho[@]}" "https://api.github.com/repos/$1" |
  jq -r '"\(.full_name): \(.stargazers_count) estrelas"'
```

### Python

Exige a imagem `full`.

```yaml
# tools/estatisticas.yaml
description: Calcula a média e a mediana de uma lista de números
command: ["python3", "bin/estatisticas.py", "{{numeros}}"]
params:
  numeros:
    type: array
    items: number
    description: Números a analisar
    required: true
```

```python
# bin/estatisticas.py
import statistics
import sys

numeros = [float(texto) for texto in sys.argv[1:]]
if not numeros:
    sys.exit("informe ao menos um número")
print("média:", statistics.mean(numeros))
print("mediana:", statistics.median(numeros))
```

### Node

Exige a imagem `full`.

```yaml
# tools/palavras.yaml
description: Lista as palavras mais usadas em um texto
command: ["node", "bin/palavras.mjs", "{{quantidade}}", "{{texto}}"]
params:
  texto:
    type: string
    description: Texto a analisar
    required: true
    allowLeadingDash: true
  quantidade:
    type: integer
    description: Quantas palavras listar
    default: 3
    minimum: 1
    maximum: 20
```

```js
// bin/palavras.mjs
const [quantidade, texto] = process.argv.slice(2);
const contagem = new Map();
for (const palavra of texto.toLowerCase().match(/\p{L}+/gu) ?? []) {
  contagem.set(palavra, (contagem.get(palavra) ?? 0) + 1);
}
const ordem = [...contagem].sort((a, b) => b[1] - a[1]);
for (const [palavra, vezes] of ordem.slice(0, Number(quantidade))) {
  console.log(`${palavra}: ${vezes}`);
}
```

Outros programas entram com uma [imagem própria](implantacao.md#imagem-própria).

## Testar

Esta função chama qualquer método do servidor: `chamar <método> [nome] [parâmetros]`, com os parâmetros em JSON, sem as chaves de fora. Cole-a no terminal, na pasta do `.env`:

```sh
. ./.env
URL=http://localhost:8080/mcp

chamar() {
  curl -sS "$URL" \
    -H "Authorization: Bearer $WLM_TOKEN" \
    -H 'Content-Type: application/json' \
    -H 'Accept: application/json, text/event-stream' \
    -H 'MCP-Protocol-Version: 2026-07-28' \
    -H "Mcp-Method: $1" -H "Mcp-Name: ${2:-}" \
    -d "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"$1\",\"params\":{${3:+$3,}\"_meta\":{\"io.modelcontextprotocol/protocolVersion\":\"2026-07-28\",\"io.modelcontextprotocol/clientCapabilities\":{}}}}"
  echo
}

chamar tools/list
chamar tools/call saudar '"name":"saudar","arguments":{"nome":"Ana"}'
```

Quem tem Node pode usar o cliente oficial de testes:

```sh
npx -y @modelcontextprotocol/inspector --cli http://localhost:8080/mcp --transport http \
  --header "Authorization: Bearer $WLM_TOKEN" \
  --method tools/call --tool-name saudar --tool-arg nome=Ana
```

## O que o agente recebe

| Situação | Resultado |
|---|---|
| Código de saída 0 | A saída padrão, como texto. A saída de erro é descartada |
| Outro código | Erro com o código, a saída padrão e a de erro |
| Valor inválido | Erro com o motivo, sem executar nada; o agente pode corrigir e repetir |
| Tempo esgotado | Erro `timed out`, com a saída até ali |
| Saída acima do limite | O começo de cada saída e o aviso `output truncated` |
| Programa não encontrado ou sem permissão | Erro `The command could not be started` |
| Fila cheia ou espera vencida | Erro que pede para tentar depois |

Exemplo de um script que terminou com código 3:

```
Exit code: 3

stdout:
saida

stderr:
erro
```

Os erros de execução chegam com `isError: true`. Uma tool que não existe é erro do protocolo, `-32602`. A saída é só texto, entregue no fim; bytes que não são UTF-8 são substituídos.

Escreva mensagens de erro que ajudem o agente a corrigir a chamada, e termine o script com código diferente de 0 quando falhar.

## Ambiente

- Por padrão, a tool recebe só `PATH`. Nem `HOME` existe: se o programa precisar dela, ponha `export HOME=/tmp` no script. Com `env: [NOME, OUTRA]`, recebe também as variáveis citadas; com `env: all`, todas as do container.
- `WLM_TOKEN`, `WLM_TOKEN_FILE` e as variáveis usadas em `token.env` nunca são repassadas, nem com `all`.
- `PATH` é fixo: `/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin`.
- A entrada padrão é vazia. Um programa que espera digitação termina ou falha.
- A pasta do servidor é somente leitura. Grave em `/tmp`, que é apagada quando o container é recriado e conta na memória dele. Apague o que criar.

Para dar uma variável às tools, ponha-a no container, pelo [arquivo de ajustes do compose](implantacao.md#compose), e cite-a em `env`:

```yaml
# docker-compose.override.yml
services:
  white-label-mcp:
    environment:
      GITHUB_TOKEN: ${GITHUB_TOKEN:-}
```

### O que uma tool alcança

A tool roda com o mesmo usuário do servidor. Ela lê tudo o que ele lê, inclusive `server.yaml` e as pastas de todos os servidores do container, e pode até encerrá-lo com `kill`. Publique só tools em que você confia. Para isolar clientes ou equipes, use um container para cada um.

## Limites

| Limite | Padrão | Onde muda |
|---|---|---|
| Tempo de execução | 30 s | `timeout` na tool, `limits.toolTimeout` no servidor ou `WLM_TOOL_TIMEOUT`; vale o mais específico |
| Saída padrão | 128 KiB | `limits.toolMaxOutput` no servidor ou `WLM_TOOL_MAX_OUTPUT` |
| Saída de erro, à parte | um quarto do limite da saída padrão | acompanha o da saída padrão |
| Tools simultâneas por IP de cliente | 30 | `WLM_TOOL_MAX_PER_IP` |
| Tools simultâneas no container | 100 | `WLM_TOOL_MAX_TOTAL` |
| Fila | 100 chamadas | fixo |
| Argumentos | 1 MiB no total, 128 KiB cada um | fixo |

- Acima dos limites de simultaneidade, a chamada espera na fila por até o tempo máximo da tool. Metade da fila é reservada a clientes que não têm outra chamada em espera.
- Ao vencer o tempo, o processo e os filhos recebem `SIGTERM` e, 2 s depois, `SIGKILL`.
- **Processos em segundo plano morrem com a tool**, mesmo com `nohup` ou `setsid`. Para um trabalho longo, aumente `timeout` ou envie-o a um serviço fora do container.
- Um processo em segundo plano (`cmd &`) que mantém a saída aberta prende a chamada até terminar ou o tempo vencer. Se ele só serve durante a tool, use `cmd >/dev/null 2>&1 &`.
- Clientes atrás do mesmo endereço público (NAT) dividem os limites por IP. Se chamadas legítimas esperam na fila, aumente `WLM_TOOL_MAX_PER_IP`, até o valor de `WLM_TOOL_MAX_TOTAL`. Se o endereço for o do proxy ou o do gateway, corrija antes o [IP do cliente](acesso.md#ip-do-cliente).

Clientes antigos, por HTTP+SSE, têm ainda um limite de tools ao mesmo tempo, porque o servidor reserva memória para cada resposta:

| Saída máxima | Por conexão | No container |
|---|---|---|
| 128 KiB | 8 | 22 |
| 256 KiB | 4 | 12 |
| 512 KiB | 2 | 6 |
| 1 MiB ou mais | 1 | 2 |

Uma chamada que não consegue espaço em 35 s recebe o erro `-32603`. Com saída de 1 MiB ou mais, duas conexões ocupadas bastam para isso. Prefira manter o padrão e gravar resultados grandes em outro lugar.

A memória e os processos das tools contam nos [limites do container](implantacao.md#limites-do-container).
