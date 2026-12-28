# 003 — Pasta montada e configuração

Status: aprovada
Depende de: 000, 001

## Contexto
A pasta montada é a interface principal do produto. Este documento define o formato dos arquivos, como o modo é escolhido e as variáveis de ambiente.

## Estrutura de um servidor MCP

```
INSTRUCTIONS.md          instruções do servidor, devolvidas ao cliente
server.json | .yaml      identidade e opções (opcional)
tools.json | .yaml       tools, em arquivo central
tools/<nome>.json|.yaml  uma tool por arquivo
skills/<nome>/SKILL.md   skill e seus arquivos auxiliares
prompts/<nome>.md        prompts
resources/**             arquivos publicados como resources
resources.json | .yaml   título e descrição dos resources (opcional)
```

Todos os itens são opcionais.

## Requisitos

### Formatos
- RF-01: se existirem as versões JSON e YAML do mesmo arquivo, o servidor emite um aviso e considera apenas o JSON, mesmo que o JSON seja inválido. A regra vale para todo o projeto.
- RF-02: a extensão YAML aceita é `.yaml`. Um arquivo `.yml`, ou com a extensão em maiúsculas (`.YAML`, `.JSON`), é ignorado, com aviso.
- RF-03: arquivos e pastas iniciados por ponto são ignorados.
- RF-04: links simbólicos só são seguidos quando o destino final está dentro da pasta montada. Em `resources/` e em cada skill, o destino não pode sair da própria pasta. A RF-03 vale para o nome publicado, não para o destino do link: volumes do Kubernetes publicam arquivos por links para uma pasta iniciada por ponto. Um link cujo destino não existe é um arquivo inválido, com erro no log, e não um arquivo ausente: um `server.yaml` nessa situação não abre o acesso, e um `.json` não deixa valer o `.yaml` ao lado.
- RF-18: em arquivos de definição, campo desconhecido e chave repetida são erro. Em `server.json/yaml`, o erro traz a posição e os campos aceitos, mas não o nome recebido, porque ali pode estar um token digitado no lugar errado. O limite é de 64 níveis e 100 mil elementos, contados do mesmo modo em JSON e YAML. Em YAML, uma chave tem até 1.024 caracteres, regra do próprio formato. O cabeçalho de uma skill aceita campos adicionais.

### Modo de operação
- RF-05: com `WLM_MODE=single`, a raiz é um servidor MCP em `/mcp`.
- RF-20: um `server.json/yaml` vazio é inválido e deixa o servidor MCP em 503.
- RF-06: com `WLM_MODE=multi`, cada subpasta é um servidor MCP em `/<pasta>/mcp`. O nome na URL precisa ser idêntico ao da pasta, inclusive em volumes que não diferenciam maiúsculas.
- RF-07: com `WLM_MODE=auto`, o padrão, a raiz decide no carregamento:
  1. se tiver `INSTRUCTIONS.md`, `tools.json`, `tools.yaml` ou uma das pastas `tools`, `skills`, `prompts` ou `resources`, o modo é único;
  2. senão, se alguma subpasta tiver algum desses itens, o modo é vários;
  3. senão, o modo é único.
- RF-08: o modo escolhido e o motivo vão para o log. Trocar de modo exige reiniciar o container.
- RF-19: em `auto`, uma raiz com `server.json/yaml` e subpastas com conteúdo de servidor é ambígua, e o servidor não inicia: a mensagem pede para definir `WLM_MODE`. O token da raiz não protegeria as subpastas, e adivinhar poderia abrir servidores ([0017](decisions/0017-raiz-ambigua.md)). No modo vários, `server.*`, `tools.*`, `resources.*` e `INSTRUCTIONS.md` na raiz são ignorados, com um aviso para cada um. Se as únicas subpastas com conteúdo têm nome inválido, um aviso cita cada uma.
- RF-09: no modo vários, pastas de servidor criadas ou removidas são percebidas sem reiniciar.
- RF-10: no modo vários, o nome da pasta deve casar com `^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$` e não pode ser `mcp`, `sse`, `messages`, `healthz` nem `metrics`. Nome inválido: a pasta é ignorada, com aviso.

### `server.json` ou `server.yaml`

```yaml
name: suporte-acme          # padrão: nome da pasta; no modo único, white-label-mcp
title: Suporte da Acme      # padrão: igual a name
version: 1.2.0              # padrão: 0.0.0
token:                      # opcional; use uma das três formas
  file: /run/secrets/acme   # arquivo que contém o token
  # env: TOKEN_ACME         # variável de ambiente que contém o token
  # value: texto            # valor direto; gera aviso no log
limits:                     # opcional; substitui o padrão neste servidor
  toolTimeout: 30s
  toolMaxOutput: 128KiB
skillTools: true            # publica as skills também como tools
```

