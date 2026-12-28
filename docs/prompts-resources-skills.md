# Prompts, resources e skills

Os três são arquivos somente leitura. A função `chamar`, usada nos exemplos, está em [Tools](tools.md#testar).

## Prompts

Um prompt é um texto pronto, com argumentos, que a pessoa escolhe no cliente. Cada arquivo `prompts/<nome>.md` publica um:

```markdown
---
description: Revisa um texto
arguments:
  - name: texto
    description: Texto a revisar
    required: true
  - name: tom
    description: Tom desejado
---
Revise o texto a seguir. Tom desejado: {{tom}}.

{{texto}}
```

| Campo do cabeçalho | Função |
|---|---|
| `description` | Texto mostrado no cliente |
| `arguments` | Lista de argumentos, até 256 |
| `arguments[].name` | Nome; obrigatório |
| `arguments[].description` | Texto mostrado no cliente |
| `arguments[].required` | `true` se for obrigatório; padrão `false` |

- O cabeçalho é opcional. Sem ele, o arquivo inteiro é o texto.
- `{{nome}}`, sem espaços, é trocado pelo valor. Argumento opcional não informado vira texto vazio.
- Um `{{nome}}` sem argumento declarado invalida o prompt.
- Nomes têm de 1 a 64 letras sem acento, números, `_` e `-`.
- O resultado é uma única mensagem do usuário, só com texto.

Teste:

```sh
chamar prompts/get revisar '"name":"revisar","arguments":{"texto":"Segue os anexo.","tom":"formal"}'
```

O Claude Code o lista como `/meu-mcp:revisar (MCP)`. Também se pode digitar `/mcp__meu-mcp__revisar`, a forma que funciona em `claude -p`.

## Resources

Um resource é um arquivo que o cliente lê quando precisa. Todo arquivo em `resources/`, inclusive em subpastas, é publicado com o endereço `wlm://resources/<caminho>`:

| Arquivo | Endereço |
|---|---|
| `resources/precos.csv` | `wlm://resources/precos.csv` |
| `resources/manual/instalação.md` | `wlm://resources/manual/instala%C3%A7%C3%A3o.md` |

Espaços e acentos são codificados, como em uma URL. O tipo vem da extensão. Texto UTF-8 é entregue como texto; o resto, em Base64.

`resources.yaml`, na raiz do servidor, acrescenta dados à lista:

```yaml
resources:
  manual/instalação.md:
    title: Manual de instalação
    description: Passo a passo para novos clientes
  precos.csv:
    description: Tabela de preços vigente
    mimeType: text/csv
```

| Campo | Função |
|---|---|
| `title` | Nome para exibição |
| `description` | Quando usar o arquivo |
| `mimeType` | Troca o tipo deduzido da extensão |

Teste:

```sh
chamar resources/list
chamar resources/read wlm://resources/precos.csv '"uri":"wlm://resources/precos.csv"'
```

## Skills

Uma skill ensina o agente a fazer uma tarefa. É uma pasta em `skills/` com um `SKILL.md`, no formato [Agent Skills](https://agentskills.io/specification), e os arquivos que ele citar:

```
skills/
  notas-de-versao/
    SKILL.md
    referencias/formato.md
```

```markdown
---
name: notas-de-versao
description: Escreve notas de versão. Use ao publicar uma versão nova.
---
1. Liste as mudanças desde a última versão.
2. Escreva as notas no formato de referencias/formato.md.
```

- `name` e `description` são obrigatórios. `name` é igual ao nome da pasta, com letras minúsculas sem acento, números e hífens simples no meio, até 64 caracteres. `description` tem até 1024 caracteres.
- Outros campos do cabeçalho são aceitos e repassados ao cliente.
- Cada skill tem até 512 arquivos, 512 subpastas e 16 MiB no total. Acima disso, ela sai do ar, e o log traz o motivo, como `more than 512 files or 512 folders`.

O cliente chega às skills por três caminhos:

1. **Extensão de skills do MCP** (`io.modelcontextprotocol/skills`), para clientes da versão 2026-07-28 que a conhecem. A extensão ainda é Beta: pode mudar de forma incompatível, e poucos clientes a atendem.
2. **Tools automáticas** `list_skills` e `read_skill`, para os demais. Aparecem quando há skills. `WLM_SKILL_TOOLS=false` as desliga em todos os servidores, e `skillTools` em `server.yaml`, em um só.
3. **Resources**: o `SKILL.md` de cada uma aparece em `resources/list`, e qualquer arquivo dela é lido em `skill://<nome>/<arquivo>`.

Teste:

```sh
chamar skills/list
chamar tools/call read_skill '"name":"read_skill","arguments":{"name":"notas-de-versao"}'
```

`read_skill` devolve só texto. Os scripts de uma skill não são executados pelo servidor: para isso, declare uma [tool](tools.md).

## Fora de escopo

Prompts com várias mensagens ou imagens, modelos de URI em resources e assinatura de resources nas versões anteriores à 2026-07-28.
