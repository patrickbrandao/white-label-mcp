# 007 — Prompts, resources e skills

Status: aprovada
Depende de: 003, 004, 005

## Contexto
Os três tipos de conteúdo são arquivos somente leitura. Cada um segue a forma mais simples de escrever à mão.

## Prompts

```markdown
---
description: Revisa um texto
arguments:
  - name: texto
    description: Texto a revisar
    required: true
---
Revise o texto a seguir: {{texto}}
```

- RF-01: `prompts/<nome>.md` publica o prompt `<nome>`, com nome no formato `^[A-Za-z0-9_-]{1,64}$`.
- RF-02: o corpo vira uma mensagem de texto do papel `user`.
- RF-03: `{{argumento}}` é trocado pelo valor informado em todas as ocorrências, em uma única passada; o valor não é interpretado de novo.
- RF-04: argumento obrigatório ausente é erro; argumento desconhecido é ignorado. Argumento opcional ausente vira texto vazio.
- RF-21: o nome de um argumento casa com `^[A-Za-z0-9_-]{1,64}$`. `{{nome}}` se escreve sem espaços; com espaços, é texto comum. Um prompt tem até 256 argumentos.
- RF-05: `{{nome}}` no corpo sem argumento declarado torna o prompt inválido.

## Resources
- RF-06: todo arquivo em `resources/`, inclusive em subpastas, é publicado com URI `wlm://resources/<caminho>`, com os caracteres especiais codificados. A listagem desce até 32 subpastas; abaixo disso, o arquivo pode ser lido pela URI, mas não é listado.
- RF-07: o tipo vem da extensão; sem extensão conhecida, `text/plain` para UTF-8 válido e `application/octet-stream` nos demais.
- RF-22: `resources/list` segue a ordem da URI e omite `mimeType` quando ele só pode ser conhecido lendo o arquivo.
- RF-08: conteúdo UTF-8 é devolvido em `text`; o restante, em `blob` Base64.
- RF-09: `resources.json/yaml` acrescenta `title`, `description` e `mimeType` por caminho. `title` só é enviado a partir da versão 2025-06-18, que o criou. Caminho inexistente gera aviso.

```yaml
resources:
  manual/instalacao.md:
    title: Manual de instalação
    description: Passo a passo para novos clientes
```

- RF-10: caminho com `..` ou que saia de `resources/` responde como recurso inexistente (`-32602` na versão 2026-07-28; `-32002` nas anteriores). O erro de recurso inexistente traz a URI pedida em `data.uri`.

## Skills
Uma skill é uma pasta em `skills/` com `SKILL.md`, no formato Agent Skills.

### Extensão oficial
- RF-11: na versão 2026-07-28, o servidor declara `io.modelcontextprotocol/skills`, junto com a capacidade `resources`, e implementa `skills/list` e `skills/get`. `skills/get` recebe em `params.uri` a URI do `SKILL.md`; skill desconhecida responde `-32602`. Os arquivos são lidos por `resources/read` em `skill://<nome>/<arquivo>`, em qualquer versão. Nas versões anteriores, para as quais a extensão não foi definida, as skills são descobertas pelas tools automáticas.
- RF-20: o `SKILL.md` de cada skill aparece em `resources/list`, com o `name` e a `description` do cabeçalho. Os arquivos auxiliares aparecem só em `skills/list` e `skills/get`.
- RF-12: o nome da pasta deve ser igual ao campo `name` do cabeçalho; `name` e `description` são obrigatórios. `name` tem de 1 a 64 caracteres `a-z`, `0-9` e hífen, sem hífen no início, no fim ou repetido. `description` tem de 1 a 1024 caracteres.
- RF-13: cada entrada traz a `uri` do `SKILL.md`, o `frontmatter` com todos os campos do cabeçalho, com os valores como o YAML os lê (`version: 1.10` é o número 1.1; use aspas para manter o texto), e em `resources` todos os arquivos da skill, cada um com `uri`, `digest` (`sha256:<hexadecimal>`) e `size`. O digest é calculado em partes na primeira listagem; em cache ficam só os digests, não os conteúdos. Um arquivo que muda durante o cálculo não derruba a lista: a skill sai com os últimos digests válidos ou, se não houver, fica fora daquela resposta, com aviso no log.
- RF-14: se um arquivo mudou desde o cálculo do digest, a entrada da skill é refeita antes da leitura seguinte.
- RF-15: skill com mais de 512 arquivos ou 16 MiB no total é inválida, conforme os limites da extensão. Subpastas não contam como arquivos e têm teto próprio, também de 512. Uma skill aparece ou some ao mesmo tempo em todas as vias: `skills/list`, `skills/get`, `resources/list`, `resources/read` e tools automáticas. A regra vale também quando ela passa do limite depois de publicada, e a varredura não se repete a cada pedido. Acima do limite, a skill sai mesmo que a versão anterior do `SKILL.md` esteja em cache. Com o `SKILL.md` quebrado, a versão anterior continua só enquanto o texto dela estiver em cache; com ele apagado, a skill foi removida.

### Tools automáticas
- RF-16: como o suporte dos clientes à extensão ainda está em implantação, o servidor publica também `list_skills` (nome e descrição) e `read_skill` (parâmetros `name` e `file`, com `SKILL.md` como padrão). `read_skill` devolve só texto; arquivo binário resulta em `isError: true`.
- RF-17: as duas só aparecem quando há skills e podem ser desligadas por `WLM_SKILL_TOOLS` ou por `skillTools` no arquivo do servidor, que vale sobre a variável.
- RF-18: tool do usuário com o mesmo nome vale sobre a automática, com aviso. Se ela for inválida, a automática volta a valer, e o erro do arquivo vai para o log.
- RF-19: elas não criam processos nem contam nos limites de execução. A saída respeita o limite de tamanho de tools.

## Critérios de aceite
- [x] O digest de cada arquivo confere com o conteúdo devolvido por `resources/read`. Evidência: `digests_match_the_content`.
- [x] Listar skills não deixa o conteúdo dos arquivos auxiliares no cache. Evidência: teste de cache em `tests/mcp_skills.rs`.
- [x] Tentativas de sair de `resources/` e `skills/` falham, inclusive com codificação de URL e links simbólicos. Evidência: `paths_outside_the_folder_do_not_exist`, `paths_outside_the_skill_do_not_exist` e `symbolic_links_stay_inside_the_folder`.
- [x] Um cliente sem a extensão lista e lê uma skill pelas tools automáticas. Evidência: `clients_without_the_extension_use_the_tools`.

## Fora de escopo
Prompts com várias mensagens ou imagens, modelos de URI e `resources/directory/read`.

## Decisões relacionadas
- [0006](decisions/0006-formato-da-pasta.md), [0011](decisions/0011-publicacao-de-skills.md), [0015](decisions/0015-alinhamento-com-as-fontes-mcp.md)