Mais de uma forma em `token` torna o arquivo inválido, e `file` exige caminho absoluto. As regras de acesso estão em [008](008-acesso-ip-e-limites.md).

## Variáveis de ambiente

| Variável | Padrão | Função |
|---|---|---|
| `WLM_ROOT` | `/data` | Pasta montada |
| `WLM_LISTEN` | `0.0.0.0:8080` | Endereço HTTP |
| `WLM_MODE` | `auto` | `auto`, `single` ou `multi` |
| `WLM_TOKEN` | vazio | Token global |
| `WLM_TOKEN_FILE` | vazio | Arquivo com o token global |
| `WLM_REFRESH_MODE` | `poll` | `poll`, `watch` ou `off` |
| `WLM_REFRESH_INTERVAL` | `30s` | Intervalo entre checagens |
| `WLM_IDLE_TIMEOUT` | `2m` | Tempo sem uso até liberar a RAM |
| `WLM_CACHE_MAX_BYTES` | `16MiB` | Teto global do cache |
| `WLM_CACHE_MAX_FILE` | `512KiB` | Maior arquivo mantido em cache |
| `WLM_TOOL_TIMEOUT` | `30s` | Tempo máximo de uma tool |
| `WLM_TOOL_MAX_OUTPUT` | `128KiB` | Saída máxima de uma tool |
| `WLM_TOOL_MAX_PER_IP` | `30` | Tools simultâneas por IP do cliente |
| `WLM_TOOL_MAX_TOTAL` | `100` | Tools simultâneas no container |
| `WLM_SKILL_TOOLS` | `true` | Publica skills também como tools |
| `WLM_SESSION_TIMEOUT` | `30m` | Validade de sessão antiga sem uso |
| `WLM_SESSION_MAX` | `1000` | Sessões antigas simultâneas |
| `WLM_CONNECTION_MAX` | `1000` | Conexões simultâneas; ver [001](001-arquitetura.md) |
| `WLM_ALLOWED_ORIGINS` | vazio | Origens de navegador aceitas, separadas por vírgula |
| `TRUSTED_PROXIES` | vazio | Proxies confiáveis; vazio confia nas faixas privadas |
| `WLM_METRICS_LISTEN` | vazio | Endereço das métricas; vazio desliga |
| `WLM_LOG_LEVEL` | `info` | `error`, `warn`, `info` ou `debug` |

- RF-11: `WLM_TOKEN` e `WLM_TOKEN_FILE` juntas impedem a inicialização.
- RF-12: valor inválido em qualquer variável impede a inicialização, com mensagem que cita a variável. O valor de um token nunca aparece na mensagem.
- RF-13: variável vazia equivale a ausente.
- RF-14: durações aceitam `ms`, `s`, `m` e `h`; tamanhos aceitam `KiB` e `MiB`. A unidade é obrigatória e o número é inteiro.
- RF-15: valores fora destes limites são inválidos: durações, de `100ms` a `168h`; cache e maior arquivo em cache, de `1KiB` a `16384MiB`; saída de tool, de `1KiB` a `64MiB`; tools simultâneas, de 1 a 10.000; sessões, de 1 a 1.000.000; conexões, de 1 a 100.000. `WLM_CACHE_MAX_FILE` não pode passar de `WLM_CACHE_MAX_BYTES`; sem valor informado, usa o menor entre o padrão e esse teto. `WLM_METRICS_LISTEN` não pode repetir `WLM_LISTEN`.
- RF-16: um token tem de 1 a 4096 caracteres ASCII visíveis. Valor acima do limite é recusado, nunca cortado. O arquivo de token perde os espaços e quebras de linha das pontas. Se o arquivo de `WLM_TOKEN_FILE` faltar, estiver vazio ou for ilegível, o servidor não inicia.
- RF-17: cada origem é escrita como `esquema://host[:porta]`, por exemplo `https://exemplo.com`. `*`, `null` e origem com caminho são inválidos.

## Critérios de aceite
- [x] Teste para cada ramo da autodetecção, incluindo raiz com `tools/` e subpastas com servidores. Evidência: `tests/mcp_modes.rs`.
- [x] JSON inválido ao lado de YAML válido deixa o item fora do ar e registra aviso. Evidência: `json_wins_even_when_broken`.
- [x] Link simbólico para fora da pasta não é lido. Evidência: `symbolic_links_stay_inside_the_folder` e `links_stay_inside_the_skill`.
- [x] Cada variável tem teste de valor padrão, válido e inválido. Evidência: `src/config/mod.rs`, 22 de 22 variáveis.

## Fora de escopo
Recarregar variáveis de ambiente sem reiniciar.

## Decisões relacionadas
- [0005](decisions/0005-modos-de-servidor.md), [0006](decisions/0006-formato-da-pasta.md), [0013](decisions/0013-detalhes-provisorios.md)
